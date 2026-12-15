//! Embedded DXGI desktop video recorder inside `planor.exe`.
//!
//! Uses `planor_rec::capture` directly (no external `planor-rec.exe` or `ffmpeg` subprocess) to
//! capture every active monitor at the configured FPS/scale/codec and stream compressed frames into
//! SQLite (`video_monitors` + `video_frames`) through `crate::db::emit`.
//!
//! Turning `diagnostics.enabled` or `diagnostics.video_recorder_enabled` off stops every capture
//! thread immediately (zero background CPU/GPU cost).

use crate::db::{DbEvent, DiagnosticsConfig, FlaggerLevel, VideoFrameRow, VideoMonitorRow};
use planor_rec::capture::{Duplicator, MonitorInfo, monitors};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Clone, Debug, PartialEq, Eq)]
struct ActiveCfg {
    record_video: bool,
    flagger_level: FlaggerLevel,
    fps: u32,
    codec: String,
    scale_percent: u32,
}

struct RecorderHandle {
    cfg: ActiveCfg,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

static RECORDER: Mutex<Option<RecorderHandle>> = Mutex::new(None);

/// Start, reconfigure, or stop the embedded DXGI capture pipeline (video recorder and/or deep/full pixel flagger).
pub fn sync_with_config(diag: &DiagnosticsConfig, test_mode: bool) {
    let record_video = diag.eff_video_recorder();
    let flagger_level = diag.eff_flagger_level();
    let need_capture = record_video || diag.eff_flagger_pixel();
    if test_mode || !need_capture {
        stop();
        return;
    }
    let effective_fps = capture_fps(record_video, flagger_level, diag.video_fps);
    let desired = ActiveCfg {
        record_video,
        flagger_level,
        fps: effective_fps,
        codec: diag.video_codec.clone(),
        scale_percent: diag.video_scale_percent.clamp(25, 100),
    };
    let guard = RECORDER.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(h) = guard.as_ref()
        && h.cfg == desired
    {
        return;
    }
    drop(guard);
    stop();

    let Ok(mons) = monitors() else {
        crate::diag::trace("recorder: failed to enumerate DXGI monitors");
        return;
    };
    if mons.is_empty() {
        return;
    }

    let stop_flag = Arc::new(AtomicBool::new(false));
    let mut threads = Vec::with_capacity(mons.len());
    for mon in mons {
        let (_, refresh_hz) = crate::db::query_screen_metrics(
            &mon.device,
            mon.rect.x,
            mon.rect.y,
            mon.rect.w,
            mon.rect.h,
        );
        crate::db::emit(DbEvent::VideoMonitor(VideoMonitorRow {
            monitor_index: mon.index as i64,
            device_name: mon.device.clone(),
            x: mon.rect.x,
            y: mon.rect.y,
            w: mon.rect.w,
            h: mon.rect.h,
            rotation: 0,
            refresh_hz,
            dpi: Some(mon.dpi as i32),
            is_primary: mon.primary,
        }));
        let flag = Arc::clone(&stop_flag);
        let cfg = desired.clone();
        if let Ok(jh) = thread::Builder::new()
            .name(format!("video-rec-m{}", mon.index))
            .spawn(move || {
                crate::perf::register_thread("video-recorder");
                capture_monitor_loop(mon, cfg, flag);
            })
        {
            threads.push(jh);
        }
    }

    let mut guard = RECORDER.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(RecorderHandle {
        cfg: desired,
        stop: stop_flag,
        threads,
    });
    crate::diag::trace("recorder: embedded DXGI video recorder started");
}

/// Stop all embedded video recorder threads cleanly.
pub fn stop() {
    let handle = RECORDER.lock().ok().and_then(|mut g| g.take());
    if let Some(h) = handle {
        h.stop.store(true, Ordering::Release);
        for jh in h.threads {
            let _ = jh.join();
        }
        crate::diag::trace("recorder: embedded DXGI video recorder stopped");
    }
}

pub fn is_running() -> bool {
    RECORDER
        .lock()
        .map(|g| g.as_ref().is_some_and(|h| h.cfg.record_video))
        .unwrap_or(false)
}

pub fn is_pixel_flagger_running() -> bool {
    RECORDER
        .lock()
        .map(|g| {
            g.as_ref()
                .is_some_and(|h| h.cfg.flagger_level >= FlaggerLevel::Deep)
        })
        .unwrap_or(false)
}

/// Capture rate: the recorder's own rate when recording; otherwise what the pixel flagger needs. At `full` a flash
/// lasts two or three frames at 30 Hz, so sampling slower than 30 Hz can step over it (the checker missed the owner's
/// 67 ms blank frames sampling at 15 Hz at most).
fn capture_fps(record_video: bool, level: FlaggerLevel, video_fps: u32) -> u32 {
    if record_video {
        video_fps.clamp(1, 60)
    } else if level == FlaggerLevel::Full {
        video_fps.clamp(30, 60)
    } else {
        8
    }
}

fn capture_monitor_loop(mon: MonitorInfo, cfg: ActiveCfg, stop: Arc<AtomicBool>) {
    let interval = Duration::from_micros(1_000_000 / cfg.fps.max(1) as u64);
    let keyframe_every = (cfg.fps.max(1) * 2) as i64; // keyframe at least every 2 seconds
    let mut dup: Option<Duplicator> = None;
    let mut raw_buf: Vec<u8> = Vec::new();
    let mut scaled_buf: Vec<u8> = Vec::new();
    let mut xor_buf: Vec<u8> = Vec::new();
    let mut prev_keyframe: Vec<u8> = Vec::new();
    let mut prev_dims: (u32, u32) = (0, 0);
    let mut keyframe_seq: Option<i64> = None;
    let mut seq: i64 = 0;
    let mut black_watch = crate::flagger::BlackFlashWatch::default();

    while !stop.load(Ordering::Acquire) {
        let tick_start = Instant::now();
        if dup.is_none() {
            match Duplicator::open_by_device(Some(&mon.device), mon.index) {
                Ok(d) => {
                    dup = Some(d);
                    prev_keyframe.clear();
                    keyframe_seq = None;
                }
                Err(_) => {
                    thread::sleep(Duration::from_millis(500));
                    continue;
                }
            }
        }

        let Some(d) = dup.as_mut() else {
            continue;
        };
        let timeout_ms = interval.as_millis().clamp(5, 100) as u32;
        match d.acquire_into(&mut raw_buf, timeout_ms) {
            Ok(true) => {
                let qpc_us = crate::perf::qpc_us();
                let present_qpc_us = if d.last_present_us > 0 {
                    d.last_present_us
                } else {
                    qpc_us
                };
                seq += 1;
                if let Some(stride) = crate::flagger::pixel_frame_stride(cfg.flagger_level)
                    && seq % stride == 0
                {
                    let mut findings = Vec::new();
                    if let Some(scene) = crate::flagger::latest_scene() {
                        findings = crate::flagger::evaluate_pixels(
                            &scene,
                            mon.index as i64,
                            d.origin,
                            &raw_buf,
                            d.width,
                            d.height,
                            d.width,
                            d.height,
                        );
                        findings.extend(black_watch.evaluate(
                            &scene,
                            mon.index as i64,
                            d.origin,
                            &raw_buf,
                            d.width,
                            d.height,
                            d.width,
                            d.height,
                            crate::obs::frame_id(),
                            Instant::now(),
                        ));
                    }
                    // The tiles to judge are the last layout the windows were at rest in: the live scene is
                    // often already mid-animation when the frame to judge is captured.
                    if let Some(settled) =
                        crate::flagger::latest_settled_scene(Duration::from_secs(3))
                    {
                        findings.extend(crate::flagger::evaluate_blank_tiles(
                            &settled,
                            mon.index as i64,
                            d.origin,
                            &raw_buf,
                            d.width,
                            d.height,
                            d.width,
                            d.height,
                            crate::win32::desktop_background_rgb(),
                            &crate::win32::is_shown_window,
                        ));
                    }
                    if !findings.is_empty() {
                        let diag = crate::db::current_diag();
                        crate::flagger::emit_candidates(findings, present_qpc_us, seq, &diag);
                    }
                }
                if !cfg.record_video {
                    let elapsed = tick_start.elapsed();
                    if elapsed < interval {
                        thread::sleep(interval - elapsed);
                    }
                    continue;
                }
                let (w, h) = downscale_bgra(
                    &raw_buf,
                    d.width,
                    d.height,
                    cfg.scale_percent,
                    &mut scaled_buf,
                );
                if w == 0 || h == 0 {
                    continue;
                }
                let frame_bytes: &[u8] = if cfg.scale_percent >= 100 {
                    &raw_buf
                } else {
                    &scaled_buf
                };
                let dims_changed = prev_dims != (w, h);
                let force_kf = dims_changed
                    || prev_keyframe.len() != frame_bytes.len()
                    || keyframe_seq.is_none()
                    || (seq % keyframe_every == 1);

                let (codec, is_keyframe, kf_ref, payload) = encode_frame(
                    &cfg.codec,
                    w,
                    h,
                    frame_bytes,
                    force_kf,
                    &mut prev_keyframe,
                    &mut xor_buf,
                    keyframe_seq,
                );
                if is_keyframe {
                    prev_dims = (w, h);
                    keyframe_seq = Some(seq);
                }

                crate::db::emit(DbEvent::VideoFrame(VideoFrameRow {
                    monitor_index: mon.index as i64,
                    seq,
                    qpc_us,
                    present_qpc_us,
                    accumulated_frames: d.accumulated.max(1) as i64,
                    width: w,
                    height: h,
                    stride: w * 4,
                    pixel_format: if codec == "png" { "rgba8" } else { "bgra8" },
                    codec,
                    is_keyframe,
                    keyframe_seq: kf_ref,
                    dirty_rects_json: None,
                    raw_size: frame_bytes.len() as i64,
                    payload,
                }));
            }
            Ok(false) => {}
            Err(_) => {
                // Access lost (display switch / lock screen / UAC); reopen cleanly next iteration.
                dup = None;
                thread::sleep(Duration::from_millis(250));
                continue;
            }
        }

        let elapsed = tick_start.elapsed();
        if elapsed < interval {
            thread::sleep(interval - elapsed);
        }
    }
}

/// Fast nearest-neighbor BGRA downscale when `scale_percent < 100`.
pub fn downscale_bgra(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    scale_percent: u32,
    out: &mut Vec<u8>,
) -> (u32, u32) {
    if src_w == 0 || src_h == 0 || src.len() < (src_w as usize * src_h as usize * 4) {
        return (0, 0);
    }
    if scale_percent >= 100 {
        return (src_w, src_h);
    }
    let pct = scale_percent.clamp(25, 100) as usize;
    let dst_w = ((src_w as usize * pct) / 100).max(2) & !1;
    let dst_h = ((src_h as usize * pct) / 100).max(2) & !1;
    out.resize(dst_w * dst_h * 4, 0);
    let sw = src_w as usize;
    let sh = src_h as usize;
    for dy in 0..dst_h {
        let sy = (dy * sh) / dst_h;
        let src_row = sy * sw * 4;
        let dst_row = dy * dst_w * 4;
        for dx in 0..dst_w {
            let sx = (dx * sw) / dst_w;
            let si = src_row + sx * 4;
            let di = dst_row + dx * 4;
            out[di..di + 4].copy_from_slice(&src[si..si + 4]);
        }
    }
    (dst_w as u32, dst_h as u32)
}

#[allow(clippy::too_many_arguments)]
fn encode_frame(
    codec_name: &str,
    w: u32,
    h: u32,
    bgra: &[u8],
    force_keyframe: bool,
    prev_keyframe: &mut Vec<u8>,
    xor_buf: &mut Vec<u8>,
    prev_kf_seq: Option<i64>,
) -> (&'static str, bool, Option<i64>, Vec<u8>) {
    match codec_name {
        "png" => {
            let mut rgba = bgra.to_vec();
            for px in rgba.as_chunks_mut::<4>().0 {
                px.swap(0, 2);
                px[3] = 255;
            }
            let mut buf = Vec::new();
            let ok = {
                let mut enc = png::Encoder::new(&mut buf, w, h);
                enc.set_color(png::ColorType::Rgba);
                enc.set_depth(png::BitDepth::Eight);
                enc.set_compression(png::Compression::Fast);
                enc.write_header()
                    .and_then(|mut writer| writer.write_image_data(&rgba))
                    .is_ok()
            };
            if ok {
                return ("png", true, None, buf);
            }
            ("lz4_bgra", true, None, lz4_flex::block::compress(bgra))
        }
        "lz4_bgra" => ("lz4_bgra", true, None, lz4_flex::block::compress(bgra)),
        _ => {
            // Default: `lz4_delta` (keyframe = LZ4 BGRA, delta = LZ4(frame XOR keyframe)).
            if force_keyframe || prev_kf_seq.is_none() || prev_keyframe.len() != bgra.len() {
                prev_keyframe.clear();
                prev_keyframe.extend_from_slice(bgra);
                ("lz4_bgra", true, None, lz4_flex::block::compress(bgra))
            } else {
                xor_buf.resize(bgra.len(), 0);
                for ((dst, a), b) in xor_buf.iter_mut().zip(bgra).zip(prev_keyframe.iter()) {
                    *dst = a ^ b;
                }
                let compressed = lz4_flex::block::compress(xor_buf);
                ("lz4_delta", false, prev_kf_seq, compressed)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downscale_50_percent_halves_dimensions() {
        let src = vec![0x42u8; 64 * 32 * 4];
        let mut out = Vec::new();
        let (w, h) = downscale_bgra(&src, 64, 32, 50, &mut out);
        assert_eq!((w, h), (32, 16));
        assert_eq!(out.len(), 32 * 16 * 4);
        assert!(out.iter().all(|&b| b == 0x42));
    }

    #[test]
    fn lz4_delta_roundtrip_and_high_compression_on_small_change() {
        let mut frame1 = vec![0u8; 160 * 90 * 4];
        let mut s = 0x1234_5678_u32;
        for b in &mut frame1 {
            s ^= s << 13;
            s ^= s >> 17;
            s ^= s << 5;
            *b = (s & 0xFF) as u8;
        }
        let mut frame2 = frame1.clone();
        // Change only 16 pixels out of 14,400.
        for b in &mut frame2[0..64] {
            *b ^= 0x55;
        }
        let mut kf = Vec::new();
        let mut xor = Vec::new();
        let (c1, is_kf1, ref1, p1) =
            encode_frame("lz4_delta", 160, 90, &frame1, true, &mut kf, &mut xor, None);
        assert_eq!(c1, "lz4_bgra");
        assert!(is_kf1);
        assert_eq!(ref1, None);

        let (c2, is_kf2, ref2, p2) = encode_frame(
            "lz4_delta",
            160,
            90,
            &frame2,
            false,
            &mut kf,
            &mut xor,
            Some(1),
        );
        assert_eq!(c2, "lz4_delta");
        assert!(!is_kf2);
        assert_eq!(ref2, Some(1));
        assert!(
            p2.len() < p1.len() / 5,
            "delta should compress tightly: {} vs {}",
            p2.len(),
            p1.len()
        );

        let d1 = lz4_flex::block::decompress(&p1, frame1.len()).unwrap();
        let d2 = lz4_flex::block::decompress(&p2, frame2.len()).unwrap();
        let reconstructed: Vec<u8> = d1.iter().zip(&d2).map(|(a, b)| a ^ b).collect();
        assert_eq!(reconstructed, frame2);
    }

    #[test]
    fn the_flagger_alone_captures_at_30_hz_or_more_at_full_effort() {
        assert_eq!(capture_fps(false, FlaggerLevel::Full, 15), 30);
        assert_eq!(capture_fps(false, FlaggerLevel::Full, 60), 60);
        assert_eq!(capture_fps(false, FlaggerLevel::Deep, 15), 8);
        assert_eq!(capture_fps(true, FlaggerLevel::Full, 15), 15);
    }
}
