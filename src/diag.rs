use super::*;
use crossbeam_queue::ArrayQueue;
use std::path::Path;
#[derive(Default, Clone, Copy, Serialize)]
pub struct Frame {
    pub input_to_present_us: Option<u64>,
    pub render_us: u64,
    pub interval_us: u64,
    pub placement_us: u64,
    /// Legacy name kept for old traces: from the start of placement to the end of the frame (placement + DwmFlush +
    /// bookkeeping). It never measured thumbnails alone (#136 was first misread that way); use the split below.
    pub thumbnail_us: u64,
    /// Building the overlay hosts (stand-ins, thumbnails, borders) before any window is placed.
    pub build_us: u64,
    /// Waiting in DwmFlush for the next composition: vsync wait, not work. A long flush with short build and placement
    /// means the frame missed a composition rather than doing too much.
    pub flush_us: u64,
    pub retries: u32,
}
/// Split one frame into build / placement / flush / rest (µs), from the frame start, placement start and end instants
/// plus the measured placement and flush durations. `rest` is everything else (bookkeeping, obs records).
#[cfg(test)]
pub fn frame_split(
    frame_us: u64,
    build_us: u64,
    placement_us: u64,
    flush_us: u64,
) -> (u64, u64, u64, u64) {
    let rest = frame_us.saturating_sub(build_us + placement_us + flush_us);
    (build_us, placement_us, flush_us, rest)
}
pub struct Telemetry {
    pub enabled: bool,
    ring: ArrayQueue<Frame>,
    recent: std::collections::VecDeque<Frame>,
}
impl Telemetry {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            ring: ArrayQueue::new(4096),
            recent: Default::default(),
        }
    }
    pub fn record(&self, f: Frame) {
        if self.enabled {
            self.ring.force_push(f);
            if crate::db::writer_is_active() && crate::db::current_diag().eff_spans() {
                crate::db::emit(crate::db::DbEvent::FrameTelemetry {
                    qpc_us: crate::perf::qpc_us(),
                    input_to_present_us: f.input_to_present_us,
                    render_us: f.render_us,
                    interval_us: f.interval_us,
                    placement_us: f.placement_us,
                    thumbnail_us: f.thumbnail_us,
                    retries: f.retries,
                });
            }
        }
    }
    pub fn command(&mut self, action: Diagnostic) -> Result<String> {
        match action {
            Diagnostic::On => self.enabled = true,
            Diagnostic::Off => self.enabled = false,
            _ => {
                while let Some(f) = self.ring.pop() {
                    if self.recent.len() == 4096 {
                        self.recent.pop_front();
                    }
                    self.recent.push_back(f)
                }
                let mut times: Vec<_> = self
                    .recent
                    .iter()
                    .map(|f| f.interval_us)
                    .filter(|&v| v > 0)
                    .collect();
                times.sort_unstable();
                let fps = |fraction: usize| {
                    let n = times.len().div_ceil(fraction);
                    if n == 0 {
                        None
                    } else {
                        Some(
                            1_000_000. * n as f64
                                / times[times.len() - n..].iter().sum::<u64>() as f64,
                        )
                    }
                };
                let nominal = times.get(times.len() / 2).copied().unwrap_or(1).max(1);
                let drops: u64 = times
                    .iter()
                    .map(|v| ((v + nominal / 2) / nominal).saturating_sub(1))
                    .sum();
                let mut report = serde_json::json!({"frames":times.len(),"one_percent_low_fps":fps(100),"point_one_percent_low_fps":fps(1000),"estimated_dropped_frames":drops,"last":self.recent.back()});
                if matches!(action, Diagnostic::Export { .. }) {
                    report["samples"] = serde_json::to_value(&self.recent)?
                }
                return Ok(serde_json::to_string(&report)?);
            }
        }
        Ok("ok".into())
    }
}
/// Loose render-frame log rotation: each \`frames.N.log\` file keeps up to this many bytes and up to this many
/// files are kept (the newest in \`frames.0.log\`). 64 MB x 3 holds well over 10 minutes of frames even at a high
/// refresh rate; the SQLite database is the larger rolling record (2 GB budget, 10-minute floor).
pub const FRAMES_LOG_BYTES: u64 = 64 * 1024 * 1024;
pub const FRAMES_LOG_FILES: usize = 3;
pub fn append(dir: &Path, msg: &[u8], cap: u64, count: usize) -> Result<()> {
    if count == 0 || msg.len() as u64 + 1 > cap {
        return Ok(());
    }
    let path = |i| dir.join(format!("frames.{i}.log"));
    if fs::metadata(path(0)).map(|m| m.len()).unwrap_or(0) + msg.len() as u64 + 1 > cap {
        if path(count - 1).exists() {
            fs::remove_file(path(count - 1))?
        }
        for i in (1..count).rev() {
            if path(i - 1).exists() {
                fs::rename(path(i - 1), path(i))?
            }
        }
    }
    let mut f = OpenOptions::new().append(true).create(true).open(path(0))?;
    f.write_all(msg)?;
    f.write_all(b"\n")?;
    Ok(())
}
/// UTC wall-clock stamp (HH:MM:SS.mmm) used in bundle directory names and note headers.
pub fn stamp() -> String {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let s = d.as_secs() % 86400;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        s / 3600,
        s / 60 % 60,
        s % 60,
        d.subsec_millis()
    )
}
/// Diagnostics trace: forwarded directly into the unified QPC observation stream (`obs`), which
/// keeps an in-memory recent ring for Win+W / watchdog / perf bundles and streams to `obs.jsonl`
/// while an observation run is active. No separate `trace.log` file is written to disk.
pub fn trace(line: impl AsRef<str>) {
    if cfg!(test) {
        let _ = line;
        return;
    }
    crate::obs::trace(line.as_ref());
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_frame_splits_into_build_placement_flush_and_rest() {
        // #136: a 40 ms frame that spent 2 ms building, 1 ms placing and 33 ms in DwmFlush missed compositions; it
        // did not do 40 ms of thumbnail work, which the old `thumbnail_us` (placement start to end) suggested.
        assert_eq!(
            frame_split(40_000, 2_000, 1_000, 33_000),
            (2_000, 1_000, 33_000, 4_000)
        );
        assert_eq!(
            frame_split(5_000, 2_000, 2_000, 2_000).3,
            0,
            "rest never underflows"
        );
    }
    #[test]
    fn caps() {
        let d = std::env::temp_dir().join(format!("planor-log-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        for _ in 0..10 {
            append(&d, b"1234", 8, 2).unwrap()
        }
        assert_eq!(fs::read_dir(&d).unwrap().count(), 2);
        fs::remove_dir_all(d).unwrap()
    }
}
