//! Low-overhead QPC profiling spans, per-thread/process OS telemetry, and Perfetto/Chrome Trace export.
//!
//! Spans use the exact same Windows `QueryPerformanceCounter` microsecond clock as `tools/planor-rec`,
//! allowing visual frame gaps (`report.json`) to be joined directly to Planor internal spans.

use crate::diag;
use crossbeam_queue::ArrayQueue;
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    ffi::c_void,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU64, Ordering},
    },
};

#[repr(C)]
#[derive(Default)]
struct FileTime {
    low: u32,
    high: u32,
}
impl FileTime {
    fn as_ms(&self) -> f64 {
        let ticks = ((self.high as u64) << 32) | (self.low as u64);
        ticks as f64 / 10_000.0
    }
}

#[repr(C)]
#[derive(Default)]
struct ProcessMemoryCountersEx {
    cb: u32,
    page_fault_count: u32,
    peak_working_set_size: usize,
    working_set_size: usize,
    quota_peak_paged_pool_usage: usize,
    quota_paged_pool_usage: usize,
    quota_peak_non_paged_pool_usage: usize,
    quota_non_paged_pool_usage: usize,
    pagefile_usage: usize,
    peak_pagefile_usage: usize,
    private_usage: usize,
}

const DUPLICATE_SAME_ACCESS: u32 = 0x0000_0002;
const GR_GDIOBJECTS: u32 = 0;
const GR_USEROBJECTS: u32 = 1;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn QueryPerformanceCounter(lpPerformanceCount: *mut i64) -> i32;
    fn QueryPerformanceFrequency(lpFrequency: *mut i64) -> i32;
    fn GetCurrentProcess() -> *mut c_void;
    fn GetCurrentThread() -> *mut c_void;
    fn GetCurrentThreadId() -> u32;
    fn GetCurrentProcessId() -> u32;
    fn DuplicateHandle(
        hSourceProcessHandle: *mut c_void,
        hSourceHandle: *mut c_void,
        hTargetProcessHandle: *mut c_void,
        lpTargetHandle: *mut *mut c_void,
        dwDesiredAccess: u32,
        bInheritHandle: i32,
        dwOptions: u32,
    ) -> i32;
    fn GetProcessTimes(
        hProcess: *mut c_void,
        lpCreationTime: *mut FileTime,
        lpExitTime: *mut FileTime,
        lpKernelTime: *mut FileTime,
        lpUserTime: *mut FileTime,
    ) -> i32;
    fn GetThreadTimes(
        hThread: *mut c_void,
        lpCreationTime: *mut FileTime,
        lpExitTime: *mut FileTime,
        lpKernelTime: *mut FileTime,
        lpUserTime: *mut FileTime,
    ) -> i32;
    fn GetProcessHandleCount(hProcess: *mut c_void, pdwHandleCount: *mut u32) -> i32;
    fn K32GetProcessMemoryInfo(
        Process: *mut c_void,
        ppsmemCounters: *mut ProcessMemoryCountersEx,
        cb: u32,
    ) -> i32;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn GetGuiResources(hProcess: *mut c_void, uiFlags: u32) -> u32;
}

static QPC_FREQ: AtomicI64 = AtomicI64::new(0);

#[inline]
pub fn qpc_frequency() -> i64 {
    let f = QPC_FREQ.load(Ordering::Relaxed);
    if f > 0 {
        return f;
    }
    qpc_frequency_init()
}

#[cold]
fn qpc_frequency_init() -> i64 {
    let mut f = 0i64;
    unsafe { QueryPerformanceFrequency(&mut f) };
    let f = if f <= 0 { 10_000_000 } else { f };
    QPC_FREQ.store(f, Ordering::Relaxed);
    f
}

#[inline]
pub fn qpc_ticks() -> i64 {
    let mut c = 0i64;
    unsafe { QueryPerformanceCounter(&mut c) };
    c
}

#[inline]
fn ticks_to_us_with_freq(ticks: i64, f: i64) -> i64 {
    if f == 10_000_000 {
        ticks / 10
    } else {
        ((ticks as i128 * 1_000_000i128) / f as i128) as i64
    }
}

#[inline]
pub fn qpc_us() -> i64 {
    ticks_to_us_with_freq(qpc_ticks(), qpc_frequency())
}

#[inline]
pub fn current_tid() -> u32 {
    unsafe { GetCurrentThreadId() }
}

pub fn current_pid() -> u32 {
    unsafe { GetCurrentProcessId() }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[repr(u8)]
pub enum SpanKind {
    Idle = 0,
    DaemonTick = 1,
    DaemonLayout = 2,
    DaemonEvent = 3,
    DaemonHoles = 4,
    DaemonScan = 5,
    DaemonIpc = 6,
    DaemonJournal = 7,
    DaemonTopology = 8,
    RenderScene = 9,
    RenderHosts = 10,
    RenderSources = 11,
    RenderFrames = 12,
    RenderDraw = 13,
    RenderDwmFlush = 14,
    RenderVerify = 15,
    RenderRgnHoles = 16,
    Win32Place = 17,
    HookMouse = 18,
    HookKeyboard = 19,
    InputContacts = 20,
    GestureToPlace = 21,
    StartupFirstPlace = 22,
    /// GPU execution time of one overlay draw (D3D11 timestamp queries), recorded frames later.
    GpuDraw = 23,
    DaemonScanEnumerate = 24,
    DaemonScanManage = 25,
}

impl SpanKind {
    pub const ALL: [SpanKind; 25] = [
        SpanKind::DaemonTick,
        SpanKind::DaemonLayout,
        SpanKind::DaemonEvent,
        SpanKind::DaemonHoles,
        SpanKind::DaemonScan,
        SpanKind::DaemonIpc,
        SpanKind::DaemonJournal,
        SpanKind::DaemonTopology,
        SpanKind::RenderScene,
        SpanKind::RenderHosts,
        SpanKind::RenderSources,
        SpanKind::RenderFrames,
        SpanKind::RenderDraw,
        SpanKind::RenderDwmFlush,
        SpanKind::RenderVerify,
        SpanKind::RenderRgnHoles,
        SpanKind::Win32Place,
        SpanKind::HookMouse,
        SpanKind::HookKeyboard,
        SpanKind::InputContacts,
        SpanKind::GestureToPlace,
        SpanKind::StartupFirstPlace,
        SpanKind::GpuDraw,
        SpanKind::DaemonScanEnumerate,
        SpanKind::DaemonScanManage,
    ];

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => SpanKind::DaemonTick,
            2 => SpanKind::DaemonLayout,
            3 => SpanKind::DaemonEvent,
            4 => SpanKind::DaemonHoles,
            5 => SpanKind::DaemonScan,
            6 => SpanKind::DaemonIpc,
            7 => SpanKind::DaemonJournal,
            8 => SpanKind::DaemonTopology,
            9 => SpanKind::RenderScene,
            10 => SpanKind::RenderHosts,
            11 => SpanKind::RenderSources,
            12 => SpanKind::RenderFrames,
            13 => SpanKind::RenderDraw,
            14 => SpanKind::RenderDwmFlush,
            15 => SpanKind::RenderVerify,
            16 => SpanKind::RenderRgnHoles,
            17 => SpanKind::Win32Place,
            18 => SpanKind::HookMouse,
            19 => SpanKind::HookKeyboard,
            20 => SpanKind::InputContacts,
            21 => SpanKind::GestureToPlace,
            22 => SpanKind::StartupFirstPlace,
            23 => SpanKind::GpuDraw,
            24 => SpanKind::DaemonScanEnumerate,
            25 => SpanKind::DaemonScanManage,
            _ => SpanKind::Idle,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            SpanKind::Idle => "idle",
            SpanKind::DaemonTick => "daemon.tick",
            SpanKind::DaemonLayout => "daemon.layout",
            SpanKind::DaemonEvent => "daemon.event",
            SpanKind::DaemonHoles => "daemon.holes",
            SpanKind::DaemonScan => "daemon.scan",
            SpanKind::DaemonIpc => "daemon.ipc",
            SpanKind::DaemonJournal => "daemon.journal",
            SpanKind::DaemonTopology => "daemon.topology",
            SpanKind::RenderScene => "render.scene",
            SpanKind::RenderHosts => "render.hosts",
            SpanKind::RenderSources => "render.sources",
            SpanKind::RenderFrames => "render.frames",
            SpanKind::RenderDraw => "render.draw",
            SpanKind::RenderDwmFlush => "render.dwm_flush",
            SpanKind::RenderVerify => "render.verify",
            SpanKind::RenderRgnHoles => "render.rgn_holes",
            SpanKind::Win32Place => "win32.place",
            SpanKind::HookMouse => "hook.mouse",
            SpanKind::HookKeyboard => "hook.keyboard",
            SpanKind::InputContacts => "input.contacts",
            SpanKind::GestureToPlace => "gesture.to_place",
            SpanKind::StartupFirstPlace => "startup.first_place",
            SpanKind::GpuDraw => "gpu.draw",
            SpanKind::DaemonScanEnumerate => "daemon.scan.enumerate",
            SpanKind::DaemonScanManage => "daemon.scan.manage",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.name() == name)
    }

    pub fn category(self) -> &'static str {
        match self {
            SpanKind::Idle => "idle",
            SpanKind::DaemonTick
            | SpanKind::DaemonLayout
            | SpanKind::DaemonEvent
            | SpanKind::DaemonHoles
            | SpanKind::DaemonScan
            | SpanKind::DaemonIpc
            | SpanKind::DaemonJournal
            | SpanKind::DaemonTopology
            | SpanKind::DaemonScanEnumerate
            | SpanKind::DaemonScanManage => "daemon",
            SpanKind::RenderScene
            | SpanKind::RenderHosts
            | SpanKind::RenderSources
            | SpanKind::RenderFrames
            | SpanKind::RenderDraw
            | SpanKind::RenderDwmFlush
            | SpanKind::RenderVerify
            | SpanKind::RenderRgnHoles => "render",
            SpanKind::Win32Place => "win32",
            SpanKind::HookMouse | SpanKind::HookKeyboard | SpanKind::InputContacts => "input",
            SpanKind::GestureToPlace | SpanKind::StartupFirstPlace => "e2e",
            SpanKind::GpuDraw => "gpu",
        }
    }

    pub fn slow_threshold_us(self) -> u64 {
        match self {
            SpanKind::HookMouse | SpanKind::HookKeyboard => 5_000,
            SpanKind::GestureToPlace => 16_000,
            SpanKind::RenderScene => 30_000,
            SpanKind::StartupFirstPlace => 600_000,
            SpanKind::GpuDraw => 8_000,
            _ => 100_000,
        }
    }

    pub fn is_daemon_thread(self) -> bool {
        matches!(
            self,
            SpanKind::DaemonTick
                | SpanKind::DaemonLayout
                | SpanKind::DaemonEvent
                | SpanKind::DaemonHoles
                | SpanKind::DaemonScan
                | SpanKind::DaemonIpc
                | SpanKind::DaemonJournal
                | SpanKind::DaemonTopology
                | SpanKind::DaemonScanEnumerate
                | SpanKind::DaemonScanManage
        )
    }

    pub fn is_render_thread(self) -> bool {
        matches!(
            self,
            SpanKind::RenderScene
                | SpanKind::RenderHosts
                | SpanKind::RenderSources
                | SpanKind::RenderFrames
                | SpanKind::RenderDraw
                | SpanKind::RenderDwmFlush
                | SpanKind::RenderVerify
                | SpanKind::RenderRgnHoles
        )
    }
}

#[derive(Clone, Copy)]
struct SpanRecord {
    kind: SpanKind,
    start_qpc_us: i64,
    dur_us: u64,
    tid: u32,
    arg: u64,
}

#[derive(Clone)]
struct InstantMarker {
    name: &'static str,
    cat: &'static str,
    qpc_us: i64,
    tid: u32,
    detail: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct CounterSample {
    pub qpc_us: i64,
    pub uptime_ms: u64,
    pub cpu_pct: f64,
    pub working_set_mb: f64,
    pub private_mb: f64,
    pub gdi_objects: u32,
    pub user_objects: u32,
    pub os_handles: u32,
    pub gpu: crate::gpu::GpuSample,
}

#[derive(Clone)]
struct ThreadEntry {
    name: &'static str,
    tid: u32,
    handle: isize,
}

static PERF_ENABLED: AtomicBool = AtomicBool::new(true);
static DIAG_TRACE_ENABLED: AtomicBool = AtomicBool::new(false);
static START_QPC_US: AtomicI64 = AtomicI64::new(0);
static FIRST_PLACE_US: AtomicI64 = AtomicI64::new(-1);
static STALL_COUNT: AtomicU64 = AtomicU64::new(0);

pub static DAEMON_HEARTBEAT_QPC_US: AtomicI64 = AtomicI64::new(0);
pub static RENDER_HEARTBEAT_QPC_US: AtomicI64 = AtomicI64::new(0);
pub static DAEMON_SPAN_ID: AtomicU8 = AtomicU8::new(0);
pub static RENDER_SPAN_ID: AtomicU8 = AtomicU8::new(0);

const SPAN_QUEUE_CAP: usize = 16_384;
const RING_CAP: usize = 32_768;
const MARKER_RING_CAP: usize = 2_048;
const COUNTER_CAP: usize = 480;

struct Store {
    queue: ArrayQueue<SpanRecord>,
    markers_queue: ArrayQueue<InstantMarker>,
    agg: Mutex<AggState>,
    threads: Mutex<Vec<ThreadEntry>>,
}

struct AggState {
    buckets: [Vec<u64>; 26],
    max_record: [Option<(i64, u64, u32, u64)>; 26],
    ring: VecDeque<SpanRecord>,
    markers: VecDeque<InstantMarker>,
    counters: VecDeque<CounterSample>,
    last_cpu_ms: Option<(i64, f64)>,
}

impl Default for AggState {
    fn default() -> Self {
        Self {
            buckets: std::array::from_fn(|_| Vec::new()),
            max_record: [None; 26],
            ring: VecDeque::with_capacity(4096),
            markers: VecDeque::with_capacity(256),
            counters: VecDeque::with_capacity(COUNTER_CAP),
            last_cpu_ms: None,
        }
    }
}

static STORE: OnceLock<Store> = OnceLock::new();

fn store() -> &'static Store {
    STORE.get_or_init(|| Store {
        queue: ArrayQueue::new(SPAN_QUEUE_CAP),
        markers_queue: ArrayQueue::new(1024),
        agg: Mutex::new(AggState::default()),
        threads: Mutex::new(Vec::new()),
    })
}

pub fn init(diag_enabled: bool) {
    let enabled = std::env::var("PLANOR_PERF").as_deref() != Ok("0");
    PERF_ENABLED.store(enabled, Ordering::Relaxed);
    DIAG_TRACE_ENABLED.store(diag_enabled, Ordering::Relaxed);
    let now = qpc_us();
    let _ = START_QPC_US.compare_exchange(0, now, Ordering::SeqCst, Ordering::Relaxed);
    DAEMON_HEARTBEAT_QPC_US.store(now, Ordering::Relaxed);
    RENDER_HEARTBEAT_QPC_US.store(now, Ordering::Relaxed);
    let _ = store();
}

pub fn set_diag_enabled(enabled: bool) {
    DIAG_TRACE_ENABLED.store(enabled, Ordering::Relaxed);
}

#[cfg(test)]
pub fn set_enabled(enabled: bool) {
    PERF_ENABLED.store(enabled, Ordering::Relaxed);
}

pub fn is_enabled() -> bool {
    PERF_ENABLED.load(Ordering::Relaxed)
}

/// Set when the daemon starts handling `stop`: restoring every managed window is deliberate work that takes hundreds
/// of ms with many windows, and the process exits right after it. The watchdog allows it longer (see `watchdog`).
pub static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

#[inline]
pub fn heartbeat_daemon() {
    DAEMON_HEARTBEAT_QPC_US.store(qpc_us(), Ordering::Relaxed);
}

#[inline]
pub fn heartbeat_render() {
    RENDER_HEARTBEAT_QPC_US.store(qpc_us(), Ordering::Relaxed);
}

pub fn note_stall() -> u64 {
    STALL_COUNT.fetch_add(1, Ordering::Relaxed) + 1
}

pub fn stall_count() -> u64 {
    STALL_COUNT.load(Ordering::Relaxed)
}

pub fn register_thread(name: &'static str) {
    unsafe {
        let proc_h = GetCurrentProcess();
        let thr_h = GetCurrentThread();
        let mut dup: *mut c_void = std::ptr::null_mut();
        let ok = DuplicateHandle(proc_h, thr_h, proc_h, &mut dup, 0, 0, DUPLICATE_SAME_ACCESS);
        let tid = current_tid();
        if ok != 0
            && let Ok(mut list) = store().threads.lock()
            && !list.iter().any(|t| t.tid == tid)
        {
            list.push(ThreadEntry {
                name,
                tid,
                handle: dup as isize,
            });
        }
    }
}

pub struct SpanGuard {
    kind: SpanKind,
    start_ticks: i64,
    prev_span: u8,
    arg: u64,
    active: bool,
}

impl SpanGuard {
    #[inline]
    pub fn new(kind: SpanKind) -> Self {
        Self::with_arg(kind, 0)
    }

    #[inline]
    pub fn with_arg(kind: SpanKind, arg: u64) -> Self {
        if !PERF_ENABLED.load(Ordering::Relaxed) {
            return Self {
                kind,
                start_ticks: 0,
                prev_span: 0,
                arg,
                active: false,
            };
        }
        let prev_span = if kind.is_daemon_thread() {
            let prev = DAEMON_SPAN_ID.load(Ordering::Relaxed);
            DAEMON_SPAN_ID.store(kind as u8, Ordering::Relaxed);
            prev
        } else if kind.is_render_thread() {
            let prev = RENDER_SPAN_ID.load(Ordering::Relaxed);
            RENDER_SPAN_ID.store(kind as u8, Ordering::Relaxed);
            prev
        } else {
            0
        };
        Self {
            kind,
            start_ticks: qpc_ticks(),
            prev_span,
            arg,
            active: true,
        }
    }
}

impl Drop for SpanGuard {
    #[inline]
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        if self.kind.is_daemon_thread() {
            DAEMON_SPAN_ID.store(self.prev_span, Ordering::Relaxed);
        } else if self.kind.is_render_thread() {
            RENDER_SPAN_ID.store(self.prev_span, Ordering::Relaxed);
        }
        let end_ticks = qpc_ticks();
        let f = qpc_frequency();
        let (start_us, dur_us) = if f == 10_000_000 {
            (
                self.start_ticks / 10,
                end_ticks.saturating_sub(self.start_ticks).max(0) as u64 / 10,
            )
        } else {
            let start_us = ticks_to_us_with_freq(self.start_ticks, f);
            let end_us = ticks_to_us_with_freq(end_ticks, f);
            (start_us, (end_us - start_us).max(0) as u64)
        };
        push_span(self.kind, start_us, dur_us, self.arg);
    }
}

#[inline]
fn push_span(kind: SpanKind, start_qpc_us: i64, dur_us: u64, arg: u64) {
    let tid = current_tid();
    let frame = if kind.is_render_thread() || matches!(kind, SpanKind::GpuDraw) {
        crate::obs::frame_id()
    } else {
        0
    };
    if crate::obs::active() {
        crate::obs::emit(crate::obs::Record::Span {
            t: start_qpc_us,
            dur: dur_us,
            name: kind.name(),
            cat: kind.category(),
            tid,
            arg,
            frame,
        });
    }
    if crate::db::writer_is_active() && crate::db::current_diag().eff_spans() {
        crate::db::emit(crate::db::DbEvent::Span {
            qpc_us: start_qpc_us,
            dur_us,
            name: kind.name(),
            cat: kind.category(),
            tid,
            arg,
            render_frame_id: frame,
        });
    }
    let _ = store().queue.force_push(SpanRecord {
        kind,
        start_qpc_us,
        dur_us,
        tid,
        arg,
    });
    if DIAG_TRACE_ENABLED.load(Ordering::Relaxed) && dur_us >= kind.slow_threshold_us() {
        diag::trace(format!(
            "SLOW {} {:.2} ms qpc_us={}",
            kind.name(),
            dur_us as f64 / 1000.0,
            start_qpc_us
        ));
    }
}

/// Record a span measured elsewhere (GPU timestamps).
pub fn record_span(kind: SpanKind, start_qpc_us: i64, dur_us: u64, arg: u64) {
    if PERF_ENABLED.load(Ordering::Relaxed) {
        push_span(kind, start_qpc_us, dur_us, arg);
    }
}

pub fn record_duration_from(kind: SpanKind, start_qpc_us: i64, arg: u64) {
    if !PERF_ENABLED.load(Ordering::Relaxed) || start_qpc_us <= 0 {
        return;
    }
    let now = qpc_us();
    let dur_us = (now - start_qpc_us).max(0) as u64;
    push_span(kind, start_qpc_us, dur_us, arg);
}

pub fn mark_first_place_done() {
    let start = START_QPC_US.load(Ordering::Relaxed);
    if start <= 0 {
        return;
    }
    let now = qpc_us();
    let elapsed = (now - start).max(0);
    if FIRST_PLACE_US
        .compare_exchange(-1, elapsed, Ordering::SeqCst, Ordering::Relaxed)
        .is_ok()
    {
        push_span(SpanKind::StartupFirstPlace, start, elapsed as u64, 0);
    }
}

pub fn record_instant(name: &'static str, cat: &'static str, detail: impl Into<String>) {
    let detail = detail.into();
    let now = qpc_us();
    let tid = current_tid();
    if crate::obs::active() {
        crate::obs::emit(crate::obs::Record::Mark {
            t: now,
            name,
            cat,
            tid,
            detail: detail.clone(),
        });
    }
    if crate::db::writer_is_active() && crate::db::current_diag().eff_spans() {
        crate::db::emit(crate::db::DbEvent::Mark {
            qpc_us: now,
            name,
            cat,
            tid,
            detail: detail.clone(),
        });
    }
    if !PERF_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let _ = store().markers_queue.force_push(InstantMarker {
        name,
        cat,
        qpc_us: qpc_us(),
        tid: current_tid(),
        detail,
    });
}

fn drain_into(agg: &mut AggState) {
    let s = store();
    while let Some(rec) = s.queue.pop() {
        let idx = rec.kind as usize;
        if idx < agg.buckets.len() {
            agg.buckets[idx].push(rec.dur_us);
            let update_max = agg.max_record[idx]
                .as_ref()
                .is_none_or(|m| rec.dur_us > m.1);
            if update_max {
                agg.max_record[idx] = Some((rec.start_qpc_us, rec.dur_us, rec.tid, rec.arg));
            }
        }
        if agg.ring.len() == RING_CAP {
            agg.ring.pop_front();
        }
        agg.ring.push_back(rec);
    }
    while let Some(m) = s.markers_queue.pop() {
        if agg.markers.len() == MARKER_RING_CAP {
            agg.markers.pop_front();
        }
        agg.markers.push_back(m);
    }
}

pub fn sample_counters() {
    let now = qpc_us();
    let start = START_QPC_US.load(Ordering::Relaxed);
    let uptime_ms = if start > 0 {
        ((now - start).max(0) / 1000) as u64
    } else {
        0
    };
    let (user_ms, kernel_ms, ws_mb, priv_mb, gdi, user_objs, handles) = read_os_counters();
    let total_cpu_ms = user_ms + kernel_ms;
    // GPU counters come from their own thread (PDH and DXGI can take hundreds of ms to set up, which
    // must never delay the watchdog's stall checks); this only reads the latest sample.
    let gpu = crate::gpu::latest();
    let Ok(mut agg) = store().agg.lock() else {
        return;
    };
    drain_into(&mut agg);
    let cpu_pct = if let Some((prev_us, prev_cpu_ms)) = agg.last_cpu_ms {
        let dt_ms = ((now - prev_us).max(1) as f64) / 1000.0;
        ((total_cpu_ms - prev_cpu_ms).max(0.0) / dt_ms) * 100.0
    } else {
        0.0
    };
    agg.last_cpu_ms = Some((now, total_cpu_ms));
    if agg.counters.len() == COUNTER_CAP {
        agg.counters.pop_front();
    }
    let sample = CounterSample {
        qpc_us: now,
        uptime_ms,
        cpu_pct,
        working_set_mb: ws_mb,
        private_mb: priv_mb,
        gdi_objects: gdi,
        user_objects: user_objs,
        os_handles: handles,
        gpu,
    };
    let need_obs = crate::obs::active();
    let need_db = crate::db::writer_is_active() && crate::db::current_diag().eff_spans();
    if (need_obs || need_db)
        && let Ok(v) = serde_json::to_value(&sample)
    {
        if need_db {
            crate::db::emit(crate::db::DbEvent::Counters {
                qpc_us: now,
                cpu_pct: Some(sample.cpu_pct),
                ram_bytes: Some((sample.working_set_mb * 1024.0 * 1024.0) as i64),
                gdi_objs: Some(sample.gdi_objects as i64),
                user_objs: Some(sample.user_objects as i64),
                handles: Some(sample.os_handles as i64),
                gpu_draw_us: None,
                gpu_engine_pct: sample.gpu.engine_pct,
                vram_bytes: sample.gpu.local_mb.map(|mb| (mb * 1024.0 * 1024.0) as i64),
                dwm_fps: sample.gpu.dwm_compose_fps,
                refresh_hz: sample.gpu.dwm_refresh_hz,
                sample_json: v.to_string(),
            });
        }
        if need_obs {
            crate::obs::emit(crate::obs::Record::Counters { t: now, sample: v });
        }
    }
    agg.counters.push_back(sample);
}

fn read_os_counters() -> (f64, f64, f64, f64, u32, u32, u32) {
    unsafe {
        let h = GetCurrentProcess();
        let (mut cr, mut ex, mut kt, mut ut) = (
            FileTime::default(),
            FileTime::default(),
            FileTime::default(),
            FileTime::default(),
        );
        GetProcessTimes(h, &mut cr, &mut ex, &mut kt, &mut ut);
        let mut mem = ProcessMemoryCountersEx {
            cb: std::mem::size_of::<ProcessMemoryCountersEx>() as u32,
            ..Default::default()
        };
        K32GetProcessMemoryInfo(h, &mut mem, mem.cb);
        let gdi = GetGuiResources(h, GR_GDIOBJECTS);
        let user_objs = GetGuiResources(h, GR_USEROBJECTS);
        let mut handles = 0u32;
        GetProcessHandleCount(h, &mut handles);
        (
            ut.as_ms(),
            kt.as_ms(),
            mem.working_set_size as f64 / (1024.0 * 1024.0),
            mem.private_usage as f64 / (1024.0 * 1024.0),
            gdi,
            user_objs,
            handles,
        )
    }
}

fn read_thread_times(handle: isize) -> (f64, f64) {
    if handle == 0 {
        return (0.0, 0.0);
    }
    unsafe {
        let (mut cr, mut ex, mut kt, mut ut) = (
            FileTime::default(),
            FileTime::default(),
            FileTime::default(),
            FileTime::default(),
        );
        if GetThreadTimes(handle as *mut c_void, &mut cr, &mut ex, &mut kt, &mut ut) != 0 {
            (ut.as_ms(), kt.as_ms())
        } else {
            (0.0, 0.0)
        }
    }
}

#[derive(Serialize)]
pub struct SpanStats {
    pub name: &'static str,
    pub category: &'static str,
    pub count: usize,
    pub total_us: u64,
    pub min_us: u64,
    pub avg_us: u64,
    pub p50_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
    pub max_us: u64,
    pub slow_count: usize,
    pub threshold_us: u64,
    /// Buckets: [<1ms, 1-4ms, 4-16ms, 16-50ms, 50-100ms, >=100ms]
    pub histogram: [u64; 6],
}

#[derive(Serialize)]
pub struct ProcessProfile {
    pub pid: u32,
    pub cpu_user_ms: f64,
    pub cpu_kernel_ms: f64,
    pub cpu_avg_pct: f64,
    pub working_set_mb: f64,
    pub peak_working_set_mb: f64,
    pub private_mb: f64,
    pub gdi_objects: u32,
    pub user_objects: u32,
    pub os_handles: u32,
    /// Latest GPU sample (engine utilisation, video memory, DWM composition rate).
    pub gpu: Option<crate::gpu::GpuSample>,
}

#[derive(Serialize)]
pub struct ThreadProfile {
    pub name: &'static str,
    pub tid: u32,
    pub cpu_user_ms: f64,
    pub cpu_kernel_ms: f64,
    pub span_count: usize,
    pub busy_us: u64,
}

#[derive(Serialize)]
pub struct SlowestSpan {
    pub name: &'static str,
    pub category: &'static str,
    pub qpc_us: i64,
    pub dur_us: u64,
    pub tid: u32,
    pub arg: u64,
}

#[derive(Serialize)]
pub struct PerfBudgets {
    pub startup_first_place_ms: Option<f64>,
    pub startup_budget_ms: f64,
    pub startup_ok: bool,
    pub render_scene_warm_p99_ms: Option<f64>,
    pub render_scene_budget_ms: f64,
    pub render_scene_ok: bool,
    pub gesture_to_place_p99_ms: Option<f64>,
    pub gesture_budget_ms: f64,
    pub gesture_ok: bool,
    /// Overlay draw (one host, one frame) and the daemon's per-tick work, p99, against the 120 Hz frame.
    pub draw_p99_ms: Option<f64>,
    pub draw_budget_ms: f64,
    pub draw_ok: bool,
    pub tick_p99_ms: Option<f64>,
    pub tick_budget_ms: f64,
    pub tick_ok: bool,
    pub hook_callbacks_max_ms: Option<f64>,
    pub hook_budget_ms: f64,
    pub hook_ok: bool,
    pub all_pass: bool,
}

#[derive(Serialize)]
pub struct PerfReport {
    pub schema_version: u32,
    pub enabled: bool,
    pub qpc_frequency: i64,
    pub qpc_now_us: i64,
    pub uptime_ms: u64,
    pub first_place_ms: Option<f64>,
    pub stalls: u64,
    pub process: ProcessProfile,
    pub threads: Vec<ThreadProfile>,
    pub spans: Vec<SpanStats>,
    pub slowest_spans: Vec<SlowestSpan>,
    pub frame_telemetry: Option<serde_json::Value>,
    pub counters: Vec<CounterSample>,
    pub budgets: PerfBudgets,
    /// Presented-frame intervals of animations, per action (late = over 1.5 refresh periods).
    pub animation: Vec<AnimationStats>,
}

fn percentile(sorted: &[u64], num: usize, den: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() - 1) * num) / den;
    sorted[idx]
}

pub fn build_report(frame_telemetry: Option<serde_json::Value>) -> PerfReport {
    let now = qpc_us();
    let start = START_QPC_US.load(Ordering::Relaxed);
    let uptime_ms = if start > 0 {
        ((now - start).max(0) / 1000) as u64
    } else {
        0
    };
    let (user_ms, kernel_ms, ws_mb, priv_mb, gdi, user_objs, handles) = read_os_counters();
    let peak_ws_mb = unsafe {
        let mut mem = ProcessMemoryCountersEx {
            cb: std::mem::size_of::<ProcessMemoryCountersEx>() as u32,
            ..Default::default()
        };
        K32GetProcessMemoryInfo(GetCurrentProcess(), &mut mem, mem.cb);
        mem.peak_working_set_size as f64 / (1024.0 * 1024.0)
    };
    let cpu_avg_pct = if uptime_ms > 0 {
        ((user_ms + kernel_ms) / uptime_ms as f64) * 100.0
    } else {
        0.0
    };

    let mut spans = Vec::new();
    let mut ring_copy = Vec::new();
    let mut counters = Vec::new();
    if let Ok(mut agg) = store().agg.lock() {
        drain_into(&mut agg);
        for kind in SpanKind::ALL {
            let vals = &agg.buckets[kind as usize];
            if vals.is_empty() {
                continue;
            }
            let mut sorted = vals.clone();
            sorted.sort_unstable();
            let total_us: u64 = sorted.iter().sum();
            let min_us = sorted[0];
            let max_us = sorted[sorted.len() - 1];
            let avg_us = total_us / sorted.len() as u64;
            let p50_us = percentile(&sorted, 50, 100);
            let p95_us = percentile(&sorted, 95, 100);
            let p99_us = percentile(&sorted, 99, 100);
            let thr = kind.slow_threshold_us();
            let slow_count = sorted.iter().filter(|&&v| v >= thr).count();
            let mut histogram = [0u64; 6];
            for &v in &sorted {
                let b = if v < 1_000 {
                    0
                } else if v < 4_000 {
                    1
                } else if v < 16_000 {
                    2
                } else if v < 50_000 {
                    3
                } else if v < 100_000 {
                    4
                } else {
                    5
                };
                histogram[b] += 1;
            }
            spans.push(SpanStats {
                name: kind.name(),
                category: kind.category(),
                count: sorted.len(),
                total_us,
                min_us,
                avg_us,
                p50_us,
                p95_us,
                p99_us,
                max_us,
                slow_count,
                threshold_us: thr,
                histogram,
            });
        }
        ring_copy.extend(agg.ring.iter().copied());
        counters.extend(agg.counters.iter().cloned());
    }

    let mut slowest_spans: Vec<SlowestSpan> = ring_copy
        .iter()
        .map(|r| SlowestSpan {
            name: r.kind.name(),
            category: r.kind.category(),
            qpc_us: r.start_qpc_us,
            dur_us: r.dur_us,
            tid: r.tid,
            arg: r.arg,
        })
        .collect();
    slowest_spans.sort_by_key(|a| std::cmp::Reverse(a.dur_us));
    slowest_spans.truncate(20);

    let threads = if let Ok(list) = store().threads.lock() {
        list.iter()
            .map(|t| {
                let (tu, tk) = read_thread_times(t.handle);
                let mut span_count = 0usize;
                let mut busy_us = 0u64;
                for r in &ring_copy {
                    if r.tid == t.tid {
                        span_count += 1;
                        busy_us += r.dur_us;
                    }
                }
                ThreadProfile {
                    name: t.name,
                    tid: t.tid,
                    cpu_user_ms: tu,
                    cpu_kernel_ms: tk,
                    span_count,
                    busy_us,
                }
            })
            .collect()
    } else {
        Vec::new()
    };

    // Warm scene budget: exclude startup scene (epoch 1) when calculating warm render_scene p99.
    let warm_scene_samples: Vec<u64> = ring_copy
        .iter()
        .filter(|r| r.kind == SpanKind::RenderScene && r.arg > 1)
        .map(|r| r.dur_us)
        .collect();
    let render_scene_warm_p99_ms = if !warm_scene_samples.is_empty() {
        let mut s = warm_scene_samples;
        s.sort_unstable();
        Some(percentile(&s, 99, 100) as f64 / 1000.0)
    } else {
        spans
            .iter()
            .find(|s| s.name == "render.scene")
            .map(|s| s.p99_us as f64 / 1000.0)
    };
    let gesture_to_place_p99_ms = spans
        .iter()
        .find(|s| s.name == "gesture.to_place")
        .map(|s| s.p99_us as f64 / 1000.0);
    let hook_callbacks_max_ms = spans
        .iter()
        .filter(|s| s.name == "hook.mouse" || s.name == "hook.keyboard")
        .map(|s| s.max_us as f64 / 1000.0)
        .reduce(f64::max);

    let first_place_raw = FIRST_PLACE_US.load(Ordering::Relaxed);
    let first_place_ms = (first_place_raw >= 0).then_some(first_place_raw as f64 / 1000.0);
    // 120 Hz is the target on every screen: the budget is never looser than one 120 Hz frame (8.3 ms), even on a
    // 60 Hz rig, so a pass here means there is headroom for several high-refresh monitors.
    let frame_budget = planor::pacing::frame_budget_120_ms(refresh_us());
    let span_p99 = |name: &str| {
        spans
            .iter()
            .find(|s| s.name == name)
            .map(|s| s.p99_us as f64 / 1000.0)
    };
    let draw_p99_ms = span_p99("render.draw");
    let tick_p99_ms = span_p99("daemon.tick");

    let startup_ok = first_place_ms.is_none_or(|v| v < 600.0);
    let render_scene_ok = render_scene_warm_p99_ms.is_none_or(|v| v < frame_budget);
    // Input to presented frame includes waiting for the next vsync (one refresh period) plus the work itself, so its
    // budget is two real refresh periods: 33 ms on a 60 Hz screen, 16.6 ms at 120 Hz. The work spans stay under one
    // 120 Hz frame regardless.
    let gesture_budget = (planor::pacing::frame_budget_ms(refresh_us()) * 2.0).max(frame_budget);
    let gesture_ok = gesture_to_place_p99_ms.is_none_or(|v| v < gesture_budget);
    let hook_ok = hook_callbacks_max_ms.is_none_or(|v| v < 5.0);
    let draw_ok = draw_p99_ms.is_none_or(|v| v < frame_budget);
    let tick_ok = tick_p99_ms.is_none_or(|v| v < frame_budget);

    let budgets = PerfBudgets {
        startup_first_place_ms: first_place_ms,
        startup_budget_ms: 600.0,
        startup_ok,
        render_scene_warm_p99_ms,
        render_scene_budget_ms: frame_budget,
        render_scene_ok,
        gesture_to_place_p99_ms,
        gesture_budget_ms: gesture_budget,
        gesture_ok,
        draw_p99_ms,
        draw_budget_ms: frame_budget,
        draw_ok,
        tick_p99_ms,
        tick_budget_ms: frame_budget,
        tick_ok,
        hook_callbacks_max_ms,
        hook_budget_ms: 5.0,
        hook_ok,
        all_pass: startup_ok && render_scene_ok && gesture_ok && draw_ok && tick_ok && hook_ok,
    };

    PerfReport {
        schema_version: 1,
        enabled: is_enabled(),
        qpc_frequency: qpc_frequency(),
        qpc_now_us: now,
        uptime_ms,
        first_place_ms,
        stalls: stall_count(),
        process: ProcessProfile {
            pid: current_pid(),
            cpu_user_ms: user_ms,
            cpu_kernel_ms: kernel_ms,
            cpu_avg_pct,
            working_set_mb: ws_mb,
            peak_working_set_mb: peak_ws_mb,
            private_mb: priv_mb,
            gdi_objects: gdi,
            user_objects: user_objs,
            os_handles: handles,
            gpu: counters.last().map(|c| c.gpu),
        },
        threads,
        spans,
        slowest_spans,
        frame_telemetry,
        counters,
        budgets,
        animation: animation_stats(),
    }
}

pub fn format_summary(report: &PerfReport) -> String {
    let mut out = Vec::new();
    out.push(format!(
        "Planor perf (uptime {:.1}s, stalls {}, first_place {}, ws {:.1} MB, CPU {:.1}%, GDI {}, USER {}, handles {})",
        report.uptime_ms as f64 / 1000.0,
        report.stalls,
        report
            .first_place_ms
            .map(|v| format!("{v:.1}ms"))
            .unwrap_or_else(|| "n/a".into()),
        report.process.working_set_mb,
        report.process.cpu_avg_pct,
        report.process.gdi_objects,
        report.process.user_objects,
        report.process.os_handles
    ));
    if let Some(g) = report.process.gpu {
        let f = |v: Option<f64>, d: usize| {
            v.map(|v| format!("{v:.d$}"))
                .unwrap_or_else(|| "n/a".into())
        };
        out.push(format!(
            "GPU: engine {}% · VRAM local {} MB shared {} MB · DWM compose {} fps @ {} Hz (late {}, dropped {}, missed {})",
            f(g.engine_pct, 1),
            f(g.local_mb, 1),
            f(g.shared_mb, 1),
            f(g.dwm_compose_fps, 0),
            f(g.dwm_refresh_hz, 0),
            g.dwm_frames_late,
            g.dwm_frames_dropped,
            g.dwm_frames_missed
        ));
    }
    out.push(format!(
        "{:<22} {:>7} {:>8} {:>8} {:>8} {:>5}",
        "span", "count", "p50(ms)", "p99(ms)", "max(ms)", "slow"
    ));
    for s in &report.spans {
        out.push(format!(
            "{:<22} {:>7} {:>8.2} {:>8.2} {:>8.2} {:>5}",
            s.name,
            s.count,
            s.p50_us as f64 / 1000.0,
            s.p99_us as f64 / 1000.0,
            s.max_us as f64 / 1000.0,
            s.slow_count
        ));
    }
    for a in &report.animation {
        out.push(format!(
            "animation {:<14} frames {:>5}  late {:>4} ({:.1}%)  dropped {:>3}  p50 {:.1} ms  p95 {:.1} ms  worst {:.1} ms (refresh {:.1} ms, eff {:.0} Hz)",
            a.action,
            a.frames,
            a.late,
            a.late as f64 * 100. / a.frames.max(1) as f64,
            a.dropped,
            a.p50_ms,
            a.p95_ms,
            a.worst_ms,
            a.refresh_ms,
            a.effective_hz
        ));
    }
    out.push(format!(
        "Budgets: startup={} (<600ms) scene_warm={} (<{:.1}ms) gesture={} (<{:.1}ms) draw={} (<{:.1}ms) tick={} (<{:.1}ms) hooks={} (<5ms) -> {}",
        if report.budgets.startup_ok { "PASS" } else { "FAIL" },
        if report.budgets.render_scene_ok { "PASS" } else { "FAIL" },
        report.budgets.render_scene_budget_ms,
        if report.budgets.gesture_ok { "PASS" } else { "FAIL" },
        report.budgets.gesture_budget_ms,
        if report.budgets.draw_ok { "PASS" } else { "FAIL" },
        report.budgets.draw_budget_ms,
        if report.budgets.tick_ok { "PASS" } else { "FAIL" },
        report.budgets.tick_budget_ms,
        if report.budgets.hook_ok { "PASS" } else { "FAIL" },
        if report.budgets.all_pass { "ALL PASS" } else { "BREACH" },
    ));
    out.join("\n")
}

pub fn reset() {
    reset_frames();
    let s = store();
    while s.queue.pop().is_some() {}
    while s.markers_queue.pop().is_some() {}
    if let Ok(mut agg) = s.agg.lock() {
        for b in &mut agg.buckets {
            b.clear();
        }
        agg.max_record = [None; 26];
        agg.ring.clear();
        agg.markers.clear();
        agg.counters.clear();
    }
    STALL_COUNT.store(0, Ordering::Relaxed);
}

/// Export Perfetto / Chrome Trace JSON using the exact QPC microsecond clock shared with `planor-rec`.
pub fn export_chrome_trace(seconds: Option<u64>) -> serde_json::Value {
    let now = qpc_us();
    let cutoff = seconds.map(|s| now.saturating_sub(s as i64 * 1_000_000));
    let pid = current_pid();
    let mut events = Vec::<serde_json::Value>::new();

    events.push(serde_json::json!({
        "ph": "M",
        "pid": pid,
        "tid": 0,
        "name": "process_name",
        "args": { "name": "planor" }
    }));

    if let Ok(list) = store().threads.lock() {
        for t in list.iter() {
            events.push(serde_json::json!({
                "ph": "M",
                "pid": pid,
                "tid": t.tid,
                "name": "thread_name",
                "args": { "name": t.name }
            }));
        }
    }

    if let Ok(mut agg) = store().agg.lock() {
        drain_into(&mut agg);
        for rec in &agg.ring {
            if cutoff.is_some_and(|c| rec.start_qpc_us < c) {
                continue;
            }
            events.push(serde_json::json!({
                "ph": "X",
                "pid": pid,
                "tid": rec.tid,
                "cat": rec.kind.category(),
                "name": rec.kind.name(),
                "ts": rec.start_qpc_us,
                "dur": rec.dur_us,
                "args": {
                    "qpc_us": rec.start_qpc_us,
                    "arg": rec.arg,
                }
            }));
        }
        for m in &agg.markers {
            if cutoff.is_some_and(|c| m.qpc_us < c) {
                continue;
            }
            events.push(serde_json::json!({
                "ph": "i",
                "pid": pid,
                "tid": m.tid,
                "cat": m.cat,
                "name": m.name,
                "s": "p",
                "ts": m.qpc_us,
                "args": { "detail": m.detail }
            }));
        }
        for c in &agg.counters {
            if cutoff.is_some_and(|cut| c.qpc_us < cut) {
                continue;
            }
            events.push(serde_json::json!({
                "ph": "C",
                "pid": pid,
                "name": "planor.resources",
                "ts": c.qpc_us,
                "args": {
                    "cpu_pct": c.cpu_pct,
                    "working_set_mb": c.working_set_mb,
                    "private_mb": c.private_mb,
                    "gdi_objects": c.gdi_objects,
                    "user_objects": c.user_objects,
                    "os_handles": c.os_handles,
                    "gpu_engine_pct": c.gpu.engine_pct,
                    "gpu_local_mb": c.gpu.local_mb,
                    "dwm_compose_fps": c.gpu.dwm_compose_fps,
                }
            }));
        }
    }

    serde_json::json!({
        "schema_version": 1,
        "clock": "qpc_us",
        "qpc_frequency": qpc_frequency(),
        "qpc_now_us": now,
        "displayTimeUnit": "ms",
        "traceEvents": events,
    })
}

#[cfg(test)]
pub(crate) static TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn perf_span_overhead_benchmark() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        init(false);
        reset();
        const N: usize = 500_000;

        set_enabled(false);
        let t0 = std::time::Instant::now();
        for _ in 0..N {
            let _g = SpanGuard::new(SpanKind::DaemonTick);
        }
        let off_ns = t0.elapsed().as_nanos() as f64 / N as f64;

        set_enabled(true);
        let t1 = std::time::Instant::now();
        for _ in 0..N {
            let _g = SpanGuard::new(SpanKind::DaemonTick);
        }
        let on_ns = t1.elapsed().as_nanos() as f64 / N as f64;

        eprintln!(
            "PERF_SPAN_OVERHEAD: enabled=false -> {:.1} ns/span, enabled=true -> {:.1} ns/span",
            off_ns, on_ns
        );
        // Drain and verify Chrome trace JSON structure.
        let trace = export_chrome_trace(Some(60));
        assert_eq!(trace["clock"], "qpc_us");
        assert!(
            trace["traceEvents"]
                .as_array()
                .is_some_and(|a| !a.is_empty())
        );
        let report = build_report(None);
        assert!(report.spans.iter().any(|s| s.name == "daemon.tick"));
        reset();
    }

    #[test]
    fn daemon_scan_phase_spans_are_classified_and_round_trip() {
        for (kind, name) in [
            (SpanKind::DaemonScanEnumerate, "daemon.scan.enumerate"),
            (SpanKind::DaemonScanManage, "daemon.scan.manage"),
        ] {
            assert_eq!(kind.name(), name);
            assert_eq!(SpanKind::from_name(name), Some(kind));
            assert_eq!(SpanKind::from_u8(kind as u8), kind);
            assert!(kind.is_daemon_thread());
            assert_eq!(kind.category(), "daemon");
        }
    }

    #[test]
    fn current_tid_matches_os_across_threads() {
        let main_tid = current_tid();
        assert_eq!(main_tid, unsafe { GetCurrentThreadId() });
        assert_ne!(main_tid, 0);
        let child_tid = std::thread::spawn(|| {
            let tid = current_tid();
            assert_eq!(tid, unsafe { GetCurrentThreadId() });
            tid
        })
        .join()
        .unwrap();
        assert_ne!(child_tid, 0);
        assert_ne!(child_tid, main_tid);
    }

    #[test]
    fn ticks_to_us_matches_reference_for_10mhz_and_other_freqs() {
        for ticks in [0i64, 1, 9, 10, 15, 123_456_789, -15, i64::MAX / 2] {
            let ref_us = ((ticks as i128 * 1_000_000i128) / 10_000_000i128) as i64;
            assert_eq!(ticks_to_us_with_freq(ticks, 10_000_000), ref_us);
        }
        assert_eq!(ticks_to_us_with_freq(3_579_545, 3_579_545), 1_000_000);
        assert_eq!(ticks_to_us_with_freq(24_000_000, 24_000_000), 1_000_000);
        assert_eq!(ticks_to_us_with_freq(12_000, 24_000_000), 500);
    }
}

// ---- Animation smoothness: presented-frame intervals per action ----

#[derive(Clone, Default, Serialize)]
pub struct AnimationStats {
    pub action: String,
    /// Frame intervals measured (frames after the first of each animated scene).
    pub frames: u64,
    /// Intervals longer than 1.5 refresh periods: a visible hitch.
    pub late: u64,
    /// Intervals longer than 2.5 refresh periods: at least two frames lost.
    pub dropped: u64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub worst_ms: f64,
    pub refresh_ms: f64,
    pub min_refresh_ms: f64,
    pub max_refresh_ms: f64,
    pub effective_hz: f64,
}

static FRAMES: Mutex<Vec<(&'static str, planor::pacing::FrameSample)>> = Mutex::new(Vec::new());

/// One presented frame of an animated scene, `interval_us` after the previous one, measured against
/// the display refresh period `refresh_us` active for that frame.
pub fn record_frame_with_refresh(action: &'static str, interval_us: u64, refresh_us: f64) {
    if !PERF_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let sample = planor::pacing::FrameSample {
        interval_us,
        refresh_us: planor::pacing::effective_refresh_us(Some(refresh_us), None),
    };
    if let Ok(mut f) = FRAMES.lock() {
        if f.len() >= 20_000 {
            f.drain(..5_000);
        }
        f.push((action, sample));
    }
    if planor::pacing::classify_frame(sample) != planor::pacing::FrameVerdict::Ok {
        record_instant(
            "JANK",
            "render",
            format!(
                "action={action} interval_ms={:.1} refresh_ms={:.1}",
                interval_us as f64 / 1000.,
                sample.refresh_us / 1000.
            ),
        );
    }
}

/// One presented frame of an animated scene, `interval_us` after the previous one.
#[allow(dead_code)]
pub fn record_frame(action: &'static str, interval_us: u64) {
    record_frame_with_refresh(action, interval_us, refresh_us());
}

fn refresh_us() -> f64 {
    let gpu_us = crate::gpu::latest()
        .dwm_refresh_hz
        .and_then(planor::pacing::clamp_hz)
        .map(planor::pacing::period_us);
    let dwm_us = gpu_us.or_else(crate::win32::dwm_refresh_period_us);
    planor::pacing::effective_refresh_us(dwm_us, None)
}

pub fn animation_stats() -> Vec<AnimationStats> {
    let frames = FRAMES.lock().map(|f| f.clone()).unwrap_or_default();
    let mut by: std::collections::BTreeMap<&'static str, Vec<planor::pacing::FrameSample>> =
        Default::default();
    for (a, sample) in frames {
        by.entry(a).or_default().push(sample);
        by.entry("all").or_default().push(sample);
    }
    by.into_iter()
        .map(|(action, v)| {
            let s = planor::pacing::summarize_frames(&v);
            AnimationStats {
                action: action.to_string(),
                frames: s.frames,
                late: s.late,
                dropped: s.dropped,
                p50_ms: s.p50_ms,
                p95_ms: s.p95_ms,
                worst_ms: s.worst_ms,
                refresh_ms: s.refresh_ms,
                min_refresh_ms: s.min_refresh_ms,
                max_refresh_ms: s.max_refresh_ms,
                effective_hz: s.effective_hz,
            }
        })
        .collect()
}

pub fn reset_frames() {
    if let Ok(mut f) = FRAMES.lock() {
        f.clear();
    }
}

// ---- Unified obs.jsonl snapshot & offline perf/trace views (#127) ----

/// Build a valid `obs.jsonl` snapshot from the daemon's in-memory recent trace ring, span ring,
/// instant markers and counter samples on the shared QPC microsecond clock. Used by Win+W note
/// bundles, watchdog stall bundles, and `planor perf --bundle` in place of the retired `trace.log`.
pub fn export_obs_snapshot(dir: &std::path::Path, seconds: Option<u64>) -> String {
    let now = qpc_us();
    let cutoff = seconds.map(|s| now.saturating_sub(s as i64 * 1_000_000));
    let mut entries: Vec<(i64, crate::obs::Record)> = Vec::new();

    for (t, tid, line) in crate::obs::recent_traces(cutoff, 3_000) {
        entries.push((t, crate::obs::Record::Trace { t, tid, line }));
    }

    if let Ok(mut agg) = store().agg.lock() {
        drain_into(&mut agg);
        for rec in &agg.ring {
            if cutoff.is_some_and(|c| rec.start_qpc_us < c) {
                continue;
            }
            entries.push((
                rec.start_qpc_us,
                crate::obs::Record::Span {
                    t: rec.start_qpc_us,
                    dur: rec.dur_us,
                    name: rec.kind.name(),
                    cat: rec.kind.category(),
                    tid: rec.tid,
                    arg: rec.arg,
                    frame: 0,
                },
            ));
        }
        for m in &agg.markers {
            if cutoff.is_some_and(|c| m.qpc_us < c) {
                continue;
            }
            entries.push((
                m.qpc_us,
                crate::obs::Record::Mark {
                    t: m.qpc_us,
                    name: m.name,
                    cat: m.cat,
                    tid: m.tid,
                    detail: m.detail.clone(),
                },
            ));
        }
        for c in &agg.counters {
            if cutoff.is_some_and(|cut| c.qpc_us < cut) {
                continue;
            }
            if let Ok(sample) = serde_json::to_value(c) {
                entries.push((
                    c.qpc_us,
                    crate::obs::Record::Counters {
                        t: c.qpc_us,
                        sample,
                    },
                ));
            }
        }
    }

    entries.sort_by_key(|(t, _)| *t);
    let mut out = String::with_capacity(entries.len() * 96 + 256);
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let start_t = entries.first().map(|(t, _)| *t).unwrap_or(now);
    let header = serde_json::json!({
        "k": "obs.start",
        "t": start_t,
        "qpc_frequency": qpc_frequency(),
        "pid": current_pid(),
        "exe": exe,
        "dir": dir,
        "snapshot": true,
    });
    out.push_str(&header.to_string());
    out.push('\n');
    let mut written = 0u64;
    for (_, rec) in &entries {
        if let Ok(line) = serde_json::to_string(rec) {
            out.push_str(&line);
            out.push('\n');
            written += 1;
        }
    }
    let footer = serde_json::json!({
        "k": "obs.end",
        "t": now,
        "emitted": written,
        "written": written,
        "dropped": 0,
        "writer_busy_us": 0,
        "frames": 0,
    });
    out.push_str(&footer.to_string());
    out.push('\n');
    out
}

/// Compute a `PerfReport` (span percentiles, slowest spans, OS/GPU counters, budgets) directly
/// from an `obs.jsonl` file written by `planor obs start` or a diagnostic bundle.
pub fn report_from_obs(path: &std::path::Path) -> std::io::Result<PerfReport> {
    let raw = std::fs::read_to_string(path)?;
    let mut qpc_freq = qpc_frequency();
    let mut pid = 0u32;
    let mut first_t: Option<i64> = None;
    let mut last_t: i64 = 0;
    let mut stalls = 0u64;
    let mut first_place_ms: Option<f64> = None;
    let mut buckets: [Vec<u64>; 26] = std::array::from_fn(|_| Vec::new());
    let mut all_spans: Vec<SpanRecord> = Vec::new();
    let mut counters: Vec<CounterSample> = Vec::new();

    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let Some(k) = v["k"].as_str() else {
            continue;
        };
        if let Some(t) = v["t"].as_i64() {
            first_t = Some(first_t.map_or(t, |f| f.min(t)));
            last_t = last_t.max(t);
        }
        match k {
            "obs.start" => {
                if let Some(f) = v["qpc_frequency"].as_i64()
                    && f > 0
                {
                    qpc_freq = f;
                }
                if let Some(p) = v["pid"].as_u64() {
                    pid = p as u32;
                }
            }
            "span" => {
                let Some(name) = v["name"].as_str() else {
                    continue;
                };
                let Some(kind) = SpanKind::from_name(name) else {
                    continue;
                };
                let t = v["t"].as_i64().unwrap_or(0);
                let dur = v["dur"].as_u64().unwrap_or(0);
                let tid = v["tid"].as_u64().unwrap_or(0) as u32;
                let arg = v["arg"].as_u64().unwrap_or(0);
                if kind == SpanKind::StartupFirstPlace && first_place_ms.is_none() {
                    first_place_ms = Some(dur as f64 / 1000.0);
                }
                buckets[kind as usize].push(dur);
                all_spans.push(SpanRecord {
                    kind,
                    start_qpc_us: t,
                    dur_us: dur,
                    tid,
                    arg,
                });
            }
            "mark" => {
                if v["name"].as_str() == Some("STALL") {
                    stalls += 1;
                }
            }
            "counters" => {
                if let Ok(c) = serde_json::from_value::<CounterSample>(v["sample"].clone()) {
                    counters.push(c);
                }
            }
            _ => {}
        }
    }

    let mut spans = Vec::new();
    for kind in SpanKind::ALL {
        let vals = &buckets[kind as usize];
        if vals.is_empty() {
            continue;
        }
        let mut sorted = vals.clone();
        sorted.sort_unstable();
        let total_us: u64 = sorted.iter().sum();
        let min_us = sorted[0];
        let max_us = sorted[sorted.len() - 1];
        let avg_us = total_us / sorted.len() as u64;
        let p50_us = percentile(&sorted, 50, 100);
        let p95_us = percentile(&sorted, 95, 100);
        let p99_us = percentile(&sorted, 99, 100);
        let thr = kind.slow_threshold_us();
        let slow_count = sorted.iter().filter(|&&v| v >= thr).count();
        let mut histogram = [0u64; 6];
        for &v in &sorted {
            let b = if v < 1_000 {
                0
            } else if v < 4_000 {
                1
            } else if v < 16_000 {
                2
            } else if v < 50_000 {
                3
            } else if v < 100_000 {
                4
            } else {
                5
            };
            histogram[b] += 1;
        }
        spans.push(SpanStats {
            name: kind.name(),
            category: kind.category(),
            count: sorted.len(),
            total_us,
            min_us,
            avg_us,
            p50_us,
            p95_us,
            p99_us,
            max_us,
            slow_count,
            threshold_us: thr,
            histogram,
        });
    }

    let mut slowest_spans: Vec<SlowestSpan> = all_spans
        .iter()
        .map(|r| SlowestSpan {
            name: r.kind.name(),
            category: r.kind.category(),
            qpc_us: r.start_qpc_us,
            dur_us: r.dur_us,
            tid: r.tid,
            arg: r.arg,
        })
        .collect();
    slowest_spans.sort_by_key(|s| std::cmp::Reverse(s.dur_us));
    slowest_spans.truncate(20);

    let warm_scene_samples: Vec<u64> = all_spans
        .iter()
        .filter(|r| r.kind == SpanKind::RenderScene && r.arg > 1)
        .map(|r| r.dur_us)
        .collect();
    let render_scene_warm_p99_ms = if !warm_scene_samples.is_empty() {
        let mut s = warm_scene_samples;
        s.sort_unstable();
        Some(percentile(&s, 99, 100) as f64 / 1000.0)
    } else {
        spans
            .iter()
            .find(|s| s.name == "render.scene")
            .map(|s| s.p99_us as f64 / 1000.0)
    };
    let gesture_to_place_p99_ms = spans
        .iter()
        .find(|s| s.name == "gesture.to_place")
        .map(|s| s.p99_us as f64 / 1000.0);
    let hook_callbacks_max_ms = spans
        .iter()
        .filter(|s| s.name == "hook.mouse" || s.name == "hook.keyboard")
        .map(|s| s.max_us as f64 / 1000.0)
        .reduce(f64::max);

    let obs_refresh_us = counters
        .last()
        .and_then(|c| c.gpu.dwm_refresh_hz)
        .and_then(planor::pacing::clamp_hz)
        .map(planor::pacing::period_us);
    let eff_refresh = planor::pacing::effective_refresh_us(obs_refresh_us, None);
    let frame_budget = planor::pacing::frame_budget_120_ms(eff_refresh);
    let span_p99 = |name: &str| {
        spans
            .iter()
            .find(|s| s.name == name)
            .map(|s| s.p99_us as f64 / 1000.0)
    };
    let draw_p99_ms = span_p99("render.draw");
    let tick_p99_ms = span_p99("daemon.tick");

    let startup_ok = first_place_ms.is_none_or(|v| v < 600.0);
    let render_scene_ok = render_scene_warm_p99_ms.is_none_or(|v| v < frame_budget);
    let gesture_budget = (planor::pacing::frame_budget_ms(eff_refresh) * 2.0).max(frame_budget);
    let gesture_ok = gesture_to_place_p99_ms.is_none_or(|v| v < gesture_budget);
    let hook_ok = hook_callbacks_max_ms.is_none_or(|v| v < 5.0);
    let draw_ok = draw_p99_ms.is_none_or(|v| v < frame_budget);
    let tick_ok = tick_p99_ms.is_none_or(|v| v < frame_budget);

    let last_c = counters.last();
    let peak_ws = counters
        .iter()
        .map(|c| c.working_set_mb)
        .fold(0.0_f64, f64::max);
    let cpu_avg = if !counters.is_empty() {
        counters.iter().map(|c| c.cpu_pct).sum::<f64>() / counters.len() as f64
    } else {
        0.0
    };
    let uptime_ms = last_c
        .map(|c| c.uptime_ms)
        .unwrap_or_else(|| first_t.map_or(0, |f| ((last_t - f).max(0) / 1000) as u64));

    Ok(PerfReport {
        schema_version: 1,
        enabled: true,
        qpc_frequency: qpc_freq,
        qpc_now_us: last_t,
        uptime_ms,
        first_place_ms,
        stalls,
        process: ProcessProfile {
            pid,
            cpu_user_ms: 0.0,
            cpu_kernel_ms: 0.0,
            cpu_avg_pct: cpu_avg,
            working_set_mb: last_c.map_or(0.0, |c| c.working_set_mb),
            peak_working_set_mb: peak_ws,
            private_mb: last_c.map_or(0.0, |c| c.private_mb),
            gdi_objects: last_c.map_or(0, |c| c.gdi_objects),
            user_objects: last_c.map_or(0, |c| c.user_objects),
            os_handles: last_c.map_or(0, |c| c.os_handles),
            gpu: last_c.map(|c| c.gpu),
        },
        threads: Vec::new(),
        spans,
        slowest_spans,
        frame_telemetry: None,
        counters,
        budgets: PerfBudgets {
            startup_first_place_ms: first_place_ms,
            startup_budget_ms: 600.0,
            startup_ok,
            render_scene_warm_p99_ms,
            render_scene_budget_ms: frame_budget,
            render_scene_ok,
            gesture_to_place_p99_ms,
            gesture_budget_ms: gesture_budget,
            gesture_ok,
            draw_p99_ms,
            draw_budget_ms: frame_budget,
            draw_ok,
            tick_p99_ms,
            tick_budget_ms: frame_budget,
            tick_ok,
            hook_callbacks_max_ms,
            hook_budget_ms: 5.0,
            hook_ok,
            all_pass: startup_ok && render_scene_ok && gesture_ok && draw_ok && tick_ok && hook_ok,
        },
        animation: Vec::new(),
    })
}

/// Export Perfetto / Chrome Trace JSON directly from an `obs.jsonl` file.
pub fn chrome_trace_from_obs(
    path: &std::path::Path,
    seconds: Option<u64>,
) -> std::io::Result<serde_json::Value> {
    let raw = std::fs::read_to_string(path)?;
    let mut qpc_freq = qpc_frequency();
    let mut pid = 0u32;
    let mut last_t = 0i64;
    let mut parsed: Vec<serde_json::Value> = Vec::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if let Some(t) = v["t"].as_i64() {
            last_t = last_t.max(t);
        }
        if v["k"].as_str() == Some("obs.start") {
            if let Some(f) = v["qpc_frequency"].as_i64()
                && f > 0
            {
                qpc_freq = f;
            }
            if let Some(p) = v["pid"].as_u64() {
                pid = p as u32;
            }
        }
        parsed.push(v);
    }
    let cutoff = seconds.map(|s| last_t.saturating_sub(s as i64 * 1_000_000));
    let mut events = Vec::<serde_json::Value>::new();
    events.push(serde_json::json!({
        "ph": "M",
        "pid": pid,
        "tid": 0,
        "name": "process_name",
        "args": { "name": "planor" }
    }));
    for v in &parsed {
        let Some(k) = v["k"].as_str() else {
            continue;
        };
        let t = v["t"].as_i64().unwrap_or(0);
        if cutoff.is_some_and(|c| t < c) {
            continue;
        }
        match k {
            "span" => {
                events.push(serde_json::json!({
                    "ph": "X",
                    "pid": pid,
                    "tid": v["tid"].as_u64().unwrap_or(0),
                    "cat": v["cat"].as_str().unwrap_or("planor"),
                    "name": v["name"].as_str().unwrap_or("span"),
                    "ts": t,
                    "dur": v["dur"].as_u64().unwrap_or(0),
                    "args": {
                        "qpc_us": t,
                        "arg": v["arg"].as_u64().unwrap_or(0),
                        "frame": v["frame"].as_u64().unwrap_or(0),
                    }
                }));
            }
            "mark" => {
                events.push(serde_json::json!({
                    "ph": "i",
                    "pid": pid,
                    "tid": v["tid"].as_u64().unwrap_or(0),
                    "cat": v["cat"].as_str().unwrap_or("mark"),
                    "name": v["name"].as_str().unwrap_or("mark"),
                    "s": "p",
                    "ts": t,
                    "args": { "detail": v["detail"].as_str().unwrap_or("") }
                }));
            }
            "counters" => {
                let s = &v["sample"];
                events.push(serde_json::json!({
                    "ph": "C",
                    "pid": pid,
                    "name": "planor.resources",
                    "ts": t,
                    "args": {
                        "cpu_pct": s["cpu_pct"],
                        "working_set_mb": s["working_set_mb"],
                        "private_mb": s["private_mb"],
                        "gdi_objects": s["gdi_objects"],
                        "user_objects": s["user_objects"],
                        "os_handles": s["os_handles"],
                        "gpu_engine_pct": s["gpu"]["engine_pct"],
                        "gpu_local_mb": s["gpu"]["local_mb"],
                        "dwm_compose_fps": s["gpu"]["dwm_compose_fps"],
                    }
                }));
            }
            _ => {}
        }
    }
    Ok(serde_json::json!({
        "schema_version": 1,
        "clock": "qpc_us",
        "qpc_frequency": qpc_freq,
        "qpc_now_us": last_t,
        "displayTimeUnit": "ms",
        "traceEvents": events,
    }))
}

#[cfg(test)]
mod obs_perf_tests {
    use super::*;

    #[test]
    fn obs_snapshot_roundtrips_into_report_and_chrome_trace() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        init(false);
        reset();
        crate::obs::trace("PLACE id=1");
        record_span(SpanKind::RenderScene, qpc_us(), 2_500, 2);
        record_instant("STALL", "watchdog", "thread=daemon ms=350");
        sample_counters();

        let dir = std::env::temp_dir().join(format!("planor-obs-perf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let obs_path = dir.join("obs.jsonl");
        std::fs::write(&obs_path, export_obs_snapshot(&dir, Some(60))).unwrap();

        let report = report_from_obs(&obs_path).unwrap();
        assert_eq!(report.stalls, 1);
        assert!(report.spans.iter().any(|s| s.name == "render.scene"));
        assert!(!report.counters.is_empty());
        assert!(report.budgets.render_scene_ok);

        let chrome = chrome_trace_from_obs(&obs_path, Some(60)).unwrap();
        assert_eq!(chrome["clock"], "qpc_us");
        let events = chrome["traceEvents"].as_array().unwrap();
        assert!(events.iter().any(|e| e["name"] == "render.scene"));
        assert!(events.iter().any(|e| e["name"] == "STALL"));
        let _ = std::fs::remove_dir_all(&dir);
        reset();
    }
}
