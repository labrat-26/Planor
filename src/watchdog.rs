//! Freeze watchdog (9.2): checks daemon and render progress every 50 ms and emits `STALL`
//! trace lines + diagnostic stall bundles (including ring video dump when `planor-rec ring` runs).

use crate::{diag, perf};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI64, AtomicU8, Ordering},
    },
    thread,
    time::Duration,
};

fn stall_threshold_us() -> i64 {
    std::env::var("PLANOR_STALL_MS")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|&ms| ms >= 50)
        .unwrap_or(300)
        * 1000
}

/// A `stop` restores every window before the process exits (hundreds of ms with many windows, always flagged as a
/// 340 ms `daemon.ipc` stall in the field). During it only a hang of this length is a stall.
const SHUTDOWN_STALL_US: i64 = 5_000_000;

fn effective_threshold_us(base_us: i64, shutting_down: bool) -> i64 {
    if shutting_down {
        base_us.max(SHUTDOWN_STALL_US)
    } else {
        base_us
    }
}

/// A heartbeat gap this long while no span is open is the machine asleep (suspend/resume, session lock),
/// not a hung thread: the loops wake at least every 50 ms, so a busy loop would be inside a span.
const SUSPEND_GAP_US: i64 = 5_000_000;

fn is_suspend_gap(gap_us: i64, span_id: u8) -> bool {
    gap_us >= SUSPEND_GAP_US && span_id == perf::SpanKind::Idle as u8
}

fn write_stall_bundle(thread_name: &'static str, stalled_ms: i64, span_name: &'static str) {
    let trigger_qpc_us = perf::qpc_us();
    let perf_json = serde_json::to_string_pretty(&perf::build_report(None)).ok();
    let slug = format!("stall-{thread_name}");
    let _ = crate::db::record_incident(crate::db::IncidentRequest {
        kind: "stall".to_string(),
        slug,
        note_text: None,
        trigger_qpc_us,
        state_json: None,
        perf_json,
        screenshot_png: None,
        screenshot_w: None,
        screenshot_h: None,
        thread_name: Some(thread_name.to_string()),
        stall_ms: Some(stalled_ms),
        stall_span: Some(span_name.to_string()),
    });
}

pub struct Watchdog {
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

#[derive(Clone, Copy)]
struct HeartbeatSource {
    daemon_hb: &'static AtomicI64,
    render_hb: &'static AtomicI64,
    daemon_span: &'static AtomicU8,
    render_span: &'static AtomicU8,
}

impl HeartbeatSource {
    fn global() -> Self {
        Self {
            daemon_hb: &perf::DAEMON_HEARTBEAT_QPC_US,
            render_hb: &perf::RENDER_HEARTBEAT_QPC_US,
            daemon_span: &perf::DAEMON_SPAN_ID,
            render_span: &perf::RENDER_SPAN_ID,
        }
    }
}

impl Watchdog {
    pub fn start(diag_enabled: bool, test_mode: bool) -> Self {
        Self::start_with(
            diag_enabled,
            test_mode,
            stall_threshold_us(),
            HeartbeatSource::global(),
        )
    }

    #[cfg(test)]
    fn start_with_test_source(
        diag_enabled: bool,
        test_mode: bool,
        threshold_us: i64,
        source: HeartbeatSource,
    ) -> Self {
        Self::start_with(diag_enabled, test_mode, threshold_us, source)
    }

    fn start_with(
        diag_enabled: bool,
        test_mode: bool,
        threshold_us: i64,
        source: HeartbeatSource,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let join = thread::spawn(move || {
            perf::register_thread("watchdog");
            let mut ticks = 0u64;
            let mut last_daemon_warn_us = 0i64;
            let mut last_render_warn_us = 0i64;
            let mut last_bundle_us = 0i64;
            while !stop_flag.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(50));
                if stop_flag.load(Ordering::Relaxed) {
                    break;
                }
                ticks += 1;
                let live_diag = crate::db::current_diag();
                if (live_diag.eff_spans() || crate::obs::active())
                    && (ticks.is_multiple_of(5) || crate::obs::active())
                {
                    perf::sample_counters();
                }
                if !test_mode && crate::db::writer_is_active() && !live_diag.eff_watchdog() {
                    continue;
                }
                let now = perf::qpc_us();
                let threshold_us = effective_threshold_us(
                    threshold_us,
                    perf::SHUTTING_DOWN.load(Ordering::Relaxed),
                );
                let check = [
                    (
                        "daemon",
                        source.daemon_hb,
                        source.daemon_span,
                        &mut last_daemon_warn_us,
                    ),
                    (
                        "render",
                        source.render_hb,
                        source.render_span,
                        &mut last_render_warn_us,
                    ),
                ];
                for (name, hb_atomic, span_atomic, last_warn) in check {
                    let hb = hb_atomic.load(Ordering::Relaxed);
                    if hb <= 0 {
                        continue;
                    }
                    let span_id = span_atomic.load(Ordering::Relaxed);
                    let gap_us = now - hb;
                    if is_suspend_gap(gap_us, span_id) {
                        // Resume from sleep: re-arm the heartbeat instead of reporting a phantom stall.
                        hb_atomic.store(perf::qpc_us(), Ordering::Relaxed);
                        continue;
                    }
                    if gap_us >= threshold_us && now - *last_warn >= 1_000_000 {
                        *last_warn = now;
                        let span_name = perf::SpanKind::from_u8(span_id).name();
                        let gap_ms = gap_us / 1000;
                        perf::note_stall();
                        perf::record_instant(
                            "STALL",
                            "watchdog",
                            format!("thread={name} ms={gap_ms} span={span_name}"),
                        );
                        if diag_enabled || live_diag.eff_traces() {
                            diag::trace(format!("STALL {name} {gap_ms} ms span={span_name}"));
                        }
                        if !test_mode && now - last_bundle_us >= 15_000_000 {
                            last_bundle_us = now;
                            thread::spawn(move || write_stall_bundle(name, gap_ms, span_name));
                        }
                    }
                }
            }
        });
        Self {
            stop,
            join: Some(join),
        }
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_DAEMON_HEARTBEAT: AtomicI64 = AtomicI64::new(0);
    static TEST_RENDER_HEARTBEAT: AtomicI64 = AtomicI64::new(0);
    static TEST_DAEMON_SPAN: AtomicU8 = AtomicU8::new(0);
    static TEST_RENDER_SPAN: AtomicU8 = AtomicU8::new(0);
    static TEST_HEARTBEATS: HeartbeatSource = HeartbeatSource {
        daemon_hb: &TEST_DAEMON_HEARTBEAT,
        render_hb: &TEST_RENDER_HEARTBEAT,
        daemon_span: &TEST_DAEMON_SPAN,
        render_span: &TEST_RENDER_SPAN,
    };

    fn test_heartbeat_daemon() {
        TEST_DAEMON_HEARTBEAT.store(perf::qpc_us(), Ordering::Relaxed);
    }

    fn test_heartbeat_render() {
        TEST_RENDER_HEARTBEAT.store(perf::qpc_us(), Ordering::Relaxed);
    }

    fn eval_stall(now: i64, hb: i64, threshold_us: i64, span_id: u8) -> Option<String> {
        let gap = now - hb;
        if hb > 0 && gap >= threshold_us {
            let span = perf::SpanKind::from_u8(span_id).name();
            Some(format!("STALL daemon {} ms span={span}", gap / 1000))
        } else {
            None
        }
    }

    #[test]
    fn detects_intentional_stall_and_stays_silent_when_healthy() {
        let _guard = perf::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        perf::init(false);
        perf::reset();
        // The flag is a process global that a simulated `Command::Stop` in an earlier test leaves set (the watchdog then
        // allows a stop 5 s instead of 300 ms): this test is about a running daemon.
        perf::SHUTTING_DOWN.store(false, std::sync::atomic::Ordering::Relaxed);
        let now = perf::qpc_us();
        // Normal healthy 16 ms cadence produces zero stall lines.
        for delta_ms in [0, 16, 32, 100, 250] {
            assert_eq!(
                eval_stall(
                    now + delta_ms * 1000,
                    now,
                    300_000,
                    perf::SpanKind::DaemonTick as u8
                ),
                None
            );
        }
        // Intentional 420 ms stall while inside render.place / daemon.layout produces the STALL line.
        let stalled = eval_stall(
            now + 420_000,
            now,
            300_000,
            perf::SpanKind::DaemonLayout as u8,
        )
        .expect("420 ms stall must emit STALL line");
        assert!(stalled.starts_with("STALL daemon 420 ms span=daemon.layout"));

        // Live thread smoke check uses isolated heartbeat atomics so concurrent tests touching the
        // process-global perf heartbeats cannot keep the watchdog alive. Advancing heartbeats emit
        // zero stalls; a stalled heartbeat emits one, woken with a bounded poll.
        TEST_DAEMON_SPAN.store(0, Ordering::Relaxed);
        TEST_RENDER_SPAN.store(0, Ordering::Relaxed);
        test_heartbeat_daemon();
        test_heartbeat_render();
        let before = perf::stall_count();
        let _wd = Watchdog::start_with_test_source(false, true, 3_000_000, TEST_HEARTBEATS);
        for _ in 0..8 {
            test_heartbeat_daemon();
            test_heartbeat_render();
            thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(
            perf::stall_count(),
            before,
            "healthy heartbeats must never trigger a stall"
        );

        TEST_DAEMON_SPAN.store(perf::SpanKind::DaemonTick as u8, Ordering::Relaxed);
        let until = std::time::Instant::now() + Duration::from_secs(15);
        while perf::stall_count() <= before {
            assert!(
                std::time::Instant::now() < until,
                "stalled daemon heartbeat must trigger watchdog stall detection"
            );
            thread::sleep(Duration::from_millis(10));
        }
        TEST_DAEMON_SPAN.store(0, Ordering::Relaxed);
        TEST_RENDER_SPAN.store(0, Ordering::Relaxed);
        test_heartbeat_daemon();
        test_heartbeat_render();
    }

    #[test]
    fn a_stop_that_restores_windows_is_not_a_stall_but_a_hung_stop_still_is() {
        assert_eq!(effective_threshold_us(300_000, false), 300_000);
        assert_eq!(
            effective_threshold_us(300_000, true),
            SHUTDOWN_STALL_US,
            "340 ms of restoring windows is normal work"
        );
        assert_eq!(
            effective_threshold_us(9_000_000, true),
            9_000_000,
            "a configured longer threshold is kept"
        );
    }

    #[test]
    fn a_long_idle_gap_is_a_suspend_not_a_stall() {
        let idle = perf::SpanKind::Idle as u8;
        let tick = perf::SpanKind::DaemonTick as u8;
        assert!(
            is_suspend_gap(21_651_000_000, idle),
            "6 h idle gap is sleep"
        );
        assert!(
            !is_suspend_gap(350_000, idle),
            "a short idle gap is still reported"
        );
        assert!(
            !is_suspend_gap(21_651_000_000, tick),
            "a hang inside a span is always a stall"
        );
    }

    #[test]
    fn heartbeat_overhead_is_negligible() {
        let _guard = perf::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        perf::init(false);
        const N: usize = 500_000;
        let t = std::time::Instant::now();
        for _ in 0..N {
            perf::heartbeat_daemon();
        }
        let ns = t.elapsed().as_nanos() as f64 / N as f64;
        eprintln!("WATCHDOG_HEARTBEAT_OVERHEAD: {ns:.1} ns/op");
    }
}
