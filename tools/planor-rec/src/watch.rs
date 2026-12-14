//! `planor-rec watch`: live contract checking for the scenario tests (#127). No video is written and nothing is
//! decoded afterwards: every composition DXGI delivers while a contract segment is open is compared pixel-exactly
//! with the segment's expected picture the moment it arrives.
//!
//! The test drives it over the pipe (`--pipe <name>`):
//! - `seg-begin <json>`: a `ContractSegment` in **desktop** coordinates (plus an optional `"name"`). It is open
//!   from this moment; the picture already on screen counts as shown at that moment.
//! - `seg-end`: closes the open segment.
//! - `mark <text>`, `ping`, `stop` as for `record`.
//!
//! Rules (fail-closed):
//! - Each monitor's expected frame is the segment clipped to that monitor; the taskbars and the overlay of the
//!   user's own Planor daemon (peeks, borders; read from its state, never changed) are masked, the pointer is not
//!   drawn into the frames at all.
//! - A composition the capture missed while a segment is open (`AccumulatedFrames > 1`), a lost duplication, or a
//!   monitor that delivered nothing for a segment makes that segment unmeasurable and the run `unverified`.
//! - Any differing pixel (or failed `must_contain` / `must_differ`) is a `fail`, with the frame and the expected
//!   picture saved as PNG evidence.
//!
//! `watch.json` holds the result in the shape the test helpers read (`summary` + `checks`).
use crate::capture::{self, Duplicator, MonitorInfo};
use crate::contract::{
    ContractSegment, contract_predicate_failures, exact_rgb_mismatch_tol, render_contract_frame,
};
use crate::events::EventWriter;
use crate::image::{self, Image};
use crate::pipe;
use crate::util;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct Options {
    pub out: PathBuf,
    pub pipe: Option<String>,
    /// planor.exe used to read the user's own daemon's overlay (`planor state --json`); masking is skipped without it.
    pub planor: Option<PathBuf>,
    pub max_seconds: u64,
}

/// One open or closed segment, in desktop coordinates.
#[derive(Clone)]
struct Seg {
    id: usize,
    name: String,
    start_us: i64,
    end_us: Option<i64>,
    seg: ContractSegment,
    /// Foreign overlay rects (desktop coordinates) masked for this segment.
    foreign: Vec<[i32; 4]>,
}

#[derive(Default)]
struct State {
    segs: Vec<Seg>,
}

/// Per monitor, per segment: what was judged.
#[derive(Clone, Default, Serialize)]
pub struct SegResult {
    pub frames: u32,
    pub failed_frames: u32,
    pub missed: u32,
    pub lost: u32,
    pub first_fail_us: Option<i64>,
    pub first_detail: Option<String>,
    pub evidence: Option<String>,
    /// The segment had nothing to check on this monitor (no covered pixel, no predicate).
    pub empty: bool,
}

#[derive(Serialize)]
pub struct Check {
    pub kind: &'static str,
    pub verdict: &'static str,
    pub monitor: i64,
    pub time_ms: i64,
    pub detail: String,
}

#[derive(Serialize)]
pub struct Summary {
    pub checks: usize,
    pub fail: usize,
    pub unmeasurable: usize,
    pub pass: usize,
}

#[derive(Serialize)]
pub struct Report {
    pub verdict: &'static str,
    pub summary: Summary,
    pub checks: Vec<Check>,
    pub segments: Vec<serde_json::Value>,
    pub notes: Vec<String>,
}

/// Clip a desktop-coordinate rect to a monitor and make it monitor-local.
fn local(r: [i32; 4], m: util::Rect) -> Option<[i32; 4]> {
    let x0 = r[0].max(m.x);
    let y0 = r[1].max(m.y);
    let x1 = (r[0] + r[2]).min(m.x + m.w);
    let y1 = (r[1] + r[3]).min(m.y + m.h);
    (x1 > x0 && y1 > y0).then(|| [x0 - m.x, y0 - m.y, x1 - x0, y1 - y0])
}

/// The segment as seen by one monitor: every rect monitor-local, taskbars and foreign overlay added as masks.
/// `None` when nothing of it applies to this monitor.
pub fn segment_for_monitor(
    s: &ContractSegment,
    m: util::Rect,
    taskbars: &[util::Rect],
    foreign: &[[i32; 4]],
) -> Option<ContractSegment> {
    let mut o = s.clone();
    o.elements = s
        .elements
        .iter()
        .filter_map(|e| {
            local(e.rect, m).map(|rect| crate::contract::ContractElement { rect, rgb: e.rgb })
        })
        .collect();
    o.layers = s
        .layers
        .iter()
        .filter_map(|l| {
            local(l.rect, m).map(|rect| {
                let mut l = l.clone();
                l.rect = rect;
                l
            })
        })
        .collect();
    o.must_contain = s
        .must_contain
        .iter()
        .filter_map(|c| {
            local(c.rect, m).map(|rect| {
                let mut c = c.clone();
                c.rect = rect;
                c
            })
        })
        .collect();
    o.must_differ = s
        .must_differ
        .iter()
        .filter_map(|d| {
            local(d.rect, m).map(|rect| {
                let mut d = d.clone();
                d.rect = rect;
                d
            })
        })
        .collect();
    o.masks = s
        .masks
        .iter()
        .copied()
        .chain(taskbars.iter().map(|t| [t.x, t.y, t.w, t.h]))
        .chain(
            foreign
                .iter()
                .map(|f| [f[0], f[1], f[2] - f[0], f[3] - f[1]]),
        )
        .filter_map(|r| local(r, m))
        .collect();
    let has_pixels =
        !o.mask_all && (o.background.is_some() || !o.elements.is_empty() || !o.layers.is_empty());
    (has_pixels || !o.must_contain.is_empty() || !o.must_differ.is_empty()).then_some(o)
}

/// Judge one captured frame against a monitor's segment: `Ok(())` or the failure detail.
pub fn judge_frame(
    seg: &ContractSegment,
    expected: Option<&(Image, Vec<u8>)>,
    img: &Image,
) -> Result<(), String> {
    let mut problems = Vec::new();
    if let Some((exp, tol)) = expected {
        match exact_rgb_mismatch_tol(exp, img, Some(tol)) {
            Ok((0, _)) => {}
            Ok((n, first)) => problems.push(format!(
                "{n} expected pixel(s) differ; first mismatch at {first:?}"
            )),
            Err(e) if e.contains("no covered pixels") => {}
            Err(e) => problems.push(e),
        }
    }
    problems.extend(contract_predicate_failures(seg, img));
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("; "))
    }
}

struct MonCtx {
    info: MonitorInfo,
    taskbars: Vec<util::Rect>,
}

/// Prepared per-segment data for one monitor.
struct Prepared {
    seg: Option<ContractSegment>,
    expected: Option<(Image, Vec<u8>)>,
    initial_done: bool,
}

fn monitor_thread(
    ctx: MonCtx,
    state: Arc<Mutex<State>>,
    results: Arc<Mutex<BTreeMap<(usize, u32), SegResult>>>,
    stop: Arc<AtomicBool>,
    out: PathBuf,
    notes: Arc<Mutex<Vec<String>>>,
) {
    util::raise_current_thread_priority();
    capture::dpi_aware();
    let mi = ctx.info.index;
    let mrect = ctx.info.rect;
    let open = || -> Option<Duplicator> {
        let mut d = Duplicator::open_by_device(Some(&ctx.info.device), mi).ok()?;
        d.pointer_overlay = false;
        Some(d)
    };
    let mut dupl = open();
    if dupl.is_none() {
        notes
            .lock()
            .unwrap()
            .push(format!("monitor {mi}: duplication could not be opened"));
    }
    let (w, h) = (mrect.w, mrect.h);
    // Double buffer: `cur` is the picture on screen now, `spare` receives the next one.
    let mut cur = Image::new(0, 0, Vec::new());
    let mut spare: Vec<u8> = Vec::new();
    let mut have_frame = false;
    let mut last_present = 0i64;
    let mut prepared: BTreeMap<usize, Prepared> = BTreeMap::new();
    let mut evidence_left = 4u32;
    let judge = |p: &Prepared, s: &Seg, img: &Image, t: i64, evidence_left: &mut u32| {
        let Some(g) = p.seg.as_ref() else { return };
        let verdict = judge_frame(g, p.expected.as_ref(), img);
        let mut r = results.lock().unwrap();
        let e = r.entry((s.id, mi)).or_default();
        e.frames += 1;
        if let Err(d) = verdict {
            e.failed_frames += 1;
            if e.first_fail_us.is_none() {
                e.first_fail_us = Some(t);
                e.first_detail = Some(d);
                if *evidence_left > 0 {
                    *evidence_left -= 1;
                    let stem = format!("evidence-s{}-m{mi}", s.id);
                    let _ = image::write_png(&out.join(format!("{stem}-frame.png")), img);
                    if let Some((exp, _)) = p.expected.as_ref() {
                        let _ = image::write_png(&out.join(format!("{stem}-expected.png")), exp);
                    }
                    e.evidence = Some(format!("{stem}-frame.png"));
                }
            }
        }
    };
    while !stop.load(Ordering::Relaxed) {
        let call_start = util::qpc_us();
        let got = match dupl.as_mut() {
            None => Err(()),
            Some(d) => d.acquire_into(&mut spare, 30).map_err(|_| ()),
        };
        // Segments this frame can belong to: open ones, and closed ones that ended after the last picture.
        let segs: Vec<Seg> = state
            .lock()
            .unwrap()
            .segs
            .iter()
            .filter(|s| s.end_us.is_none_or(|e| e > last_present.min(call_start)))
            .cloned()
            .collect();
        for s in &segs {
            prepared.entry(s.id).or_insert_with(|| {
                let seg = segment_for_monitor(&s.seg, mrect, &ctx.taskbars, &s.foreign);
                let expected = seg
                    .as_ref()
                    .and_then(|g| render_contract_frame(g, w, h).ok().flatten())
                    .map(|e| (e.img, e.tol));
                results.lock().unwrap().entry((s.id, mi)).or_default().empty = seg.is_none();
                Prepared {
                    seg,
                    expected,
                    initial_done: false,
                }
            });
        }
        match got {
            Ok(true) => {
                let d = dupl.as_ref().unwrap();
                let t = if d.last_present_us == 0 {
                    last_present.max(call_start)
                } else {
                    d.last_present_us
                };
                let acc = d.accumulated;
                if spare.len() != (w * h * 4) as usize {
                    // Mode change: the frame no longer matches the monitor rect.
                    for s in segs.iter().filter(|s| s.end_us.is_none()) {
                        results.lock().unwrap().entry((s.id, mi)).or_default().lost += 1;
                    }
                    continue;
                }
                let new = Image::new(w, h, std::mem::take(&mut spare));
                for s in &segs {
                    let p = prepared.get_mut(&s.id).unwrap();
                    if t < s.start_us {
                        // Presented before the segment opened: becomes `cur` and will be judged once `s.start_us` is reached.
                        continue;
                    }
                    if s.end_us.is_some_and(|e| t >= e) {
                        // Shown after the segment closed. Its last picture (if never judged) was `cur`.
                        if !p.initial_done && have_frame {
                            judge(p, s, &cur, s.start_us, &mut evidence_left);
                        }
                        p.initial_done = true;
                        continue;
                    }
                    if !p.initial_done && have_frame {
                        // The picture before this one was on screen when the segment opened.
                        judge(p, s, &cur, s.start_us, &mut evidence_left);
                    }
                    p.initial_done = true;
                    if acc > 1 {
                        results
                            .lock()
                            .unwrap()
                            .entry((s.id, mi))
                            .or_default()
                            .missed += acc - 1;
                    }
                    judge(p, s, &new, t, &mut evidence_left);
                }
                spare = std::mem::replace(&mut cur, new).bgra;
                have_frame = true;
                last_present = t;
            }
            Ok(false) => {
                // Nothing new since before `call_start`: the last picture is still on screen.
                if have_frame {
                    for s in &segs {
                        let p = prepared.get_mut(&s.id).unwrap();
                        if !p.initial_done && call_start >= s.start_us {
                            p.initial_done = true;
                            judge(p, s, &cur, s.start_us, &mut evidence_left);
                        }
                    }
                }
            }
            Err(()) => {
                for s in segs.iter().filter(|s| s.end_us.is_none()) {
                    results.lock().unwrap().entry((s.id, mi)).or_default().lost += 1;
                }
                std::thread::sleep(Duration::from_millis(50));
                dupl = open();
                have_frame = false;
            }
        }
        let live: Vec<usize> = segs.iter().map(|s| s.id).collect();
        prepared.retain(|id, _| live.contains(id));
    }
}

pub fn run(o: Options) -> std::io::Result<()> {
    capture::dpi_aware();
    std::fs::create_dir_all(&o.out)?;
    let mons = capture::monitors().map_err(|e| std::io::Error::other(e.to_string()))?;
    let taskbars = capture::taskbar_rects();
    let writer = EventWriter::open(&o.out)?;
    let stop = Arc::new(AtomicBool::new(false));
    let state = Arc::new(Mutex::new(State::default()));
    let results: Arc<Mutex<BTreeMap<(usize, u32), SegResult>>> = Arc::default();
    let notes: Arc<Mutex<Vec<String>>> = Arc::default();
    let errors: Arc<Mutex<Vec<String>>> = Arc::default();
    let t0 = util::qpc_us();
    let handler: pipe::CommandHandler = {
        let state = state.clone();
        let writer = writer.clone();
        let mons = mons.clone();
        let planor = o.planor.clone();
        let errors = errors.clone();
        Arc::new(move |verb: &str, rest: &str| match verb {
            "seg-begin" => {
                let v: serde_json::Value = match serde_json::from_str(rest) {
                    Ok(v) => v,
                    Err(e) => {
                        errors.lock().unwrap().push(format!("seg-begin: {e}"));
                        return Some(format!("error: {e}"));
                    }
                };
                let seg: ContractSegment = match serde_json::from_value(v.clone()) {
                    Ok(s) => s,
                    Err(e) => {
                        errors.lock().unwrap().push(format!("seg-begin: {e}"));
                        return Some(format!("error: {e}"));
                    }
                };
                let name = v["name"].as_str().unwrap_or("segment").to_string();
                // The user's own daemon's overlay at this moment (best effort, read-only).
                let foreign = planor
                    .as_ref()
                    .and_then(|exe| crate::verify::foreign_overlay(exe, &mons, &BTreeMap::new()))
                    .map(|(r, _)| r)
                    .unwrap_or_default();
                let mut st = state.lock().unwrap();
                if let Some(open) = st.segs.iter_mut().find(|s| s.end_us.is_none()) {
                    open.end_us = Some(util::qpc_us());
                }
                let id = st.segs.len();
                let start_us = util::qpc_us();
                st.segs.push(Seg {
                    id,
                    name: name.clone(),
                    start_us,
                    end_us: None,
                    seg,
                    foreign,
                });
                writer.write(serde_json::json!({"kind": "mark", "text": format!("{name}-begin"), "source": "watch"}));
                Some(format!("ok: segment {id}"))
            }
            "seg-end" => {
                let mut st = state.lock().unwrap();
                match st.segs.iter_mut().find(|s| s.end_us.is_none()) {
                    Some(open) => {
                        open.end_us = Some(util::qpc_us());
                        writer.write(serde_json::json!({"kind": "mark", "text": format!("{}-end", open.name), "source": "watch"}));
                        Some(format!("ok: segment {} closed", open.id))
                    }
                    None => Some("error: no open segment".into()),
                }
            }
            _ => None,
        })
    };
    let pipe_thread =
        pipe::spawn_server_with(writer.clone(), stop.clone(), o.pipe.clone(), Some(handler));
    let threads: Vec<_> = mons
        .iter()
        .map(|m| {
            let ctx = MonCtx {
                info: m.clone(),
                taskbars: taskbars.clone(),
            };
            let (state, results, stop, out, notes) = (
                state.clone(),
                results.clone(),
                stop.clone(),
                o.out.clone(),
                notes.clone(),
            );
            std::thread::spawn(move || monitor_thread(ctx, state, results, stop, out, notes))
        })
        .collect();
    let deadline = Instant::now() + Duration::from_secs(o.max_seconds.max(1));
    while !stop.load(Ordering::Relaxed) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    if !stop.load(Ordering::Relaxed) {
        notes
            .lock()
            .unwrap()
            .push(format!("stopped by --max-seconds {}", o.max_seconds));
    }
    {
        let mut st = state.lock().unwrap();
        let now = util::qpc_us();
        for s in st.segs.iter_mut().filter(|s| s.end_us.is_none()) {
            s.end_us = Some(now);
        }
    }
    // Let each monitor finish the frames up to the last segment's end.
    std::thread::sleep(Duration::from_millis(120));
    stop.store(true, Ordering::Relaxed);
    for t in threads {
        let _ = t.join();
    }
    let _ = pipe::send("ping", o.pipe.as_deref()); // unblock the pipe server's ConnectNamedPipe
    let _ = pipe_thread.join();
    writer.close();
    let segs = state.lock().unwrap().segs.clone();
    let results = results.lock().unwrap().clone();
    let mut notes = notes.lock().unwrap().clone();
    notes.extend(errors.lock().unwrap().iter().cloned());
    let report = build_report(&segs, &mons, &results, t0, notes);
    let text = serde_json::to_string_pretty(&report).unwrap_or_default();
    std::fs::write(o.out.join("watch.json"), &text)?;
    let _ = crate::rundb::build(&o.out);
    println!(
        "planor-rec watch: {} — {} check(s): {} fail, {} unmeasurable, {} pass ({})",
        report.verdict,
        report.summary.checks,
        report.summary.fail,
        report.summary.unmeasurable,
        report.summary.pass,
        o.out.join("watch.json").display()
    );
    Ok(())
}

fn build_report(
    segs: &[Seg],
    mons: &[MonitorInfo],
    results: &BTreeMap<(usize, u32), SegResult>,
    t0: i64,
    notes: Vec<String>,
) -> Report {
    let mut checks = Vec::new();
    let mut seg_json = Vec::new();
    for s in segs {
        let mut per = serde_json::Map::new();
        for m in mons {
            let r = results.get(&(s.id, m.index)).cloned().unwrap_or(SegResult {
                empty: true,
                ..Default::default()
            });
            per.insert(
                m.index.to_string(),
                serde_json::to_value(&r).unwrap_or_default(),
            );
            if r.empty {
                continue;
            }
            let time_ms = (r.first_fail_us.unwrap_or(s.start_us) - t0) / 1000;
            let (verdict, kind, detail) = if r.failed_frames > 0 {
                (
                    "fail",
                    "exact_pixels",
                    format!(
                        "{}: {} of {} frame(s) differ from the contract; first: {}{}",
                        s.name,
                        r.failed_frames,
                        r.frames,
                        r.first_detail.clone().unwrap_or_default(),
                        r.evidence
                            .as_ref()
                            .map(|e| format!(" (evidence {e})"))
                            .unwrap_or_default()
                    ),
                )
            } else if r.lost > 0 || r.missed > 0 || r.frames == 0 {
                (
                    "unmeasurable",
                    "frame_coverage",
                    format!(
                        "{}: {} frame(s) judged, {} composition(s) missed, {} lost capture(s)",
                        s.name, r.frames, r.missed, r.lost
                    ),
                )
            } else {
                (
                    "pass",
                    "exact_pixels",
                    format!("{}: {} frame(s) match", s.name, r.frames),
                )
            };
            checks.push(Check {
                kind,
                verdict,
                monitor: m.index as i64,
                time_ms,
                detail,
            });
        }
        seg_json.push(serde_json::json!({
            "id": s.id, "name": s.name,
            "start_ms": (s.start_us - t0) / 1000,
            "end_ms": s.end_us.map(|e| (e - t0) / 1000),
            "foreign_masked": s.foreign.len(),
            "monitors": per,
        }));
    }
    let count = |v: &str| checks.iter().filter(|c| c.verdict == v).count();
    let (fail, unmeasurable, pass) = (count("fail"), count("unmeasurable"), count("pass"));
    let verdict = if fail > 0 {
        "fail"
    } else if unmeasurable > 0 || checks.is_empty() {
        "unverified"
    } else {
        "pass"
    };
    Report {
        verdict,
        summary: Summary {
            checks: checks.len(),
            fail,
            unmeasurable,
            pass,
        },
        checks,
        segments: seg_json,
        notes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::{ContractContain, ContractElement};
    use crate::util::Rect;

    fn seg() -> ContractSegment {
        ContractSegment {
            background: Some([0, 0, 90]),
            elements: vec![ContractElement {
                rect: [110, 10, 20, 20],
                rgb: [200, 0, 0],
            }],
            ..Default::default()
        }
    }

    #[test]
    fn segment_is_clipped_to_the_monitor_and_masks_taskbars_and_foreign() {
        let m = Rect::new(100, 0, 50, 50);
        let s = segment_for_monitor(&seg(), m, &[Rect::new(100, 40, 50, 10)], &[[90, 0, 105, 5]])
            .unwrap();
        assert_eq!(s.elements[0].rect, [10, 10, 20, 20]);
        assert_eq!(s.masks, vec![[0, 40, 50, 10], [0, 0, 5, 5]]);
        // A segment with only predicates on another monitor does not apply here.
        let p = ContractSegment {
            mask_all: true,
            must_contain: vec![ContractContain {
                rect: [0, 0, 10, 10],
                rgb: [1, 2, 3],
                tolerance: 0,
                min_pixels: 1,
            }],
            ..Default::default()
        };
        assert!(segment_for_monitor(&p, m, &[], &[]).is_none());
    }

    #[test]
    fn a_frame_matching_the_contract_passes_and_one_pixel_off_fails() {
        let m = Rect::new(100, 0, 50, 50);
        let s = segment_for_monitor(&seg(), m, &[], &[]).unwrap();
        let e = render_contract_frame(&s, 50, 50)
            .unwrap()
            .map(|e| (e.img, e.tol));
        let mut img = Image::solid(50, 50, [0, 0, 90]);
        img.fill(Rect::new(10, 10, 20, 20), [200, 0, 0]);
        assert!(judge_frame(&s, e.as_ref(), &img).is_ok());
        img.fill(Rect::new(29, 29, 1, 1), [201, 0, 0]);
        let err = judge_frame(&s, e.as_ref(), &img).unwrap_err();
        assert!(err.contains("1 expected pixel(s) differ"), "{err}");
    }

    #[test]
    fn a_masked_pixel_never_fails() {
        let mut g = seg();
        g.masks = vec![[125, 25, 5, 5]];
        let m = Rect::new(100, 0, 50, 50);
        let s = segment_for_monitor(&g, m, &[], &[]).unwrap();
        let e = render_contract_frame(&s, 50, 50)
            .unwrap()
            .map(|e| (e.img, e.tol));
        let mut img = Image::solid(50, 50, [0, 0, 90]);
        img.fill(Rect::new(10, 10, 20, 20), [200, 0, 0]);
        img.fill(Rect::new(27, 27, 2, 2), [255, 255, 255]);
        assert!(judge_frame(&s, e.as_ref(), &img).is_ok());
    }

    #[test]
    fn report_is_unverified_on_missed_compositions_and_fails_on_a_bad_frame() {
        let mons = vec![MonitorInfo {
            index: 0,
            device: String::new(),
            rect: Rect::new(0, 0, 10, 10),
            work: Rect::new(0, 0, 10, 10),
            dpi: 96,
            primary: true,
        }];
        let s = Seg {
            id: 0,
            name: "a".into(),
            start_us: 0,
            end_us: Some(10),
            seg: seg(),
            foreign: vec![],
        };
        let mut r = BTreeMap::new();
        r.insert(
            (0, 0),
            SegResult {
                frames: 3,
                missed: 1,
                ..Default::default()
            },
        );
        assert_eq!(
            build_report(std::slice::from_ref(&s), &mons, &r, 0, vec![]).verdict,
            "unverified"
        );
        r.insert(
            (0, 0),
            SegResult {
                frames: 3,
                failed_frames: 1,
                ..Default::default()
            },
        );
        assert_eq!(
            build_report(std::slice::from_ref(&s), &mons, &r, 0, vec![]).verdict,
            "fail"
        );
        r.insert(
            (0, 0),
            SegResult {
                frames: 3,
                ..Default::default()
            },
        );
        assert_eq!(build_report(&[s], &mons, &r, 0, vec![]).verdict, "pass");
    }
}
