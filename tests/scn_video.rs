#![allow(dead_code, unused_imports)]
include!("common/helpers.rs");

// #106: Live real-window tests for scrolling D3D11 flip-model video windows (normal and
// borderless fullscreen) and Picture-in-Picture (WS_EX_TOPMOST | WS_EX_TOOLWINDOW) windows.
//
// Flake note: these tests read the primary output through DXGI desktop duplication and judge exact pixel colours
// (FOCUS_RGB, PIP_RGB, the video's two clear colours). Any other window, toast or cursor over the sampled rects
// breaks them, so they run serial (not in verify.ps1's parallel allowlist) and only under the desktop lock.
// Duplication delivers no frame while nothing changes, so every check repaints/presents and counts frames before
// it judges. The one recorded FAIL (verify 20261126-215337) was the intended negative control (PiP class not
// named in PLANOR_HOLES), not a flake.

use std::{
    os::windows::io::{FromRawHandle, OwnedHandle},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use windows::Win32::{
    Foundation as WF,
    Graphics::{
        Direct3D::D3D_DRIVER_TYPE_HARDWARE,
        Direct3D11::{
            D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
            ID3D11DeviceContext, ID3D11RenderTargetView, ID3D11Texture2D,
        },
        Dxgi::{
            Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
            DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
            DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice,
            IDXGIFactory2, IDXGISwapChain1,
        },
    },
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};

struct VideoStats {
    wm_sizes: Mutex<Vec<(u32, u32)>>,
    resize_buffers: AtomicUsize,
    presents: AtomicUsize,
    present_errors: AtomicUsize,
}

static VIDEO_REGISTRY: OnceLock<Mutex<std::collections::HashMap<isize, Arc<VideoStats>>>> =
    OnceLock::new();

fn video_registry() -> &'static Mutex<std::collections::HashMap<isize, Arc<VideoStats>>> {
    VIDEO_REGISTRY.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// The video window's own class. It must not be the sentinel class: `RegisterClassW` keeps whichever
/// registration came first, so sharing it made the wndproc (and the sentinels' painting) depend on
/// creation order. The `PlanorSentinel` prefix keeps the user's real daemon off it
/// (`never_tiled_class`); the isolated test daemon tiles it through `tile_video_class`.
fn video_class() -> String {
    format!("PlanorSentinelVideo_p{}", std::process::id())
}

/// Add a tile rule for `video_class()` to the isolated daemon's config (before its catch-all ignore
/// rule). Call before `Daemon::start`.
fn tile_video_class(d: &Daemon) {
    let path = d.dir.join("planor/planor.toml");
    let cfg = fs::read_to_string(&path).unwrap();
    let catch_all = "[[rules]]\nclass=\"*\"\naction=\"ignore\"\n";
    assert!(
        cfg.contains(catch_all),
        "test config has no catch-all ignore rule"
    );
    let rule = format!("[[rules]]\nclass={:?}\naction=\"tile\"\n", video_class());
    fs::write(&path, cfg.replacen(catch_all, &(rule + catch_all), 1)).unwrap();
}

/// Set an environment variable for the rest of the scope, removed again on drop (also when the test
/// panics), so a failing test cannot leak it into the next one in the same process.
struct EnvGuard(&'static str);
impl EnvGuard {
    fn set(key: &'static str, value: &str) -> Self {
        // SAFETY: live tests run with --test-threads=1; nothing else reads the environment concurrently.
        unsafe { std::env::set_var(key, value) };
        Self(key)
    }
}
impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: as in `set`.
        unsafe { std::env::remove_var(self.0) };
    }
}

/// Join a test window's thread and re-raise a panic from it (a failed `CreateWindowExW`, D3D11 device or
/// swapchain), unless the test is already unwinding.
fn join_window_thread(join: Option<thread::JoinHandle<()>>) {
    if let Some(j) = join
        && let Err(payload) = j.join()
        && !thread::panicking()
    {
        std::panic::resume_unwind(payload);
    }
}

unsafe extern "system" fn video_wndproc(h: HWND, m: u32, w: usize, l: isize) -> isize {
    if m == WM_SIZE {
        let cw = (l & 0xFFFF) as u32;
        let ch = ((l >> 16) & 0xFFFF) as u32;
        if let Some(stats) = video_registry().lock().unwrap().get(&(h as isize)).cloned() {
            stats.wm_sizes.lock().unwrap().push((cw, ch));
        }
    } else if m == WM_CLOSE {
        // The render thread owns teardown: the swapchain must be released before its window is
        // destroyed, so a close never runs DefWindowProc's DestroyWindow here.
        return 0;
    } else if m == WM_DESTROY {
        video_registry().lock().unwrap().remove(&(h as isize));
        unsafe { PostQuitMessage(0) };
        return 0;
    }
    unsafe { DefWindowProcW(h, m, w, l) }
}

/// Real Win32 window owning a D3D11 flip-model swapchain presenting a changing frame every 16 ms.
struct VideoWindow {
    hwnd: isize,
    stats: Arc<VideoStats>,
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl VideoWindow {
    fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        let stats = Arc::new(VideoStats {
            wm_sizes: Mutex::new(Vec::new()),
            resize_buffers: AtomicUsize::new(0),
            presents: AtomicUsize::new(0),
            present_errors: AtomicUsize::new(0),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        let stats_t = stats.clone();
        let stop_t = stop.clone();

        let join = thread::spawn(move || unsafe {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let class_name = wide(&video_class());
            let inst = GetModuleHandleW(null());
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(video_wndproc),
                hInstance: inst,
                lpszClassName: class_name.as_ptr(),
                ..Default::default()
            });
            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                wide("PlanorVideoTest").as_ptr(),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                x,
                y,
                w,
                h,
                null_mut(),
                null_mut(),
                inst,
                null(),
            );
            assert!(!hwnd.is_null(), "CreateWindowExW failed for VideoWindow");
            video_registry()
                .lock()
                .unwrap()
                .insert(hwnd as isize, stats_t.clone());
            UpdateWindow(hwnd);

            // Create real D3D11 device + DXGI flip-model swapchain bound to `hwnd`.
            let mut device: Option<ID3D11Device> = None;
            let mut ctx: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                WF::HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            )
            .expect("D3D11CreateDevice");
            let device = device.unwrap();
            let ctx = ctx.unwrap();
            let dxgi_dev: IDXGIDevice = device.cast().expect("cast IDXGIDevice");
            let adapter = dxgi_dev.GetAdapter().expect("GetAdapter");
            let factory: IDXGIFactory2 = adapter.GetParent().expect("GetParent IDXGIFactory2");

            let mut client = RECT::default();
            GetClientRect(hwnd, &mut client);
            let mut sc_w = (client.right - client.left).max(1) as u32;
            let mut sc_h = (client.bottom - client.top).max(1) as u32;

            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: sc_w,
                Height: sc_h,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                ..Default::default()
            };
            let swapchain: IDXGISwapChain1 = factory
                .CreateSwapChainForHwnd(&device, WF::HWND(hwnd as _), &desc, None, None)
                .expect("CreateSwapChainForHwnd");

            let make_rtv = |sc: &IDXGISwapChain1| -> ID3D11RenderTargetView {
                let back: ID3D11Texture2D = sc.GetBuffer(0).expect("GetBuffer(0)");
                let mut rtv = None;
                device
                    .CreateRenderTargetView(&back, None, Some(&mut rtv))
                    .expect("CreateRenderTargetView");
                rtv.unwrap()
            };
            let mut rtv = Some(make_rtv(&swapchain));

            tx.send(hwnd as isize).unwrap();

            let mut frame_idx: u32 = 0;
            let mut msg = MSG::default();
            while !stop_t.load(Ordering::Acquire) {
                while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    if msg.message == WM_QUIT {
                        stop_t.store(true, Ordering::Release);
                        break;
                    }
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                if stop_t.load(Ordering::Acquire) {
                    break;
                }
                // Like Chrome, Edge, Firefox and every video player: a window whose rectangle touches no monitor
                // is occluded and stops painting. A parked window must therefore stay on a monitor.
                let mut wr = RECT::default();
                GetWindowRect(hwnd, &mut wr);
                if windows_sys::Win32::Graphics::Gdi::MonitorFromRect(
                    &wr,
                    windows_sys::Win32::Graphics::Gdi::MONITOR_DEFAULTTONULL,
                )
                .is_null()
                {
                    thread::sleep(Duration::from_millis(16));
                    continue;
                }
                // Check if client size changed; resize swapchain buffers just like a real video player.
                let mut cur = RECT::default();
                GetClientRect(hwnd, &mut cur);
                let cw = (cur.right - cur.left).max(1) as u32;
                let ch = (cur.bottom - cur.top).max(1) as u32;
                if cw != sc_w || ch != sc_h {
                    rtv = None;
                    if swapchain
                        .ResizeBuffers(0, cw, ch, DXGI_FORMAT_B8G8R8A8_UNORM, Default::default())
                        .is_ok()
                    {
                        sc_w = cw;
                        sc_h = ch;
                        stats_t.resize_buffers.fetch_add(1, Ordering::AcqRel);
                        rtv = Some(make_rtv(&swapchain));
                    }
                }
                if let Some(ref view) = rtv {
                    // A steady red, so the window does not strobe on screen. Its red channel drifts 205..225
                    // and back over about 0.6 s, a change too small to see. That keeps every present changing
                    // the pixels (desktop duplication delivers no frame for an unchanged screen), and the test
                    // still finds the video's pixels with `is_video_px`: RGB (205..=225, 64, 89).
                    let t = frame_idx % 40;
                    let red = 205 + if t < 20 { t } else { 40 - t };
                    let color = [red as f32 / 255.0, 64.0 / 255.0, 89.0 / 255.0, 1.0];
                    ctx.ClearRenderTargetView(view, &color);
                    let hr = swapchain.Present(0, DXGI_PRESENT(0));
                    if hr.is_ok() {
                        stats_t.presents.fetch_add(1, Ordering::AcqRel);
                    } else {
                        stats_t.present_errors.fetch_add(1, Ordering::AcqRel);
                    }
                    frame_idx = frame_idx.wrapping_add(1);
                }
                thread::sleep(Duration::from_millis(16));
            }
            // Teardown in dependency order: unbind and flush the device context, release the render
            // target and swapchain, then destroy the window they were bound to, then its class.
            ctx.ClearState();
            ctx.Flush();
            drop(rtv);
            drop(swapchain);
            drop(ctx);
            drop(device);
            let _ = DestroyWindow(hwnd);
            UnregisterClassW(class_name.as_ptr(), inst);
        });

        let Ok(hwnd) = rx.recv() else {
            // The thread died before sending its window: surface its panic, not a RecvError.
            join_window_thread(Some(join));
            unreachable!("VideoWindow thread exited without a window or a panic");
        };
        Self {
            hwnd,
            stats,
            stop,
            join: Some(join),
        }
    }

    fn rect(&self) -> RECT {
        let mut r = RECT::default();
        unsafe { GetWindowRect(self.hwnd as _, &mut r) };
        r
    }

    fn make_borderless_fullscreen(&self, mon: RECT) {
        unsafe {
            SetWindowLongW(self.hwnd as _, GWL_STYLE, (WS_POPUP | WS_VISIBLE) as i32);
            SetWindowPos(
                self.hwnd as _,
                null_mut(),
                mon.left,
                mon.top,
                mon.right - mon.left,
                mon.bottom - mon.top,
                SWP_FRAMECHANGED | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    fn wm_size_count(&self) -> usize {
        self.stats.wm_sizes.lock().unwrap().len()
    }

    fn resize_buffers_count(&self) -> usize {
        self.stats.resize_buffers.load(Ordering::Acquire)
    }

    fn presents(&self) -> usize {
        self.stats.presents.load(Ordering::Acquire)
    }

    fn present_errors(&self) -> usize {
        self.stats.present_errors.load(Ordering::Acquire)
    }
}

impl Drop for VideoWindow {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Wake the render loop; it releases the swapchain and destroys the window itself.
        unsafe { PostMessageW(self.hwnd as _, WM_NULL, 0, 0) };
        join_window_thread(self.join.take());
    }
}
// ---- Pixel checks -------------------------------------------------------------------------------------------

/// Planor focus border colour (planor.example.toml [borders].focused_color = #3B82F6), as 0x00RRGGBB.
const FOCUS_RGB: u32 = 0x003b82f6;
/// The PiP window's colour on screen (0x00RRGGBB); its brush is the COLORREF 0x0034AB12.
const PIP_RGB: u32 = 0x0012ab34;

/// The video window clears to a steady RGB (205..=225, 64, 89) (see `VideoWindow`); the range below also takes
/// small colour-conversion error.
fn is_video_px(px: u32) -> bool {
    let (r, g, b) = ((px >> 16) & 0xff, (px >> 8) & 0xff, px & 0xff);
    (54..=74).contains(&g) && r.max(b) >= 200 && (70..=110).contains(&r.min(b))
}

/// One desktop-duplication frame of the primary output: (pixels inside `r` matching `want`, pixels of `r` on the
/// output). None when no new frame arrived within 100 ms (duplication delivers nothing while nothing changes).
fn count_in(cap: &Capture, r: RECT, want: impl Fn(u32) -> bool) -> Option<(usize, usize)> {
    unsafe {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut res = None;
        if cap.dupl.AcquireNextFrame(100, &mut info, &mut res).is_err() {
            return None;
        }
        let result = (|| -> windows::core::Result<(usize, usize)> {
            let tex: ID3D11Texture2D = res.unwrap().cast()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            desc.Usage = D3D11_USAGE_STAGING;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as _;
            desc.BindFlags = 0;
            desc.MiscFlags = 0;
            let mut copy = None;
            cap.dev.CreateTexture2D(&desc, None, Some(&mut copy))?;
            let copy = copy.unwrap();
            cap.ctx.CopyResource(&copy, &tex);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            cap.ctx
                .Map(&copy, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let (x0, y0) = (
                (r.left - cap.origin.0).max(0),
                (r.top - cap.origin.1).max(0),
            );
            let x1 = (r.right - cap.origin.0).min(desc.Width as i32).max(x0);
            let y1 = (r.bottom - cap.origin.1).min(desc.Height as i32).max(y0);
            let (mut hit, mut total) = (0usize, 0usize);
            for y in y0..y1 {
                let row = std::slice::from_raw_parts(
                    (mapped.pData as *const u8)
                        .add(y as usize * mapped.RowPitch as usize)
                        .cast::<u32>(),
                    desc.Width as usize,
                );
                for px in &row[x0 as usize..x1 as usize] {
                    total += 1;
                    hit += usize::from(want(px & 0xffffff));
                }
            }
            cap.ctx.Unmap(&copy, 0);
            Ok((hit, total))
        })();
        let _ = cap.dupl.ReleaseFrame();
        result.ok()
    }
}

fn shrink(r: RECT, by_w: i32, by_h: i32) -> RECT {
    RECT {
        left: r.left + by_w,
        top: r.top + by_h,
        right: r.right - by_w,
        bottom: r.bottom - by_h,
    }
}

fn client_screen_rect(hwnd: isize) -> RECT {
    let mut c = RECT::default();
    let mut p = POINT { x: 0, y: 0 };
    unsafe {
        GetClientRect(hwnd as _, &mut c);
        ClientToScreen(hwnd as _, &mut p);
    }
    RECT {
        left: p.x,
        top: p.y,
        right: p.x + c.right,
        bottom: p.y + c.bottom,
    }
}

/// Whether a frame showed at least `frac` of `r` in the video colours within 3 s (the video presents
/// continuously, so frames keep arriving), and the best fraction seen.
fn video_visible_in(cap: &Capture, r: RECT, frac: f64) -> (bool, f64) {
    let until = Instant::now() + Duration::from_secs(3);
    let mut best = 0.0f64;
    while Instant::now() < until {
        if let Some((hit, total)) = count_in(cap, r, is_video_px) {
            let f = hit as f64 / total.max(1) as f64;
            best = best.max(f);
            if f >= frac {
                return (true, f);
            }
        }
    }
    (false, best)
}

// ---- Real Picture-in-Picture window -------------------------------------------------------------------------

/// Real Picture-in-Picture style floating window: small, unowned, WS_EX_TOPMOST | WS_EX_TOOLWINDOW, solid PIP_RGB,
/// shown without activation. Its class must not start with "Planor" (Planor's own windows never punch holes).
struct PipWindow {
    hwnd: isize,
    join: Option<thread::JoinHandle<()>>,
}

fn pip_class() -> String {
    format!("VideoPiPTest_p{}", std::process::id())
}

unsafe extern "system" fn pip_wndproc(h: HWND, m: u32, w: usize, l: isize) -> isize {
    if m == WM_DESTROY {
        unsafe { PostQuitMessage(0) };
        return 0;
    }
    unsafe { DefWindowProcW(h, m, w, l) }
}

impl PipWindow {
    fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        let join = thread::spawn(move || unsafe {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let class_name = wide(&pip_class());
            let inst = GetModuleHandleW(null());
            let brush = CreateSolidBrush(0x0034AB12); // COLORREF 0x00BBGGRR -> RGB 0x12AB34
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(pip_wndproc),
                hInstance: inst,
                hbrBackground: brush,
                lpszClassName: class_name.as_ptr(),
                ..Default::default()
            });
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                class_name.as_ptr(),
                wide("Picture in picture").as_ptr(),
                WS_POPUP,
                x,
                y,
                w,
                h,
                null_mut(),
                null_mut(),
                inst,
                null(),
            );
            assert!(!hwnd.is_null(), "CreateWindowExW failed for PipWindow");
            // Like a browser PiP: shown without taking the focus from the page.
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            UpdateWindow(hwnd);
            tx.send(hwnd as isize).unwrap();
            let mut m = MSG::default();
            while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
                TranslateMessage(&m);
                DispatchMessageW(&m);
            }
            UnregisterClassW(class_name.as_ptr(), inst);
            DeleteObject(brush as _);
        });
        let Ok(hwnd) = rx.recv() else {
            join_window_thread(Some(join));
            unreachable!("PipWindow thread exited without a window or a panic");
        };
        Self {
            hwnd,
            join: Some(join),
        }
    }

    fn rect(&self) -> RECT {
        let mut r = RECT::default();
        unsafe { GetWindowRect(self.hwnd as _, &mut r) };
        r
    }

    fn is_topmost(&self) -> bool {
        unsafe { (GetWindowLongW(self.hwnd as _, GWL_EXSTYLE) as u32) & WS_EX_TOPMOST != 0 }
    }

    fn repaint(&self) {
        unsafe {
            RedrawWindow(
                self.hwnd as _,
                null(),
                null_mut(),
                RDW_INVALIDATE | RDW_ERASE | RDW_UPDATENOW,
            )
        };
    }
}

impl Drop for PipWindow {
    fn drop(&mut self) {
        unsafe { PostMessageW(self.hwnd as _, WM_CLOSE, 0, 0) };
        join_window_thread(self.join.take());
    }
}

/// The test daemon's own overlay host windows (class "Planor.Composition", owned by process `pid`).
fn overlay_hosts(pid: u32) -> Vec<isize> {
    unsafe extern "system" fn cb(h: HWND, l: isize) -> i32 {
        let (pid, out) = unsafe { &mut *(l as *mut (u32, Vec<isize>)) };
        let mut owner = 0u32;
        unsafe { GetWindowThreadProcessId(h, &mut owner) };
        let mut buf = [0u16; 64];
        let n = unsafe { GetClassNameW(h, buf.as_mut_ptr(), 64) }.max(0) as usize;
        if owner == *pid && String::from_utf16_lossy(&buf[..n]) == "Planor.Composition" {
            out.push(h as isize);
        }
        1
    }
    let mut acc: (u32, Vec<isize>) = (pid, vec![]);
    unsafe { EnumWindows(Some(cb), &mut acc as *mut _ as isize) };
    acc.1
}

/// True if `below` comes after `above` in the top-to-bottom z-order.
fn z_below(below: isize, above: isize) -> bool {
    let mut h = unsafe { GetWindow(above as _, GW_HWNDNEXT) };
    while !h.is_null() {
        if h as isize == below {
            return true;
        }
        h = unsafe { GetWindow(h, GW_HWNDNEXT) };
    }
    false
}

// ---- Daemon helpers -----------------------------------------------------------------------------------------

fn daemon_state(d: &Daemon) -> serde_json::Value {
    let out = d.call_output(&["state", "--json"]);
    assert!(out.status.success(), "planor state --json failed");
    serde_json::from_slice(&out.stdout).expect("parse state --json")
}

fn tile_of(st: &serde_json::Value, id: isize) -> Option<&serde_json::Value> {
    st["tiles"]
        .as_array()?
        .iter()
        .find(|t| t["id"].as_i64() == Some(id as i64))
}

/// Offset of the strip holding `id`.
fn strip_offset(st: &serde_json::Value, id: isize) -> Option<i64> {
    st["strips"].as_array()?.iter().find_map(|s| {
        let holds = s["columns"].as_array()?.iter().any(|c| {
            c["members"]
                .as_array()
                .is_some_and(|m| m.iter().any(|v| v.as_i64() == Some(id as i64)))
        });
        if holds { s["offset"].as_i64() } else { None }
    })
}

fn primary_monitor_bounds() -> RECT {
    mons()[0].0
}

fn claim_fg(hwnd: isize) {
    for _ in 0..4 {
        if take_foreground(hwnd) && fg() == hwnd {
            return;
        }
        thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(fg(), hwnd, "failed to claim the foreground for 0x{hwnd:x}");
}

/// Write a touchpad recording of two three-finger swipes along the strip (`dx` finger units, then back) and play
/// it into the daemon through the same event bus as the real touchpad (`planor gestures replay`). Each swipe ends
/// with the fingers held still for 120 ms, so no momentum is left. Returns how long the replay takes.
fn replay_scroll(d: &Daemon, dx: f64) -> Duration {
    let path = d.dir.join("scroll.jsonl");
    let mut lines = vec![
        r#"{"kind":"meta","schema":1,"name":"scn_video-scroll","synthetic":true}"#.to_string(),
    ];
    let mut t: i64 = 0;
    let (steps, hold) = (45, 15);
    for (from, to) in [(600.0, 600.0 + dx), (600.0 + dx, 600.0)] {
        for i in 0..=steps + hold {
            let x: f64 = from + (to - from) * (i.min(steps) as f64 / steps as f64);
            lines.push(format!(
                r#"{{"t":{t},"kind":"contacts","pts":[[{:.1},300],[{:.1},312],[{:.1},300]]}}"#,
                x,
                x + 40.,
                x + 80.
            ));
            t += 8000;
        }
        lines.push(format!(r#"{{"t":{t},"kind":"contacts","pts":[]}}"#));
        t += 8000;
    }
    fs::write(&path, lines.join("\n") + "\n").unwrap();
    let out = d.call_output(&[
        "gestures",
        "replay",
        path.to_str().unwrap(),
        "--gap-ms",
        "500",
    ]);
    let said = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        out.status.success() && said.contains("replaying 2 gestures"),
        "gesture replay refused: {said:?}"
    );
    Duration::from_micros(t as u64) + Duration::from_millis(2 * 500)
}

/// Replay one three-finger swipe of `dx` that then rests (fingers down, not moving) for `rest_ms` before
/// lifting. Returns when the rest starts (from now) and the total length.
fn replay_scroll_and_rest(d: &Daemon, dx: f64, rest_ms: i64) -> (Duration, Duration) {
    let path = d.dir.join("scroll-rest.jsonl");
    let mut lines = vec![
        r#"{"kind":"meta","schema":1,"name":"scn_video-scroll-rest","synthetic":true}"#.to_string(),
    ];
    let (steps, mut t) = (45, 0i64);
    let pts = |x: f64| format!("[[{:.1},300],[{:.1},312],[{:.1},300]]", x, x + 40., x + 80.);
    for i in 0..=steps {
        let x = 600.0 + dx * (i as f64 / steps as f64);
        lines.push(format!(r#"{{"t":{t},"kind":"contacts","pts":{}}}"#, pts(x)));
        t += 8000;
    }
    let rest_at = t;
    while t < rest_at + rest_ms * 1000 {
        lines.push(format!(
            r#"{{"t":{t},"kind":"contacts","pts":{}}}"#,
            pts(600.0 + dx)
        ));
        t += 8000;
    }
    lines.push(format!(r#"{{"t":{t},"kind":"contacts","pts":[]}}"#));
    fs::write(&path, lines.join("\n") + "\n").unwrap();
    let out = d.call_output(&[
        "gestures",
        "replay",
        path.to_str().unwrap(),
        "--gap-ms",
        "0",
    ]);
    let said = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        out.status.success() && said.contains("replaying 1 gesture"),
        "gesture replay refused: {said:?}"
    );
    (
        Duration::from_micros(rest_at as u64),
        Duration::from_micros(t as u64),
    )
}

/// Distinct red levels (the video's drifting red channel) seen inside `r` over `window`; a frozen picture
/// shows one level, a live one walks through many.
fn video_reds_over(cap: &Capture, r: RECT, window: Duration) -> std::collections::BTreeSet<u32> {
    let mut reds = std::collections::BTreeSet::new();
    let until = Instant::now() + window;
    while Instant::now() < until {
        let level = std::cell::Cell::new(None);
        let _ = count_in(cap, r, |px| {
            if is_video_px(px) && level.get().is_none() {
                level.set(Some((px >> 16) & 0xff));
            }
            false
        });
        if let Some(l) = level.get() {
            reds.insert(l);
        }
    }
    reds
}

// ---- Tests --------------------------------------------------------------------------------------------------

#[test]
#[ignore]
fn d3d11_flip_video_window_scroll_no_resize_or_cover() {
    // (#106a) A tiled window owning a D3D11 flip-model swapchain presenting every 16 ms. The strip scrolls it off
    // the screen and back, by focus walk and by a live three-finger scroll: its client (so its swapchain) never
    // changes size, it keeps presenting, and whenever it is focused and settled it is on screen, not under a
    // placeholder card or anything else of Planor's.
    aware();
    let s0 = Sentinel::at(0, 0, 40, 40);
    let video = VideoWindow::new(120, 80, 640, 480);
    let s2 = Sentinel::at(2, 0, 200, 120);
    let s3 = Sentinel::at(3, 0, 280, 120);
    let s4 = Sentinel::at(4, 0, 360, 120);

    let mut d = Daemon::new_animated("video-scroll");
    tile_video_class(&d);
    d.start();
    assert!(
        wait_settled(&d, 5, Duration::from_secs(6)),
        "the five windows did not settle"
    );
    let st = daemon_state(&d);
    let cols: Vec<i64> = st["strips"][0]["columns"]
        .as_array()
        .map(|c| c.iter().filter_map(|c| c["active_id"].as_i64()).collect())
        .unwrap_or_default();
    let want: Vec<i64> = [s0.hwnd, video.hwnd, s2.hwnd, s3.hwnd, s4.hwnd]
        .iter()
        .map(|&h| h as i64)
        .collect();
    assert_eq!(
        cols, want,
        "setup: the strip holds the five windows left to right in creation order"
    );
    claim_fg(s0.hwnd);
    assert!(
        wait_settled(&d, 5, Duration::from_secs(4)),
        "layout did not settle after focusing the first window"
    );
    thread::sleep(Duration::from_millis(400));
    let mon = primary_monitor_bounds();
    let cap = Capture::open(0).expect("DXGI primary output duplication");
    assert_eq!(
        cap.origin,
        (mon.left, mon.top),
        "DXGI output 0 is not the primary monitor"
    );

    let base_sizes = video.wm_size_count();
    let base_client = client_screen_rect(video.hwnd);
    let base_size = (
        (base_client.right - base_client.left) as u32,
        (base_client.bottom - base_client.top) as u32,
    );
    let base_rb = video.resize_buffers_count();
    let mut presents = video.presents();

    // Focus walk s0 -> s4 and back. The video is the second column, so it is parked while s3/s4 are focused.
    let mut parked_seen = false;
    let mut visible_checks = 0;
    for (i, &step) in [RIGHT, RIGHT, RIGHT, RIGHT, LEFT, LEFT, LEFT, LEFT]
        .iter()
        .enumerate()
    {
        press(&[ALT], step);
        assert!(
            wait_settled(&d, 5, Duration::from_secs(4)),
            "step {i}: layout did not settle"
        );
        let st = daemon_state(&d);
        let tile = tile_of(&st, video.hwnd).expect("video tile in state");
        parked_seen |= tile["parked"].as_bool() == Some(true);
        if fg() == video.hwnd {
            let r = shrink(client_screen_rect(video.hwnd), 40, 40);
            let (ok, got) = video_visible_in(&cap, r, 0.9);
            assert!(
                ok,
                "step {i}: the focused, settled video must be on screen; at best {:.0}% of its client showed video pixels",
                got * 100.
            );
            visible_checks += 1;
        }
    }
    assert_eq!(
        fg(),
        s0.hwnd,
        "the focus walk must end back on the first window"
    );
    assert!(
        parked_seen,
        "the focus walk never parked the video window: the test did not scroll it off screen"
    );
    assert_eq!(
        visible_checks, 2,
        "the video window must have been focused twice during the walk"
    );
    let walk_presents = video.presents() - presents;
    assert!(
        walk_presents >= 60,
        "the video must keep presenting during the walk (presents={walk_presents})"
    );

    // Live three-finger scroll one way and back (whichever way the strip can go from the first column).
    presents = video.presents();
    let off0 = strip_offset(&daemon_state(&d), video.hwnd).unwrap();
    let play = replay_scroll(&d, 400.0);
    let until = Instant::now() + play + Duration::from_millis(300);
    let mut moved = 0i64;
    while Instant::now() < until {
        if let Some(o) = strip_offset(&daemon_state(&d), video.hwnd) {
            moved = moved.max((o - off0).abs());
        }
        thread::sleep(Duration::from_millis(30));
    }
    assert!(
        wait_settled(&d, 5, Duration::from_secs(4)),
        "layout did not settle after the live scroll"
    );
    assert!(
        moved >= 300,
        "the replayed three-finger swipe must scroll the strip (max offset change {moved} px)"
    );
    let scroll_presents = video.presents() - presents;
    assert!(
        scroll_presents >= 30,
        "the video must keep presenting during the live scroll (presents={scroll_presents})"
    );

    let sizes: Vec<(u32, u32)> = video.stats.wm_sizes.lock().unwrap()[base_sizes..].to_vec();
    assert!(
        sizes.iter().all(|&s| s == base_size),
        "the video's client size must never change while scrolling: baseline {base_size:?}, WM_SIZE {sizes:?}"
    );
    assert_eq!(
        video.resize_buffers_count(),
        base_rb,
        "scrolling must never make the video resize its swapchain"
    );
    assert_eq!(
        video.present_errors(),
        0,
        "the video must present without errors"
    );
    d.stop();
}

#[test]
#[ignore]
fn video_stand_in_keeps_playing_while_fingers_rest_mid_scroll() {
    // (owner request) While the strip is held mid-scroll (three fingers down, not moving), every window the
    // overlay draws as a stand-in keeps updating: the video's on-screen picture keeps walking through its red
    // levels instead of freezing on the frame captured when the scroll started.
    aware();
    let s0 = Sentinel::at(0, 0, 40, 40);
    let video = VideoWindow::new(120, 80, 640, 480);
    let _s2 = Sentinel::at(2, 0, 200, 120);
    let mut d = Daemon::new_animated("video-rest");
    tile_video_class(&d);
    d.start();
    assert!(
        wait_settled(&d, 3, Duration::from_secs(6)),
        "the three windows did not settle"
    );
    claim_fg(s0.hwnd);
    assert!(
        wait_settled(&d, 3, Duration::from_secs(4)),
        "layout did not settle after focusing the first window"
    );
    thread::sleep(Duration::from_millis(300));
    let mon = primary_monitor_bounds();
    let cap = Capture::open(0).expect("DXGI primary output duplication");
    assert_eq!(
        cap.origin,
        (mon.left, mon.top),
        "DXGI output 0 is not the primary monitor"
    );

    // Swipe left by a third of the monitor and hold. The scroll direction does not matter: the video column
    // moves, so it is drawn as a stand-in while the fingers rest.
    let started = Instant::now();
    let (rest_at, total) = replay_scroll_and_rest(&d, -((mon.right - mon.left) as f64) / 3.0, 2500);
    thread::sleep((rest_at + Duration::from_millis(400)).saturating_sub(started.elapsed()));
    let st = daemon_state(&d);
    let tile = tile_of(&st, video.hwnd).expect("video tile in state");
    let er = &tile["expected_rect"];
    let (x, y, w, h) = (
        er["x"].as_i64().unwrap() as i32,
        er["y"].as_i64().unwrap() as i32,
        er["w"].as_i64().unwrap() as i32,
        er["h"].as_i64().unwrap() as i32,
    );
    let r = shrink(
        RECT {
            left: x.max(mon.left),
            top: y.max(mon.top),
            right: (x + w).min(mon.right),
            bottom: (y + h).min(mon.bottom),
        },
        30,
        60,
    );
    assert!(
        r.right - r.left >= 40 && r.bottom - r.top >= 40,
        "the held scroll left too little of the video on screen: {:?}",
        (x, y, w, h)
    );
    let presents = video.presents();
    let reds = video_reds_over(&cap, r, Duration::from_millis(1200));
    let held = presents_while(&video, presents);
    assert!(
        held >= 30,
        "the video must keep presenting while the fingers rest (presents={held})"
    );
    assert!(
        reds.len() >= 5,
        "the video's stand-in froze while the fingers rested mid-scroll: only red levels {reds:?} showed in {:?} over 1.2 s",
        (r.left, r.top, r.right, r.bottom)
    );
    thread::sleep(total.saturating_sub(started.elapsed()) + Duration::from_millis(300));
    assert!(
        wait_settled(&d, 3, Duration::from_secs(4)),
        "layout did not settle after the held scroll"
    );
    assert_eq!(
        video.present_errors(),
        0,
        "the video must present without errors"
    );
    d.stop();
}

fn presents_while(video: &VideoWindow, since: usize) -> usize {
    video.presents() - since
}

/// Waits until the fullscreen-enter animation is over: the real window covers `mon` exactly and stays so. The
/// animation takes it off the monitor first (its snapshot plays meanwhile) and puts it back at the landing, so once the
/// departure was seen 250 ms of stability proves the landing. With no departure (animations off, reduced motion) the
/// window must hold still for 900 ms, longer than the daemon needs to start the animation.
fn wait_fullscreen_landed(video: &VideoWindow, mon: RECT, timeout: Duration) -> bool {
    let covers =
        |r: RECT| (r.left, r.top, r.right, r.bottom) == (mon.left, mon.top, mon.right, mon.bottom);
    let started = Instant::now();
    let mut departed = false;
    let mut since: Option<Instant> = None;
    while started.elapsed() < timeout {
        if covers(video.rect()) {
            let held = since.get_or_insert_with(Instant::now).elapsed();
            if held >= Duration::from_millis(if departed { 250 } else { 900 }) {
                return true;
            }
        } else {
            departed = true;
            since = None;
        }
        thread::sleep(Duration::from_millis(15));
    }
    false
}

#[test]
#[ignore]
fn fullscreen_borderless_d3d11_video_window_scroll_preserves_frame() {
    // (#106b, #77, #78) A borderless fullscreen D3D11 flip-model video, one pixel short of the monitor height as
    // Chromium leaves it, is scrolled off the screen and back (focus walk and live three-finger scroll). Its frame
    // stays within 2 px of the monitor size at every sample, its client size never changes (no swapchain resize on
    // park/unpark), and it is on screen again once focused.
    use std::cell::Cell;
    aware();
    let mon = primary_monitor_bounds();
    let (mon_w, mon_h) = (mon.right - mon.left, mon.bottom - mon.top);
    let s0 = Sentinel::at(0, 0, 40, 40);
    let video = VideoWindow::new(120, 80, 640, 480);
    let s2 = Sentinel::at(2, 0, 200, 120);

    let mut d = Daemon::new_animated("video-fs");
    tile_video_class(&d);
    d.start();
    assert!(
        wait_settled(&d, 3, Duration::from_secs(6)),
        "the three windows did not settle"
    );
    claim_fg(video.hwnd);
    assert!(
        wait_settled(&d, 3, Duration::from_secs(4)),
        "layout did not settle after focusing the video"
    );

    video.make_borderless_fullscreen(mon);
    let entered = wait_until(Duration::from_secs(6), || {
        tile_of(&daemon_state(&d), video.hwnd)
            .is_some_and(|t| t["fullscreen"].as_bool() == Some(true))
    });
    assert!(
        entered,
        "the daemon did not recognise the monitor-sized borderless video as fullscreen"
    );
    // The enter animation takes the real window off the monitor while its snapshot plays and lands it back at the end
    // (about 0.45 s: up to 250 ms waiting for a source-sized capture, then the slide; longer when the machine lags).
    // The h - 1 below is applied to the landed window, like Chromium does: applying it earlier races the landing,
    // which puts the window back at the monitor height and fails the setup assertion below on a slow frame.
    assert!(
        wait_fullscreen_landed(&video, mon, Duration::from_secs(6)),
        "the fullscreen enter animation did not land the video on the monitor"
    );
    // Chromium's borderless fullscreen often ends up at h - 1; Planor must keep that size, not force h (#77).
    unsafe {
        SetWindowPos(
            video.hwnd as _,
            null_mut(),
            mon.left,
            mon.top,
            mon_w,
            mon_h - 1,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
    thread::sleep(Duration::from_millis(500));
    assert!(
        tile_of(&daemon_state(&d), video.hwnd)
            .is_some_and(|t| t["fullscreen"].as_bool() == Some(true)),
        "an h - 1 frame must keep the video fullscreen"
    );
    let cap = Capture::open(0).expect("DXGI primary output duplication");
    assert_eq!(
        cap.origin,
        (mon.left, mon.top),
        "DXGI output 0 is not the primary monitor"
    );

    let base_sizes = video.wm_size_count();
    let base_rb = video.resize_buffers_count();
    let base_client = client_screen_rect(video.hwnd);
    let base_size = (
        (base_client.right - base_client.left) as u32,
        (base_client.bottom - base_client.top) as u32,
    );
    assert_eq!(
        base_size,
        (mon_w as u32, (mon_h - 1) as u32),
        "setup: the borderless video's client is the h - 1 frame"
    );
    let presents = video.presents();

    let parked_seen = Cell::new(false);
    let samples = Cell::new(0usize);
    let check_frame = |when: &str| {
        let r = video.rect();
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        assert!(
            (w - mon_w).abs() <= 2 && (h - mon_h).abs() <= 2,
            "{when}: the fullscreen video frame {w}x{h} must stay within 2 px of the monitor {mon_w}x{mon_h}"
        );
        // Parked = at most a 2 px sliver of the window is left on this monitor (it stays on a monitor so the app
        // keeps painting, hidden by an empty window region), or none at all.
        let sliver_x = (r.right.min(mon.right) - r.left.max(mon.left)).max(0);
        let sliver_y = (r.bottom.min(mon.bottom) - r.top.max(mon.top)).max(0);
        if sliver_x <= 2 || sliver_y <= 2 {
            parked_seen.set(true);
        }
        samples.set(samples.get() + 1);
    };
    // Entering fullscreen moved the video's column to the end: [s0, s2, video]. Left twice parks it, right twice
    // brings it back.
    for (i, &step) in [LEFT, LEFT, RIGHT, RIGHT].iter().enumerate() {
        send_chord_raw(&[ALT], step);
        let until = Instant::now() + Duration::from_millis(700);
        while Instant::now() < until {
            check_frame(&format!("focus step {i}"));
            thread::sleep(Duration::from_millis(15));
        }
        assert!(
            wait_settled(&d, 3, Duration::from_secs(4)),
            "step {i}: layout did not settle"
        );
        check_frame(&format!("focus step {i}, settled"));
    }
    assert!(
        parked_seen.get(),
        "the focus walk never parked the fullscreen video: it did not scroll off screen"
    );
    assert_eq!(
        fg(),
        video.hwnd,
        "the focus walk must end back on the video"
    );
    let r = video.rect();
    assert!(
        (r.left - mon.left).abs() <= 2 && (r.top - mon.top).abs() <= 2,
        "back in focus, the fullscreen video must cover the monitor again: {:?} vs monitor {:?}",
        (r.left, r.top, r.right, r.bottom),
        (mon.left, mon.top, mon.right, mon.bottom)
    );
    let centre = RECT {
        left: mon.left + mon_w / 4,
        top: mon.top + mon_h / 4,
        right: mon.right - mon_w / 4,
        bottom: mon.bottom - mon_h / 4,
    };
    let (ok, got) = video_visible_in(&cap, centre, 0.95);
    assert!(
        ok,
        "the fullscreen video must be on screen after unparking; at best {:.0}% video pixels",
        got * 100.
    );

    // Live three-finger scroll one way and back (whichever way the strip can go from the last column).
    parked_seen.set(false);
    let play = replay_scroll(&d, -400.0);
    let until = Instant::now() + play + Duration::from_millis(300);
    while Instant::now() < until {
        check_frame("live scroll");
        thread::sleep(Duration::from_millis(15));
    }
    assert!(
        wait_settled(&d, 3, Duration::from_secs(4)),
        "layout did not settle after the live scroll"
    );
    check_frame("after the live scroll");
    assert!(
        parked_seen.get(),
        "the live scroll never moved the fullscreen video off screen"
    );
    assert!(
        samples.get() > 100,
        "too few frame samples ({})",
        samples.get()
    );

    let sizes: Vec<(u32, u32)> = video.stats.wm_sizes.lock().unwrap()[base_sizes..].to_vec();
    assert!(
        sizes.iter().all(|&s| s == base_size),
        "the fullscreen video's client size must never change (#77): baseline {base_size:?}, WM_SIZE {sizes:?}"
    );
    assert_eq!(
        video.resize_buffers_count(),
        base_rb,
        "park/unpark must never make the video resize its swapchain"
    );
    let delta = video.presents() - presents;
    assert!(
        delta >= 60,
        "the fullscreen video must keep presenting (presents={delta})"
    );
    assert_eq!(
        video.present_errors(),
        0,
        "the fullscreen video must present without errors"
    );
    drop(s0);
    drop(s2);
    d.stop();
}

/// A fullscreen stand-in must rise above its real window without rising over an unrelated topmost
/// PiP or taking focus. Force the real window above the overlay while the sprite is active to test
/// the corrective Z-order path, then check fullscreen exit restores the real window's normal state.
#[test]
#[ignore]
fn fullscreen_sprite_preserves_higher_topmost_window_and_focus() {
    aware();
    let ws: Vec<Sentinel> = (0..2).map(|i| Sentinel::new(i, 0)).collect();
    let mut d = Daemon::new_animated("video-fs-pip-order");
    let config_path = d.dir.join("planor/planor.toml");
    let config = fs::read_to_string(&config_path).unwrap();
    let duration = std::env::var("PLANOR_ANIM_MS").unwrap_or_else(|_| "600".into());
    let duration_ms: u64 = duration.parse().expect("PLANOR_ANIM_MS must be an integer");
    fs::write(
        &config_path,
        config
            .replace("duration_ms = 180", &format!("duration_ms = {duration}"))
            .replace(
                "follow_reduced_motion = true",
                "follow_reduced_motion = false",
            )
            .replace(
                "render_frames_enabled = false",
                "render_frames_enabled = true",
            ),
    )
    .unwrap();
    let holes = EnvGuard::set("PLANOR_HOLES", &pip_class());
    d.start();
    drop(holes);
    assert!(wait_settled(&d, 2, Duration::from_secs(6)));
    let target = ws[1].hwnd;
    claim_fg(target);
    let mon = primary_monitor().0;
    let cap = Capture::open_primary_auto().expect("DXGI primary output duplication");
    let pip = PipWindow::new(mon.left + 40, mon.top + 40, 280, 160);
    thread::sleep(Duration::from_millis(300));
    let host = *overlay_hosts(d.last_pid.expect("daemon pid"))
        .iter()
        .find(|&&h| {
            let mut r = RECT::default();
            unsafe { GetWindowRect(h as _, &mut r) };
            r.left == mon.left && r.top == mon.top && r.right == mon.right && r.bottom == mon.bottom
        })
        .expect("no overlay host for the primary monitor");
    assert_eq!(fg(), target, "the PiP window must not take focus");
    unsafe {
        SetWindowLongPtrW(target as _, GWL_STYLE, (WS_POPUP | WS_VISIBLE) as isize);
        assert_ne!(
            SetWindowPos(
                target as _,
                null_mut(),
                mon.left,
                mon.top,
                mon.right - mon.left,
                mon.bottom - mon.top,
                SWP_FRAMECHANGED | SWP_SHOWWINDOW | SWP_NOZORDER,
            ),
            0
        );
        // Target above host, then PiP above target: the renderer must insert the host between them.
        for id in [target, pip.hwnd] {
            assert_ne!(
                SetWindowPos(
                    id as _,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                ),
                0
            );
        }
    }
    assert!(
        wait_until(Duration::from_secs(4), || {
            tile_of(&daemon_state(&d), target)
                .is_some_and(|t| t["fullscreen"].as_bool() == Some(true))
        }),
        "fullscreen sprite did not start"
    );
    if duration_ms >= 200 {
        // A longer run also forces repair after the scene starts. Short runs use the persisted
        // landing records instead of requiring a CPU sample during 20-50 ms of animation.
        unsafe {
            for id in [target, pip.hwnd] {
                assert_ne!(
                    SetWindowPos(
                        id as _,
                        HWND_TOPMOST,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                    ),
                    0
                );
            }
        }
    }
    let mut frequency = 0i64;
    assert_ne!(
        unsafe {
            windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut frequency)
        },
        0
    );
    assert!(frequency > 0);
    let mut order_history = Vec::new();
    let ordered = wait_until(Duration::from_secs(2), || {
        let state = (
            z_below(target, host),
            z_below(host, pip.hwnd),
            z_below(target, pip.hwnd),
            unsafe { IsWindowVisible(host as _) != 0 },
        );
        if order_history
            .last()
            .is_none_or(|&(_, previous)| previous != state)
        {
            let mut ticks = 0i64;
            unsafe { windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut ticks) };
            let qpc_us = (ticks as i128 * 1_000_000 / frequency as i128) as i64;
            order_history.push((qpc_us, state));
        }
        state.0 && state.1
    });
    assert!(
        ordered,
        "fullscreen overlay did not return between PiP and real window: target={target}, host={host}, pip={}, history=(QPC us, target_below_host, host_below_pip, target_below_pip, host_visible) {order_history:?}",
        pip.hwnd
    );
    assert_eq!(fg(), target, "repairing Z-order must not take focus");
    assert!(pip.is_topmost(), "the PiP must stay topmost");
    pip.repaint();
    let visible = wait_until(Duration::from_secs(2), || {
        pip.repaint();
        count_in(&cap, pip.rect(), |px| px == PIP_RGB)
            .is_some_and(|(matching, total)| matching * 100 >= total * 98)
    });
    assert!(
        visible,
        "the PiP pixels were covered during fullscreen handoff"
    );
    let db = rusqlite::Connection::open_with_flags(
        db_path(&d),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let landing_records = || -> (i64, i64) {
        db.query_row(
            "SELECT COUNT(*), COALESCE(SUM(message LIKE '%real_above=true%'), 0) \
             FROM traces WHERE message LIKE 'FULLSCREEN_LAND %'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    };
    let mut entry_stable = None;
    let mut entry_rect = (0, 0, 0, 0);
    let mut entry_landings = 0;
    let entry_landed = wait_until(Duration::from_millis(duration_ms + 5000), || {
        entry_landings = landing_records().0;
        let r = ws[1].visible();
        entry_rect = (r.left, r.top, r.right, r.bottom);
        if entry_landings >= 1 && entry_rect == (mon.left, mon.top, mon.right, mon.bottom) {
            entry_stable.get_or_insert_with(Instant::now).elapsed() >= Duration::from_millis(250)
        } else {
            entry_stable = None;
            false
        }
    });
    assert!(
        entry_landed,
        "fullscreen entry never landed and stayed stable: landings={entry_landings}, rect={entry_rect:?}"
    );

    unsafe {
        SetWindowLongPtrW(
            target as _,
            GWL_STYLE,
            (WS_OVERLAPPEDWINDOW | WS_VISIBLE) as isize,
        );
        assert_ne!(
            SetWindowPos(
                target as _,
                null_mut(),
                mon.left + (mon.right - mon.left) / 2,
                mon.top,
                (mon.right - mon.left) / 2,
                mon.bottom - mon.top,
                SWP_FRAMECHANGED | SWP_SHOWWINDOW | SWP_NOZORDER,
            ),
            0
        );
    }
    assert!(
        wait_until(Duration::from_secs(4), || {
            tile_of(&daemon_state(&d), target)
                .is_some_and(|t| t["fullscreen"].as_bool() == Some(false))
        }),
        "the window did not leave fullscreen"
    );
    let state = daemon_state(&d);
    let expected = &tile_of(&state, target).expect("restored tile")["expected_rect"];
    let x = expected["x"].as_i64().unwrap() as i32;
    let y = expected["y"].as_i64().unwrap() as i32;
    let w = expected["w"].as_i64().unwrap() as i32;
    let h = expected["h"].as_i64().unwrap() as i32;
    let mut exit_stable = None;
    let mut exit_rect = (0, 0, 0, 0);
    let mut exit_landings = 0;
    let exit_landed = wait_until(Duration::from_millis(duration_ms + 5000), || {
        exit_landings = landing_records().0;
        let r = ws[1].visible();
        exit_rect = (r.left, r.top, r.right, r.bottom);
        if exit_landings >= 2
            && (r.left - x).abs() <= 2
            && (r.top - y).abs() <= 2
            && (r.right - r.left - w).abs() <= 2
            && (r.bottom - r.top - h).abs() <= 2
        {
            exit_stable.get_or_insert_with(Instant::now).elapsed() >= Duration::from_millis(250)
        } else {
            exit_stable = None;
            false
        }
    });
    assert!(
        exit_landed,
        "fullscreen exit never landed and stayed stable: landings={exit_landings}, rect={exit_rect:?}, expected=({x},{y},{w},{h})"
    );
    assert_eq!(fg(), target, "leaving fullscreen must preserve focus");
    assert!(pip.is_topmost(), "the PiP must remain topmost after exit");
    assert_eq!(
        unsafe { GetWindowLongPtrW(target as _, GWL_EXSTYLE) as u32 } & WS_EX_TOPMOST,
        0,
        "the real window must not remain topmost after fullscreen exit"
    );
    let (landings, uncovered) = landing_records();
    assert!(
        landings >= 2,
        "expected enter and exit landing records, got {landings}"
    );
    assert_eq!(
        uncovered, 0,
        "a real window covered the fullscreen stand-in"
    );
    drop(db);
    d.stop();
}

#[test]
#[ignore]
fn pip_topmost_toolwindow_stays_untiled_unparked_and_topmost_during_scroll() {
    // (#106c) A Picture-in-Picture window (small, unowned, WS_EX_TOPMOST | WS_EX_TOOLWINDOW) over the focused
    // tile's border and below Planor's own topmost overlay in the z-order (as after the overlay is shown again):
    // the overlay never paints over it, neither the border nor the moving pictures of a scroll; it stays topmost
    // with its rect, is never tiled or parked, and the strip still scrolls under it.
    use std::cell::Cell;
    aware();
    let ws: Vec<Sentinel> = (0..3)
        .map(|i| Sentinel::at(i, 0, 40 + 80 * i as i32, 60))
        .collect();
    let mut d = Daemon::new_animated("video-pip");
    // Isolated daemons carve overlay holes only for the class a test names (they share the desktop with the
    // developer's own windows); the real daemon carves them for every occluder. The daemon child inherits the
    // variable at spawn; the guard removes it from this process again even if the test panics.
    let holes = EnvGuard::set("PLANOR_HOLES", &pip_class());
    d.start();
    drop(holes);
    assert!(
        wait_settled(&d, 3, Duration::from_secs(6)),
        "the three windows did not settle"
    );
    claim_fg(ws[0].hwnd);
    assert!(
        wait_settled(&d, 3, Duration::from_secs(4)),
        "layout did not settle after focusing the first window"
    );
    thread::sleep(Duration::from_millis(300));
    let mon = primary_monitor_bounds();
    let cap = Capture::open(0).expect("DXGI primary output duplication");
    assert_eq!(
        cap.origin,
        (mon.left, mon.top),
        "DXGI output 0 is not the primary monitor"
    );

    // The PiP straddles the focused window's right edge, where its focus border runs.
    let v = ws[0].visible();
    let (pw, ph) = (320, 180);
    let cy = (v.top + v.bottom) / 2;
    let at = RECT {
        left: v.right - pw / 2,
        top: cy - ph / 2,
        right: v.right + pw / 2,
        bottom: cy + ph / 2,
    };
    // Control: with nothing there, the focus border shows in that rectangle, so a zero later means something.
    let control = eventually(4, || {
        unsafe {
            RedrawWindow(
                ws[1].hwnd as _,
                null(),
                null_mut(),
                RDW_INVALIDATE | RDW_ERASE | RDW_UPDATENOW,
            )
        };
        count_in(&cap, at, |px| px == FOCUS_RGB).is_some_and(|c| c.0 > 0)
    });
    assert!(
        control,
        "control: expected the focus border #3B82F6 inside {:?} before the PiP window exists",
        (at.left, at.top, at.right, at.bottom)
    );

    let pip = PipWindow::new(at.left, at.top, pw, ph);
    let pip_rect0 = pip.rect();
    assert_eq!(
        (pip_rect0.left, pip_rect0.top),
        (at.left, at.top),
        "setup: the PiP window opened where asked"
    );
    assert_eq!(
        fg(),
        ws[0].hwnd,
        "opening the PiP window must not take the focus"
    );
    let pid = d.last_pid.expect("daemon pid");
    let hosts = overlay_hosts(pid);
    let host = *hosts
        .iter()
        .find(|&&h| {
            let mut r = RECT::default();
            unsafe { GetWindowRect(h as _, &mut r) };
            r.left <= at.left && r.top <= at.top && r.right >= at.right && r.bottom >= at.bottom
        })
        .unwrap_or_else(|| {
            panic!(
                "no overlay host of the test daemon covers {:?} (hosts {hosts:?})",
                (at.left, at.top, at.right, at.bottom)
            )
        });
    unsafe {
        SetWindowPos(
            pip.hwnd as _,
            host as _,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        )
    };
    assert!(
        z_below(pip.hwnd, host),
        "setup: the PiP window must sit below the overlay host in the z-order"
    );
    assert!(pip.is_topmost(), "setup: the PiP window is still topmost");
    // Holes are rebuilt on the daemon tick (200 ms).
    thread::sleep(Duration::from_millis(600));

    let pip_area = (pw * ph) as f64;
    let frames = Cell::new(0usize);
    let worst_border = Cell::new(0usize);
    let worst_cover = Cell::new(1.0f64);
    let sample = || {
        let r = pip.rect();
        if let Some((pip_px, _)) = count_in(&cap, r, |px| px == PIP_RGB) {
            frames.set(frames.get() + 1);
            worst_cover.set(worst_cover.get().min(pip_px as f64 / pip_area));
        }
        if let Some((border, _)) = count_in(&cap, r, |px| px == FOCUS_RGB) {
            frames.set(frames.get() + 1);
            worst_border.set(worst_border.get().max(border));
        }
    };
    // Settled, with the border running under the PiP window. Repaint so frames keep arriving.
    for _ in 0..8 {
        pip.repaint();
        sample();
        thread::sleep(Duration::from_millis(40));
    }
    assert!(
        frames.get() >= 4,
        "no captured frame while settled ({}); cannot judge the PiP window",
        frames.get()
    );
    assert_eq!(
        worst_border.get(),
        0,
        "settled: the focus border painted over the PiP window ({} px)",
        worst_border.get()
    );

    let check_untouched = |when: &str| {
        let st = daemon_state(&d);
        assert!(
            tile_of(&st, pip.hwnd).is_none(),
            "{when}: the PiP window must never be tiled"
        );
        assert!(
            !st["parked"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["id"].as_i64() == Some(pip.hwnd as i64)),
            "{when}: the PiP window must never be parked"
        );
        assert!(pip.is_topmost(), "{when}: the PiP window must stay topmost");
        let r = pip.rect();
        assert_eq!(
            (r.left, r.top, r.right, r.bottom),
            (
                pip_rect0.left,
                pip_rect0.top,
                pip_rect0.right,
                pip_rect0.bottom
            ),
            "{when}: the PiP window must keep its rect"
        );
    };

    // Focus walk 0 -> 2 -> 0, sampling every frame of every animation.
    let mut visited = vec![fg()];
    for (i, &step) in [RIGHT, RIGHT, LEFT, LEFT].iter().enumerate() {
        send_chord_raw(&[ALT], step);
        let until = Instant::now() + Duration::from_millis(700);
        while Instant::now() < until {
            sample();
        }
        assert!(
            wait_settled(&d, 3, Duration::from_secs(4)),
            "step {i}: layout did not settle"
        );
        visited.push(fg());
        check_untouched(&format!("focus step {i}"));
    }
    let expect: Vec<isize> = [0, 1, 2, 1, 0].iter().map(|&i| ws[i].hwnd).collect();
    assert_eq!(
        visited, expect,
        "the focus walk must work with the PiP window on top"
    );

    // Live three-finger scroll under the PiP window (the overlay draws the moving windows' pictures).
    let off0 = strip_offset(&daemon_state(&d), ws[0].hwnd).unwrap();
    let play = replay_scroll(&d, 400.0);
    let until = Instant::now() + play + Duration::from_millis(300);
    let mut moved = 0i64;
    let mut polled = Instant::now();
    while Instant::now() < until {
        sample();
        if polled.elapsed() > Duration::from_millis(60) {
            polled = Instant::now();
            if let Some(o) = strip_offset(&daemon_state(&d), ws[0].hwnd) {
                moved = moved.max((o - off0).abs());
            }
        }
    }
    assert!(
        wait_settled(&d, 3, Duration::from_secs(4)),
        "layout did not settle after the live scroll"
    );
    assert!(
        moved >= 300,
        "the replayed three-finger swipe must scroll the strip under the PiP window (max offset change {moved} px)"
    );
    check_untouched("after the live scroll");

    assert!(
        frames.get() >= 20,
        "too few captured frames during the scrolls ({})",
        frames.get()
    );
    assert_eq!(
        worst_border.get(),
        0,
        "the focus border painted over the PiP window while scrolling ({} px)",
        worst_border.get()
    );
    assert!(
        worst_cover.get() >= 0.98,
        "something painted over the PiP window while scrolling: as little as {:.1}% of it showed its colour",
        worst_cover.get() * 100.
    );
    d.stop();
}

/// Owner request, visual: a window scrolled out of view keeps painting (apps stop painting a window whose rectangle
/// touches no monitor, so a parked video froze and went black). The video here is occlusion-aware like Chrome, Edge,
/// Firefox and every player: it only presents while its rectangle touches a monitor. While the focus walk keeps it
/// parked it must keep presenting, and the moment it scrolls back into view its picture is there at once.
#[test]
#[ignore]
fn a_video_scrolled_out_of_view_keeps_playing_and_is_there_when_it_returns() {
    aware();
    let mon = primary_monitor_bounds();
    let s0 = Sentinel::at(0, 0, 40, 40);
    let video = VideoWindow::new(120, 80, 640, 480);
    let s2 = Sentinel::at(2, 0, 200, 120);
    let mut d = Daemon::new_animated("video-parked-plays");
    tile_video_class(&d);
    d.start();
    assert!(
        wait_settled(&d, 3, Duration::from_secs(6)),
        "the three windows did not settle"
    );
    claim_fg(s0.hwnd);
    assert!(
        wait_settled(&d, 3, Duration::from_secs(4)),
        "layout did not settle after focusing the first window"
    );
    // Borderless fullscreen moves the video's column to the end of the strip: [s0, s2, video]. Focusing left twice
    // scrolls it out of view (parked).
    claim_fg(video.hwnd);
    assert!(
        wait_settled(&d, 3, Duration::from_secs(4)),
        "layout did not settle after focusing the video"
    );
    video.make_borderless_fullscreen(mon);
    let entered = wait_until(Duration::from_secs(6), || {
        tile_of(&daemon_state(&d), video.hwnd)
            .is_some_and(|t| t["fullscreen"].as_bool() == Some(true))
    });
    assert!(entered, "the daemon did not recognise the fullscreen video");
    for _ in 0..2 {
        send_chord_raw(&[ALT], LEFT);
        thread::sleep(Duration::from_millis(700));
        let _ = wait_settled(&d, 3, Duration::from_secs(4));
    }
    let parked =
        tile_of(&daemon_state(&d), video.hwnd).is_some_and(|t| t["parked"].as_bool() == Some(true));
    assert!(parked, "setup: the video never got parked");
    let r = video.rect();
    let on_a_monitor =
        r.right > mon.left && r.left < mon.right && r.bottom > mon.top && r.top < mon.bottom;
    let before = video.presents();
    thread::sleep(Duration::from_millis(1500));
    let during = video.presents() - before;
    assert!(
        during >= 40,
        "a parked video must keep presenting (presents={during}); its real rectangle {:?} touches the primary monitor: {on_a_monitor}",
        (r.left, r.top, r.right, r.bottom)
    );
    assert_eq!(video.present_errors(), 0, "no present errors while parked");
    // Bring it back: its picture must be on screen right away, not black or frozen.
    let cap = Capture::open(0).expect("DXGI primary output duplication");
    claim_fg(video.hwnd);
    assert!(
        wait_settled(&d, 3, Duration::from_secs(4)),
        "layout did not settle after focusing the video"
    );
    let er = tile_of(&daemon_state(&d), video.hwnd).expect("video tile")["expected_rect"].clone();
    let rr = shrink(
        RECT {
            left: (er["x"].as_i64().unwrap() as i32).max(mon.left),
            top: (er["y"].as_i64().unwrap() as i32).max(mon.top),
            right: ((er["x"].as_i64().unwrap() + er["w"].as_i64().unwrap()) as i32).min(mon.right),
            bottom: ((er["y"].as_i64().unwrap() + er["h"].as_i64().unwrap()) as i32)
                .min(mon.bottom),
        },
        30,
        60,
    );
    let (ok, got) = video_visible_in(&cap, rr, 0.95);
    assert!(
        ok,
        "the video must show its full picture right after it returns; at best {:.0}% video pixels",
        got * 100.
    );
    drop(s0);
    drop(s2);
    d.stop();
}

/// Window region kind of `hwnd`: 0 (ERROR) when the window has no region, NULL/SIMPLE/COMPLEX region otherwise.
fn window_region_kind(hwnd: isize) -> i32 {
    unsafe {
        let rgn = windows_sys::Win32::Graphics::Gdi::CreateRectRgn(0, 0, 1, 1);
        let kind = windows_sys::Win32::Graphics::Gdi::GetWindowRgn(hwnd as _, rgn);
        windows_sys::Win32::Graphics::Gdi::DeleteObject(rgn as _);
        kind
    }
}

fn has_park_marker(hwnd: isize) -> bool {
    let prop: Vec<u16> = "Planor.Parked.HidingRegion\0".encode_utf16().collect();
    unsafe {
        !windows_sys::Win32::UI::WindowsAndMessaging::GetPropW(hwnd as _, prop.as_ptr()).is_null()
    }
}

fn has_park_hash(hwnd: isize) -> bool {
    let prop: Vec<u16> = "Planor.Parked.RegionHash\0".encode_utf16().collect();
    unsafe {
        !windows_sys::Win32::UI::WindowsAndMessaging::GetPropW(hwnd as _, prop.as_ptr()).is_null()
    }
}

/// Plant on `hwnd` the legacy hiding region marker a dead Planor process leaves behind when it is
/// killed while parked (window region plus the marker property Planor sets with it, without the
/// newer region hash property).
fn plant_stale_park_region(hwnd: isize) {
    unsafe {
        let rgn = windows_sys::Win32::Graphics::Gdi::CreateRectRgn(0, 0, 8, 8);
        windows_sys::Win32::Graphics::Gdi::SetWindowRgn(hwnd as _, rgn, 0);
        let prop: Vec<u16> = "Planor.Parked.HidingRegion\0".encode_utf16().collect();
        windows_sys::Win32::UI::WindowsAndMessaging::SetPropW(hwnd as _, prop.as_ptr(), 1 as _);
    }
}

/// #177, hardened policy: a browser-class window parked behind Planor's hardened hiding region
/// (marker + region hash + region) must come back visible after clean stop and after restart
/// adoption. A legacy marker without an in-process token/hash is NEVER cleared automatically:
/// the restarted daemon preserves it, reports it in `exceptions` (startup sweep), and only the
/// user-confirmed `planor repair-regions --confirm` command clears it.
#[test]
#[ignore]
fn parked_video_restores_visible_after_clean_stop_and_restart_adoption() {
    aware();
    let mon = primary_monitor_bounds();
    let (ml, mt, mr, mb) = (mon.left, mon.top, mon.right, mon.bottom);
    let s0 = Sentinel::at(0, 0, 40, 40);
    let s1 = Sentinel::at(1, 0, 120, 160);
    let video = VideoWindow::new(320, 80, 640, 480);
    let s2 = Sentinel::at(2, 0, 200, 120);
    let mut d = Daemon::new_animated("video-park-restart");
    tile_video_class(&d);
    d.start();
    assert!(
        wait_settled(&d, 4, Duration::from_secs(6)),
        "the three windows did not settle"
    );
    // The video is the last column, so focusing the first window parks it behind its hiding region.
    claim_fg(s0.hwnd);
    assert!(
        wait_settled(&d, 4, Duration::from_secs(4)),
        "layout did not settle after focusing the first window"
    );
    assert!(
        tile_of(&daemon_state(&d), video.hwnd).is_some_and(|t| t["parked"].as_bool() == Some(true)),
        "setup: the video never got parked"
    );
    // Default parking keeps the browser-class video on its monitor's 1 px strip behind the
    // hardened hiding region (marker + region hash + region), so it keeps painting.
    assert!(
        wait_until(Duration::from_secs(2), || {
            window_region_kind(video.hwnd) != 0
                && has_park_marker(video.hwnd)
                && has_park_hash(video.hwnd)
        }),
        "parked video must have a Planor marker, region hash and hiding region"
    );
    // Clean stop restores the parked window to its original visible place without a hiding region.
    d.stop();
    let r = video.rect();
    assert!(
        r.left >= ml && r.right <= mr && r.top >= mt && r.bottom <= mb,
        "clean stop must restore the parked video inside the monitor: {:?} vs {:?}",
        (r.left, r.top, r.right, r.bottom),
        (ml, mt, mr, mb)
    );
    assert_eq!(
        window_region_kind(video.hwnd),
        0,
        "clean stop must clear the parked window's hiding region"
    );
    assert!(
        !has_park_marker(video.hwnd) && !has_park_hash(video.hwnd),
        "clean stop must remove the marker and region hash"
    );
    // Restart adoption tiles the restored window again and leaves no hidden region.
    d.start();
    assert!(
        wait_settled(&d, 4, Duration::from_secs(6)),
        "the three windows did not settle after the restart"
    );
    claim_fg(video.hwnd);
    assert!(
        wait_settled(&d, 4, Duration::from_secs(4)),
        "layout did not settle after focusing the video"
    );
    assert_eq!(
        window_region_kind(video.hwnd),
        0,
        "restart adoption must leave no hiding region on the video"
    );
    // Force-kill with a legacy hiding-region marker a dead Planor process leaves behind. Drop the
    // extra sentinels first so the video is a visible tile after the restart (no new daemon park
    // hides the stale region).
    drop(s1);
    drop(s2);
    claim_fg(video.hwnd);
    assert!(
        wait_settled(&d, 2, Duration::from_secs(4)),
        "the two remaining windows did not settle"
    );
    plant_stale_park_region(video.hwnd);
    assert_ne!(
        window_region_kind(video.hwnd),
        0,
        "precondition: the stale hiding region is set on the video"
    );
    assert!(has_park_marker(video.hwnd) && !has_park_hash(video.hwnd));
    d.kill();
    assert_ne!(
        window_region_kind(video.hwnd),
        0,
        "precondition: a forced kill leaves the parked window's hiding region set"
    );
    d.start();
    assert!(
        wait_settled(&d, 2, Duration::from_secs(6)),
        "the two windows did not settle after the forced-kill restart"
    );
    claim_fg(video.hwnd);
    assert!(
        wait_settled(&d, 2, Duration::from_secs(4)),
        "layout did not settle after focusing the video post-restart"
    );
    // New policy: a legacy marker without a hash/token is preserved by automatic paths, never
    // cleared automatically.
    assert_ne!(
        window_region_kind(video.hwnd),
        0,
        "restart after a forced kill must preserve the legacy marked region"
    );
    assert!(
        has_park_marker(video.hwnd),
        "restart after a forced kill must preserve the legacy marker"
    );
    assert!(
        !has_park_hash(video.hwnd),
        "a legacy marker has no region hash and is never auto-cleared"
    );
    // The startup sweep must report the preserved marked HWND in the daemon's exceptions table.
    let reported = wait_until(Duration::from_secs(8), || {
        let Ok(c) = rusqlite::Connection::open_with_flags(
            db_path(&d),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        ) else {
            return false;
        };
        c.query_row(
            "SELECT COUNT(*) FROM exceptions WHERE hwnd = ?1 AND location = 'win32::region::legacy_marker'",
            [video.hwnd as i64],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
            > 0
    });
    assert!(
        reported,
        "restart sweep must report the preserved legacy marker once in exceptions"
    );
    let r = video.rect();
    assert!(
        r.left >= ml && r.right <= mr && r.top >= mt && r.bottom <= mb,
        "the adopted video must be back on the monitor: {:?} vs {:?}",
        (r.left, r.top, r.right, r.bottom),
        (ml, mt, mr, mb)
    );
    drop(s0);
    d.kill();
}

/// The owner decision for PR #181: parked video keeps painting in the default region-park mode.
#[test]
#[ignore]
fn parked_video_keeps_painting_with_default_region_park() {
    aware();
    let mon = primary_monitor_bounds();
    let s0 = Sentinel::at(0, 0, 40, 40);
    let s1 = Sentinel::at(1, 0, 120, 160);
    let video = VideoWindow::new(320, 80, 640, 480);
    let s2 = Sentinel::at(2, 0, 200, 120);
    let mut d = Daemon::new_animated("video-parked-paint-default");
    tile_video_class(&d);
    d.start();
    assert!(
        wait_settled(&d, 4, Duration::from_secs(6)),
        "the four windows did not settle"
    );
    // The video is the last column, so focusing the first window parks it behind its hiding region.
    claim_fg(s0.hwnd);
    assert!(
        wait_settled(&d, 4, Duration::from_secs(4)),
        "layout did not settle after focusing the first window"
    );
    assert!(
        tile_of(&daemon_state(&d), video.hwnd).is_some_and(|t| t["parked"].as_bool() == Some(true)),
        "setup: the video never got parked"
    );
    assert!(
        wait_until(Duration::from_secs(2), || {
            window_region_kind(video.hwnd) != 0
                && has_park_marker(video.hwnd)
                && has_park_hash(video.hwnd)
        }),
        "parked video must have a Planor marker, region hash and hiding region"
    );
    let r = video.rect();
    let strip_w = (r.right.min(mon.right) - r.left.max(mon.left)).max(0);
    let strip_h = (r.bottom.min(mon.bottom) - r.top.max(mon.top)).max(0);
    assert!(
        (strip_w <= 2 || strip_h <= 2) && strip_w > 0 && strip_h > 0,
        "default region parking keeps only a 1 px strip on its monitor: {:?} vs {:?}",
        (r.left, r.top, r.right, r.bottom),
        (mon.left, mon.top, mon.right, mon.bottom)
    );
    let before = video.presents();
    thread::sleep(Duration::from_millis(1500));
    let during = video.presents() - before;
    assert!(
        during >= 40,
        "a parked video must keep painting in default region-park mode (presents={during})"
    );
    assert_eq!(video.present_errors(), 0, "no present errors while parked");
    claim_fg(video.hwnd);
    assert!(
        wait_settled(&d, 4, Duration::from_secs(4)),
        "layout did not settle after focusing the video"
    );
    assert_eq!(
        window_region_kind(video.hwnd),
        0,
        "focusing the video clears its owned hiding region"
    );
    assert!(!has_park_marker(video.hwnd) && !has_park_hash(video.hwnd));
    drop(s0);
    drop(s1);
    drop(s2);
    d.stop();
}

/// Unique browser-class test window class (`Chrome_WidgetWin` prefix).
fn browser_class() -> String {
    format!("Chrome_WidgetWin_PlanorTest_p{}", std::process::id())
}

/// Add a tile rule for the browser-class test window to the isolated test daemon.
fn tile_browser_class(d: &Daemon) {
    let path = d.dir.join("planor/planor.toml");
    let cfg = fs::read_to_string(&path).unwrap();
    let catch_all = "[[rules]]\nclass=\"*\"\naction=\"ignore\"\n";
    assert!(
        cfg.contains(catch_all),
        "test config has no catch-all ignore rule"
    );
    let rule = format!("[[rules]]\nclass={:?}\naction=\"tile\"\n", browser_class());
    fs::write(&path, cfg.replacen(catch_all, &(rule + catch_all), 1)).unwrap();
}

/// A real browser-class top-level window (Chrome_WidgetWin prefix) that does not pump messages for
/// `stall_ms` after showing, then pumps normally. Used for live hung-window placement tests.
struct BrowserClassWindow {
    hwnd: isize,
    thread_id: u32,
    join: Option<thread::JoinHandle<()>>,
}
impl BrowserClassWindow {
    fn spawn(x: i32, y: i32, w: i32, h: i32, stall_ms: u64) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        let join = thread::spawn(move || unsafe {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let name = wide(&browser_class());
            let inst = GetModuleHandleW(null());
            let brush = CreateSolidBrush(0x00ff00);
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(DefWindowProcW),
                hInstance: inst,
                hbrBackground: brush,
                lpszClassName: name.as_ptr(),
                ..Default::default()
            });
            let h = CreateWindowExW(
                0,
                name.as_ptr(),
                wide("planor browser-class hung/window test").as_ptr(),
                WS_OVERLAPPEDWINDOW,
                x,
                y,
                w,
                h,
                null_mut(),
                null_mut(),
                inst,
                null(),
            );
            ShowWindow(h, SW_SHOW);
            UpdateWindow(h);
            let _ = tx.send((
                h as isize,
                windows_sys::Win32::System::Threading::GetCurrentThreadId(),
            ));
            if stall_ms > 0 {
                thread::sleep(Duration::from_millis(stall_ms));
            }
            let mut m = MSG::default();
            while !h.is_null() && GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
                TranslateMessage(&m);
                DispatchMessageW(&m);
            }
            DestroyWindow(h);
            DeleteObject(brush as _);
        });
        let (hwnd, thread_id) = rx.recv().unwrap();
        assert_ne!(hwnd, 0);
        if unsafe { GetForegroundWindow() } as isize != hwnd {
            let _ = take_foreground(hwnd);
        }
        Self {
            hwnd,
            thread_id,
            join: Some(join),
        }
    }
    fn rect(&self) -> RECT {
        let mut r = RECT::default();
        unsafe { GetWindowRect(self.hwnd as _, &mut r) };
        r
    }
}
impl Drop for BrowserClassWindow {
    fn drop(&mut self) {
        unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0) };
        join_window_thread(self.join.take());
    }
}

/// A hung browser-class window must not block the daemon: state answers promptly while it is
/// stalled, and after it recovers it parks behind the hardened region and restores visible on stop.
#[test]
#[ignore]
fn hung_browser_class_window_parks_and_restores_without_blocking_daemon() {
    aware();
    let mon = primary_monitor_bounds();
    let (ml, mt, mr, mb) = (mon.left, mon.top, mon.right, mon.bottom);
    let s0 = Sentinel::at(0, 0, 40, 40);
    let s1 = Sentinel::at(1, 0, 120, 160);
    let browser = BrowserClassWindow::spawn(320, 80, 640, 480, 1500);
    let s2 = Sentinel::at(2, 0, 200, 120);
    let mut d = Daemon::new_animated("hung-browser-park");
    tile_browser_class(&d);
    d.start();
    let started = Instant::now();
    let out = d.call_output(&["state", "--json"]);
    assert!(
        out.status.success(),
        "daemon must answer state while a browser-class window is hung"
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "state must not wait on the hung browser: {:?}",
        started.elapsed()
    );
    assert!(
        wait_settled(&d, 4, Duration::from_secs(10)),
        "four windows must settle once the hung browser pumps again"
    );
    claim_fg(s0.hwnd);
    assert!(
        wait_settled(&d, 4, Duration::from_secs(4)),
        "layout did not settle after focusing the first window"
    );
    assert!(
        tile_of(&daemon_state(&d), browser.hwnd)
            .is_some_and(|t| t["parked"].as_bool() == Some(true)),
        "setup: the browser-class window never got parked"
    );
    assert!(
        wait_until(Duration::from_secs(2), || {
            window_region_kind(browser.hwnd) != 0
                && has_park_marker(browser.hwnd)
                && has_park_hash(browser.hwnd)
        }),
        "parked browser-class window must carry marker, hash and hiding region"
    );
    let started = Instant::now();
    let out = d.call_output(&["state", "--json"]);
    assert!(out.status.success());
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "parking the recovered window must not stall the daemon: {:?}",
        started.elapsed()
    );
    d.stop();
    let r = browser.rect();
    assert!(
        r.left >= ml && r.right <= mr && r.top >= mt && r.bottom <= mb,
        "clean stop must restore the browser-class window inside the monitor: {:?}",
        (r.left, r.top, r.right, r.bottom)
    );
    assert_eq!(window_region_kind(browser.hwnd), 0);
    assert!(!has_park_marker(browser.hwnd));
    assert!(!has_park_hash(browser.hwnd));
    drop(s0);
    drop(s1);
    drop(s2);
}

fn parse_repair_hwnds(text: &str) -> Vec<isize> {
    text.lines()
        .filter(|l| l.starts_with("would clear"))
        .filter_map(|l| {
            let rest = l.split("hwnd=0x").nth(1)?;
            let hex: String = rest.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
            isize::from_str_radix(&hex, 16).ok()
        })
        .collect()
}

/// `repair-regions` acts only on the test's own marked window: it lists it (refusing --confirm if
/// any unrelated marked window exists), clears its legacy marker/region and restores visible size,
/// while an unmarked app-region window keeps its region and geometry.
#[test]
#[ignore]
fn repair_regions_command_acts_only_on_test_marked_windows() {
    aware();
    let dir = std::env::temp_dir().join(format!("planor-repair-cli-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let mon = primary_monitor_bounds();
    let (ml, mt, mr, mb) = (mon.left, mon.top, mon.right, mon.bottom);
    let marked = Sentinel::at(0, 0, 400, 300);
    plant_stale_park_region(marked.hwnd);
    assert_ne!(window_region_kind(marked.hwnd), 0);
    let unmarked = Sentinel::at(1, 0, 500, 300);
    unsafe {
        let app = windows_sys::Win32::Graphics::Gdi::CreateRectRgn(0, 0, 20, 20);
        assert_ne!(
            windows_sys::Win32::Graphics::Gdi::SetWindowRgn(unmarked.hwnd as _, app, 0),
            0,
            "set unmarked app region"
        );
    }
    let unmarked_rect = unmarked.rect();
    let run = |args: &[&str]| {
        Command::new(EXE)
            .args(args)
            .env("APPDATA", &dir)
            .env("LOCALAPPDATA", &dir)
            .output()
            .expect("run planor repair-regions")
    };
    let list = run(&["repair-regions"]);
    let list_text = String::from_utf8_lossy(&list.stdout).to_string();
    assert!(
        list.status.success(),
        "repair-regions list failed: {list_text} {}",
        String::from_utf8_lossy(&list.stderr)
    );
    let listed = parse_repair_hwnds(&list_text);
    assert_eq!(
        listed,
        vec![marked.hwnd],
        "only the test's own marked window may be listed; refusing --confirm otherwise: {list_text}"
    );
    assert_ne!(window_region_kind(marked.hwnd), 0, "list must not clear");
    assert!(has_park_marker(marked.hwnd), "list must keep the marker");
    assert_ne!(
        window_region_kind(unmarked.hwnd),
        0,
        "unmarked app region untouched by list"
    );
    let confirm = run(&["repair-regions", "--confirm"]);
    let confirm_text = String::from_utf8_lossy(&confirm.stdout).to_string();
    assert!(
        confirm.status.success(),
        "repair-regions --confirm failed: {confirm_text} {}",
        String::from_utf8_lossy(&confirm.stderr)
    );
    assert!(
        confirm_text.contains("cleared hiding region + marker"),
        "confirm prints per-window cleared result: {confirm_text}"
    );
    assert_eq!(window_region_kind(marked.hwnd), 0);
    assert!(!has_park_marker(marked.hwnd) && !has_park_hash(marked.hwnd));
    let r = marked.rect();
    assert!(
        r[0] >= ml && r[2] <= mr && r[1] >= mt && r[3] <= mb,
        "repair must restore the marked window to a visible size inside the monitor: {:?}",
        r
    );
    assert_ne!(
        window_region_kind(unmarked.hwnd),
        0,
        "unmarked app region must be kept by repair"
    );
    assert!(!has_park_marker(unmarked.hwnd));
    assert_eq!(
        unmarked.rect(),
        unmarked_rect,
        "unmarked window geometry must not change"
    );
    let _ = fs::remove_dir_all(&dir);
}

// ---- Real browsers ---------------------------------------------------------------------------------------------

/// A current parent map. A failed snapshot must not authorize a window or a cleanup operation.
fn process_parents() -> std::io::Result<std::collections::HashMap<u32, u32>> {
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snapshot, &mut entry) == 0 {
            let err = std::io::Error::last_os_error();
            CloseHandle(snapshot);
            return Err(err);
        }
        let mut parents = std::collections::HashMap::new();
        loop {
            parents.insert(entry.th32ProcessID, entry.th32ParentProcessID);
            if Process32NextW(snapshot, &mut entry) == 0 {
                let err = GetLastError();
                CloseHandle(snapshot);
                if err != ERROR_NO_MORE_FILES {
                    return Err(std::io::Error::from_raw_os_error(err as i32));
                }
                return Ok(parents);
            }
        }
    }
}

fn process_in_tree(pid: u32, root: u32, parents: &std::collections::HashMap<u32, u32>) -> bool {
    if pid == 0 || root == 0 {
        return false;
    }
    let mut current = pid;
    let mut seen = std::collections::HashSet::new();
    loop {
        if current == root {
            return true;
        }
        if current == 0 || !seen.insert(current) {
            return false;
        }
        let Some(&parent) = parents.get(&current) else {
            return false;
        };
        current = parent;
    }
}

/// Top-level live children of `root`: processes whose parent id is `root`. The `Child` handle keeps the root pid
/// from being reused, so such a process is a genuine child of the launched root even after the root exited.
fn tree_children(root: u32) -> Vec<u32> {
    let Ok(parents) = process_parents() else {
        return Vec::new();
    };
    parents
        .iter()
        .filter(|&(&p, &parent)| p != root && parent == root)
        .map(|(&p, _)| p)
        .collect()
}

/// True while any process of the launched browser tree lives: the spawned root itself or a descendant. Firefox
/// relaunches itself on Windows: the spawned root is a short-lived launcher whose child is the real browser.
fn launch_tree_alive(child: &mut Child, root: u32) -> bool {
    if matches!(child.try_wait(), Ok(None)) {
        return true;
    }
    process_parents()
        .is_ok_and(|parents| parents.keys().any(|&p| process_in_tree(p, root, &parents)))
}

fn window_process(hwnd: isize) -> Option<u32> {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(hwnd as _, &mut pid) };
    (pid != 0).then_some(pid)
}

/// A real browser launched with a throwaway profile. Retain the root and verified window-owner
/// process handles so neither PID can be reused while the test selects windows or cleans up.
struct Browser {
    hwnd: isize,
    pid: u32,
    exe_name: String,
    child: Child,
    window_owner: Option<OwnedHandle>,
    profile: PathBuf,
}

const FRAME_HTML: &str = "<!doctype html><title>n0</title><body style='background:#202020'><script>let n=0;function f(){n++;document.title='n'+n;requestAnimationFrame(f)}requestAnimationFrame(f)</script>";

/// Firefox prefs for a throwaway profile: no welcome page, privacy notice, default-browser, session or taskbar-pin
/// prompts. The pin request comes from the in-app messaging (ASRouter) and shows a Windows "pin Firefox to your
/// taskbar" toast over the primary monitor that broke the next capture-based test.
const FIREFOX_PREFS: &str = r#"user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("browser.aboutwelcome.enabled", false);
user_pref("browser.startup.homepage_override.mstone", "ignore");
user_pref("startup.homepage_welcome_url", "");
user_pref("startup.homepage_welcome_url.additional", "");
user_pref("datareporting.policy.dataSubmissionPolicyBypassNotification", true);
user_pref("toolkit.telemetry.reportingpolicy.firstRun", false);
user_pref("browser.sessionstore.resume_from_crash", false);
user_pref("browser.tabs.warnOnClose", false);
user_pref("browser.shell.skipDefaultBrowserCheckOnFirstRun", true);
user_pref("browser.shell.didSkipDefaultBrowserCheckOnFirstRun", true);
user_pref("browser.startup.upgradeDialog.enabled", false);
user_pref("browser.shell.checkDefaultBrowser.taskbarPin", false);
user_pref("browser.taskbarTabs.enabled", false);
user_pref("browser.messaging-system.whatsNewPanel.enabled", false);
user_pref("messaging-system.rsexperimentloader.enabled", false);
user_pref("browser.newtabpage.activity-stream.asrouter.userprefs.cfr.features", false);
user_pref("browser.newtabpage.activity-stream.asrouter.userprefs.cfr.addons", false);
user_pref("browser.newtabpage.activity-stream.feeds.asrouterfeed", false);
user_pref("browser.newtabpage.activity-stream.asrouter.providers.onboarding", "");
user_pref("browser.newtabpage.activity-stream.asrouter.providers.cfr", "");
user_pref("browser.newtabpage.activity-stream.asrouter.providers.message-groups", "");
user_pref("browser.newtabpage.activity-stream.asrouter.providers.messaging-experiments", "");
user_pref("browser.startup.upgradeDialog.pinEnabled", false);
"#;

impl Browser {
    fn exe(name: &str) -> Option<PathBuf> {
        let candidates: &[&str] = match name {
            "chrome" => &[
                r"C:\Program Files\Google\Chrome\Application\chrome.exe",
                r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
            ],
            "firefox" => &[
                r"C:\Program Files\Mozilla Firefox\firefox.exe",
                r"C:\Program Files (x86)\Mozilla Firefox\firefox.exe",
            ],
            _ => &[
                r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
                r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
            ],
        };
        candidates.iter().map(PathBuf::from).find(|p| p.exists())
    }

    /// Top-level window class of `name`'s browser windows.
    fn class(name: &str) -> &'static str {
        if name == "firefox" {
            "MozillaWindowClass"
        } else {
            "Chrome_WidgetWin_1"
        }
    }

    /// Launch `name` on the frame-counting page and wait (15 s) for its window: a visible browser window whose title
    /// starts with `n<digits>` and that did not exist before the launch.
    fn launch(name: &str) -> Option<Self> {
        let exe = Self::exe(name)?;
        let exe_name = exe
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or("")
            .to_string();
        assert!(
            !exe_name.is_empty(),
            "{name}: browser executable has no file name: {}",
            exe.display()
        );
        let before = browser_windows();
        let profile =
            std::env::temp_dir().join(format!("planor-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&profile);
        fs::create_dir_all(&profile).ok()?;
        let page = profile.join("frames.html");
        fs::write(&page, FRAME_HTML).ok()?;
        let mut cmd = Command::new(exe);
        if name == "firefox" {
            fs::write(profile.join("user.js"), FIREFOX_PREFS).ok()?;
            cmd.arg("-profile")
                .arg(&profile)
                .args(["-no-remote", "-new-instance", "-new-window"])
                .arg(&page);
        } else {
            cmd.arg(format!("--user-data-dir={}", profile.display()))
                .args([
                    "--no-first-run",
                    "--no-default-browser-check",
                    "--new-window",
                ])
                .arg(format!(
                    "--app=file:///{}",
                    page.display().to_string().replace('\\', "/")
                ));
        }
        // The browser's own output is not used; null handles also stop a leftover descendant from holding the
        // test harness's output pipes open when a test fails.
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = cmd.spawn().ok()?;
        let mut browser = Self {
            hwnd: 0,
            pid: child.id(),
            exe_name,
            child,
            window_owner: None,
            profile,
        };
        let until = Instant::now() + Duration::from_secs(15);
        let mut empty_tree_polls = 0u32;
        while Instant::now() < until {
            // Firefox relaunches itself: the spawned root exits and its child is the real browser. The launched
            // tree must live; an unrelated browser window is still rejected by the ancestry check below.
            if launch_tree_alive(&mut browser.child, browser.pid) {
                empty_tree_polls = 0;
            } else {
                empty_tree_polls += 1;
                assert!(
                    empty_tree_polls < 10,
                    "{name}: the launched browser tree disappeared before a test window appeared"
                );
            }
            let new_windows: Vec<isize> = browser_windows()
                .into_iter()
                .filter(|h| !before.contains(h))
                .collect();
            if !new_windows.is_empty() {
                let parents = process_parents().expect("cannot verify browser process ancestry");
                for h in new_windows {
                    let Some(owner) = window_process(h) else {
                        continue;
                    };
                    assert!(
                        process_in_tree(owner, browser.pid, &parents),
                        "{name}: unrelated browser window {h:#x} from pid {owner} appeared; it was not touched"
                    );
                    assert!(
                        process_runs_identity(owner, &browser.exe_name, &browser.profile),
                        "{name}: window {h:#x} is owned by pid {owner}, which does not run the test's own \
                         {} with profile {}; it was not touched",
                        browser.exe_name,
                        browser.profile.display()
                    );
                    let raw = unsafe {
                        windows_sys::Win32::System::Threading::OpenProcess(
                            windows_sys::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION,
                            0,
                            owner,
                        )
                    };
                    assert!(
                        !raw.is_null(),
                        "{name}: cannot retain the verified browser owner pid {owner}"
                    );
                    let owner_handle = unsafe { OwnedHandle::from_raw_handle(raw as _) };
                    if window_process(h) != Some(owner) {
                        continue;
                    }
                    let parents = process_parents().expect("cannot recheck retained browser owner");
                    assert!(
                        process_in_tree(owner, browser.pid, &parents),
                        "{name}: browser owner pid {owner} changed before it could be retained"
                    );
                    browser.hwnd = h;
                    browser.window_owner = Some(owner_handle);
                    // A fresh profile can open extra windows of its own. Check ancestry again before
                    // closing any of them, and close only windows still owned by this verified PID.
                    thread::sleep(Duration::from_millis(1500));
                    assert!(
                        launch_tree_alive(&mut browser.child, browser.pid),
                        "{name}: the launched browser tree disappeared before window cleanup"
                    );
                    let parents = process_parents().expect("cannot recheck browser ancestry");
                    assert!(
                        process_in_tree(owner, browser.pid, &parents),
                        "{name}: window owner pid {owner} is no longer in the launched tree"
                    );
                    assert!(
                        process_runs_identity(owner, &browser.exe_name, &browser.profile),
                        "{name}: window owner pid {owner} no longer runs the test profile {}; it was not touched",
                        browser.profile.display()
                    );
                    close_other_windows_of(h, owner, &browser.exe_name, &browser.profile);
                    return Some(browser);
                }
            }
            thread::sleep(Duration::from_millis(200));
        }
        Some(browser)
    }

    /// Frames the page reports so far, or None when the title does not start with `n<digits>`.
    fn frames(&self) -> Option<u64> {
        let mut buf = [0u16; 128];
        let n = unsafe { GetWindowTextW(self.hwnd as _, buf.as_mut_ptr(), 128) }.max(0) as usize;
        frame_count(&String::from_utf16_lossy(&buf[..n]))
    }

    /// Frames painted over `ms` milliseconds.
    fn frames_over(&self, ms: u64) -> u64 {
        let a = self.frames().unwrap_or(0);
        thread::sleep(Duration::from_millis(ms));
        self.frames().unwrap_or(0).saturating_sub(a)
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        // Only the retained launch root and its current descendants may be terminated, and only when the process
        // runs this test's own browser executable with the test's throwaway profile directory in its command line.
        // Never terminate a window owner separately, even if a browser delegated a window to it. Firefox relaunches
        // itself: the spawned root is a short-lived launcher whose child is the real browser, so when the root has
        // already exited its live children (their parent id is the root's pid, which the Child handle keeps from
        // being reused) are verified and killed one by one.
        let root_alive = matches!(self.child.try_wait(), Ok(None));
        let targets: Vec<u32> = if root_alive {
            vec![self.pid]
        } else {
            tree_children(self.pid)
        };
        let terminated = if root_alive {
            process_runs_identity(self.pid, &self.exe_name, &self.profile)
                && kill_verified_pid(self.pid)
        } else {
            let mut ok = true;
            for &pid in &targets {
                if !process_runs_identity(pid, &self.exe_name, &self.profile) {
                    ok = false;
                    continue;
                }
                ok &= kill_verified_pid(pid);
            }
            ok
        };
        if !terminated {
            eprintln!(
                "browser tree of root {} was not safely terminated; the test profile {} was left alone",
                self.pid,
                self.profile.display()
            );
            return;
        }
        let _ = self.child.wait();
        // The profile directory is removable once no process holds it open.
        for _ in 0..20 {
            if fs::remove_dir_all(&self.profile).is_ok() || !self.profile.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(250));
        }
    }
}

/// Visible, unowned, resizable top-level windows of `keep`'s process other than `keep` (the windows a tiler tiles).
fn other_windows_of(keep: isize) -> Vec<isize> {
    struct Q {
        pid: u32,
        keep: isize,
        out: Vec<isize>,
    }
    unsafe extern "system" fn cb(h: HWND, l: isize) -> i32 {
        unsafe {
            let q = &mut *(l as *mut Q);
            let mut p = 0u32;
            GetWindowThreadProcessId(h, &mut p);
            let style = GetWindowLongW(h, GWL_STYLE) as u32;
            if p == q.pid
                && h as isize != q.keep
                && IsWindowVisible(h) != 0
                && GetWindow(h, GW_OWNER).is_null()
                && style & WS_THICKFRAME != 0
            {
                q.out.push(h as isize);
            }
            1
        }
    }
    let mut q = Q {
        pid: 0,
        keep,
        out: vec![],
    };
    unsafe { GetWindowThreadProcessId(keep as _, &mut q.pid) };
    unsafe { EnumWindows(Some(cb), &mut q as *mut Q as isize) };
    q.out
}

/// Close only other windows still owned by the verified, handle-retained browser process, after confirming that
/// the process still runs the test's browser executable with the test's throwaway profile.
fn close_other_windows_of(keep: isize, owner: u32, exe_name: &str, profile: &Path) {
    assert_eq!(
        window_process(keep),
        Some(owner),
        "browser window changed owner"
    );
    assert!(
        process_runs_identity(owner, exe_name, profile),
        "browser owner pid {owner} does not run {exe_name} with the test profile {}; no window was closed",
        profile.display()
    );
    for h in other_windows_of(keep) {
        assert_eq!(
            window_process(h),
            Some(owner),
            "extra browser window changed owner"
        );
        assert!(
            close_window_of_verified_process(h, exe_name, profile),
            "extra browser window {h:#x} is not owned by the verified test browser; it was not closed"
        );
    }
    let until = Instant::now() + Duration::from_secs(5);
    while window_process(keep) == Some(owner)
        && !other_windows_of(keep).is_empty()
        && Instant::now() < until
    {
        thread::sleep(Duration::from_millis(100));
    }
}

/// The frame count in a window title `n<digits>` (Chromium app windows) or `n<digits> — Mozilla Firefox`.
fn frame_count(title: &str) -> Option<u64> {
    let digits: String = title
        .strip_prefix('n')?
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    let rest = &title[1 + digits.len()..];
    if digits.is_empty() || !(rest.is_empty() || rest.starts_with(' ')) {
        return None;
    }
    digits.parse().ok()
}

#[test]
fn frame_count_reads_chromium_and_firefox_titles() {
    assert_eq!(frame_count("n0"), Some(0));
    assert_eq!(frame_count("n1234"), Some(1234));
    assert_eq!(frame_count("n77 — Mozilla Firefox"), Some(77));
    assert_eq!(frame_count("news"), None);
    assert_eq!(frame_count("n12x"), None);
    assert_eq!(frame_count("New Tab"), None);
}

#[test]
#[ignore]
fn browser_ownership_accepts_only_the_recorded_process_tree() {
    let parents = std::collections::HashMap::from([
        (10, 1),
        (11, 10),
        (12, 11),
        (20, 2),
        (21, 20),
        (30, 31),
        (31, 30),
        (40, 99),
    ]);
    assert!(process_in_tree(10, 10, &parents));
    assert!(process_in_tree(11, 10, &parents));
    assert!(process_in_tree(12, 10, &parents));
    assert!(!process_in_tree(20, 10, &parents));
    assert!(!process_in_tree(21, 10, &parents));
    assert!(!process_in_tree(30, 10, &parents));
    assert!(!process_in_tree(40, 10, &parents));
    assert!(!process_in_tree(0, 10, &parents));
    assert!(!process_in_tree(0, 0, &parents));
}

/// Visible top-level browser windows (Chromium or Firefox) whose title is a frame count.
fn browser_windows() -> Vec<isize> {
    unsafe extern "system" fn cb(h: HWND, l: isize) -> i32 {
        unsafe {
            if IsWindowVisible(h) != 0 {
                let mut class = [0u16; 64];
                let n = GetClassNameW(h, class.as_mut_ptr(), 64).max(0) as usize;
                let class = String::from_utf16_lossy(&class[..n]);
                let mut title = [0u16; 128];
                let t = GetWindowTextW(h, title.as_mut_ptr(), 128).max(0) as usize;
                let title = String::from_utf16_lossy(&title[..t]);
                if (class.starts_with("Chrome_WidgetWin") || class == "MozillaWindowClass")
                    && frame_count(&title).is_some()
                {
                    (*(l as *mut Vec<isize>)).push(h as isize);
                }
            }
            1
        }
    }
    let mut v: Vec<isize> = vec![];
    unsafe { EnumWindows(Some(cb), &mut v as *mut _ as isize) };
    v
}

/// Add a tile rule for `class` windows of process `exe_name` (e.g. "chrome.exe") to the isolated daemon's config,
/// before its catch-all ignore rule. Call before `Daemon::start`.
fn tile_process(d: &Daemon, class: &str, exe_name: &str) {
    let path = d.dir.join("planor/planor.toml");
    let cfg = fs::read_to_string(&path).unwrap();
    let catch_all = "[[rules]]\nclass=\"*\"\naction=\"ignore\"\n";
    assert!(
        cfg.contains(catch_all),
        "test config has no catch-all ignore rule"
    );
    let rule = format!("[[rules]]\nclass={class:?}\nprocess={exe_name:?}\naction=\"tile\"\n");
    fs::write(&path, cfg.replacen(catch_all, &(rule + catch_all), 1)).unwrap();
}

/// Process ids of every running planor.exe. Called before the test's own daemon starts, so each one is a real
/// daemon (the owner's, or another worktree's): it tiles every browser window too and drags the test's browser back
/// on screen, so the layout never settles. verify.ps1 stops the owner's daemon for these tests (exclusive set).
fn planor_pids() -> Vec<u32> {
    Command::new("tasklist")
        .args(["/FI", "IMAGENAME eq planor.exe", "/FO", "CSV", "/NH"])
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter_map(|l| l.split(',').nth(1)?.trim_matches('"').parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// One line per tile (id, parked, os_rect, expected_rect) for assertion messages.
fn tiles_summary(st: &serde_json::Value) -> String {
    let r = |v: &serde_json::Value| format!("[{},{},{},{}]", v["x"], v["y"], v["w"], v["h"]);
    st["tiles"]
        .as_array()
        .map(|ts| {
            ts.iter()
                .map(|t| {
                    format!(
                        "{} parked={} os={} exp={}",
                        t["id"],
                        t["parked"],
                        r(&t["os_rect"]),
                        r(&t["expected_rect"])
                    )
                })
                .collect::<Vec<_>>()
                .join("; ")
        })
        .unwrap_or_default()
        + &format!(" park_x={}", st["park_x"])
}
/// Titles of the visible, unowned, resizable `class` windows whose process runs `exe` (what the test's rule tiles).
fn tileable_windows_of_exe(class: &str, exe: &std::path::Path) -> Vec<String> {
    struct Q {
        class: String,
        exe: String,
        out: Vec<String>,
    }
    unsafe extern "system" fn cb(h: HWND, l: isize) -> i32 {
        unsafe {
            let q = &mut *(l as *mut Q);
            let mut c = [0u16; 64];
            let n = GetClassNameW(h, c.as_mut_ptr(), 64).max(0) as usize;
            if IsWindowVisible(h) == 0
                || !GetWindow(h, GW_OWNER).is_null()
                || GetWindowLongW(h, GWL_STYLE) as u32 & WS_THICKFRAME == 0
                || String::from_utf16_lossy(&c[..n]) != q.class
            {
                return 1;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(h, &mut pid);
            let p = windows_sys::Win32::System::Threading::OpenProcess(
                windows_sys::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                pid,
            );
            if p.is_null() {
                return 1;
            }
            let mut path = [0u16; 1024];
            let mut len = 1024u32;
            let ok = windows_sys::Win32::System::Threading::QueryFullProcessImageNameW(
                p,
                0,
                path.as_mut_ptr(),
                &mut len,
            );
            windows_sys::Win32::Foundation::CloseHandle(p);
            if ok != 0
                && String::from_utf16_lossy(&path[..len as usize]).eq_ignore_ascii_case(&q.exe)
            {
                let mut t = [0u16; 128];
                let k = GetWindowTextW(h, t.as_mut_ptr(), 128).max(0) as usize;
                q.out.push(String::from_utf16_lossy(&t[..k]));
            }
            1
        }
    }
    let mut q = Q {
        class: class.to_string(),
        exe: exe.display().to_string(),
        out: vec![],
    };
    unsafe { EnumWindows(Some(cb), &mut q as *mut Q as isize) };
    q.out
}

/// (video freeze notes 204600005, 204633654, 204754397, 214937314, 215143595) A real Chrome / Edge window that
/// Planor scrolls out of view must keep painting while it is parked, so its stand-in is live and it reappears
/// without a frozen or black frame. Chromium stops painting a window whose rectangle touches no monitor, and also
/// one its native occlusion tracker thinks is covered. Fails (0 frames while parked) when parking moves the window
/// off every monitor.
fn browser_keeps_painting_while_parked(name: &str) {
    aware();
    let Some(exe) = Browser::exe(name) else {
        println!("SKIPPED_NO_{}", name.to_uppercase());
        return;
    };
    let others = planor_pids();
    assert!(
        others.is_empty(),
        "{name}: another planor.exe is running (pids {others:?}); it tiles the test's browser too, so stop it first \
         (verify.ps1 does this for the exclusive set)"
    );
    // The tile rule matches the browser's exe, so any browser window the user already has open would be tiled into
    // the test's strip too (a leftover `firefox -private-window` did exactly that). The test never closes the user's
    // windows: it refuses to run beside them.
    let foreign = tileable_windows_of_exe(Browser::class(name), &exe);
    assert!(
        foreign.is_empty(),
        "{name}: close the open {name} windows first (titles {foreign:?}); the test's tile rule would tile them too"
    );
    let exe_name = exe.file_name().unwrap().to_string_lossy().to_string();
    let mut d = Daemon::new(&format!("browser-park-{name}"));
    tile_process(&d, Browser::class(name), &exe_name);
    d.start();
    // The browser is the first column; three sentinels open after it, so focusing the last one scrolls the
    // browser off the primary monitor and parks it.
    let browser = Browser::launch(name).expect("browser launch");
    assert_ne!(
        browser.hwnd, 0,
        "{name}: no frame-counting window appeared within 15 s"
    );
    let until = Instant::now() + Duration::from_secs(8);
    while tile_of(&daemon_state(&d), browser.hwnd).is_none() {
        assert!(
            Instant::now() < until,
            "{name}: the daemon did not tile the browser window"
        );
        thread::sleep(Duration::from_millis(200));
    }
    let s0 = Sentinel::at(0, 0, 40, 40);
    let s1 = Sentinel::at(1, 0, 120, 40);
    let s2 = Sentinel::at(2, 0, 200, 40);
    assert!(
        wait_settled(&d, 4, Duration::from_secs(6)),
        "{name}: layout did not settle; tiles: {}",
        tiles_summary(&daemon_state(&d))
    );
    // Only the test's windows may be tiled: a stray browser window (first-run page, restore prompt) in the strip
    // changes which tile parks and covers the parked one.
    let ours = [browser.hwnd, s0.hwnd, s1.hwnd, s2.hwnd];
    let st = daemon_state(&d);
    let strays: Vec<i64> = st["tiles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t["monitor"] == tile_of(&st, browser.hwnd).unwrap()["monitor"])
        .filter_map(|t| t["id"].as_i64())
        .filter(|id| !ours.contains(&(*id as isize)))
        .collect();
    assert!(
        strays.is_empty(),
        "{name}: only the browser and the 3 sentinels may be tiled; strays {strays:?}; tiles: {}",
        tiles_summary(&st)
    );
    claim_fg(browser.hwnd);
    assert!(
        wait_settled(&d, 4, Duration::from_secs(4)),
        "{name}: layout did not settle after focusing the browser"
    );
    let on_screen = browser.frames_over(2000);
    assert!(
        on_screen >= 60,
        "{name}: the page must animate on screen first (frames/2s={on_screen})"
    );

    // Walk the focus to the last sentinel: the browser scrolls out of view and is parked.
    let mut parked = false;
    for &s in [s0.hwnd, s1.hwnd, s2.hwnd].iter().cycle().take(9) {
        claim_fg(s);
        if wait_settled(&d, 4, Duration::from_secs(4))
            && tile_of(&daemon_state(&d), browser.hwnd)
                .is_some_and(|t| t["parked"].as_bool() == Some(true))
        {
            parked = true;
            break;
        }
    }
    assert!(
        parked,
        "{name}: setup: focusing the windows to its right must park the browser"
    );
    // Give Chromium's occlusion tracker time to settle, then sample for 6 s.
    thread::sleep(Duration::from_millis(1500));
    let samples: Vec<u64> = (0..3).map(|_| browser.frames_over(2000)).collect();
    let r = {
        let mut r = RECT::default();
        unsafe { GetWindowRect(browser.hwnd as _, &mut r) };
        (r.left, r.top, r.right, r.bottom)
    };
    assert!(
        samples.iter().all(|&f| f >= 60),
        "{name}: a parked browser must keep painting (frames per 2 s while parked: {samples:?}, window rect {r:?})"
    );
    // Back on screen it paints as before.
    claim_fg(browser.hwnd);
    assert!(
        wait_settled(&d, 4, Duration::from_secs(4)),
        "{name}: layout did not settle after refocusing"
    );
    let back = browser.frames_over(2000);
    assert!(
        back >= 60,
        "{name}: the browser must paint after it returns (frames/2s={back})"
    );
    drop(browser);
    d.stop();
    drop((s0, s1, s2));
}

#[test]
#[ignore]
fn chrome_keeps_painting_while_parked() {
    browser_keeps_painting_while_parked("chrome");
}

#[test]
#[ignore]
fn edge_keeps_painting_while_parked() {
    browser_keeps_painting_while_parked("edge");
}

/// #182 probe 2: a disposable Chrome window that is MAXIMIZED when Planor captures and parks it, then a clean test-daemon
/// stop. Prints the saved recovery-journal JSON (show/flags) and the read-only window snapshots.
#[test]
#[ignore]
fn chrome_maximized_park_stop_probe() {
    aware();
    let Some(exe) = Browser::exe("chrome") else {
        println!("SKIPPED_NO_CHROME");
        return;
    };
    let foreign = tileable_windows_of_exe(Browser::class("chrome"), &exe);
    assert!(
        foreign.is_empty(),
        "close the open chrome windows first (titles {foreign:?})"
    );
    let mut d = Daemon::new("chrome-max-probe");
    tile_process(&d, Browser::class("chrome"), "chrome.exe");
    d.start();
    let browser = Browser::launch("chrome").expect("chrome launch");
    assert_ne!(browser.hwnd, 0);
    unsafe { ShowWindow(browser.hwnd as _, SW_MAXIMIZE) };
    thread::sleep(Duration::from_millis(600));
    probe_browser_windows("maximized");
    let s0 = Sentinel::at(0, 0, 40, 40);
    let s1 = Sentinel::at(1, 0, 120, 40);
    let s2 = Sentinel::at(2, 0, 200, 40);
    assert!(
        wait_settled(&d, 4, Duration::from_secs(6)),
        "layout did not settle; tiles: {}",
        tiles_summary(&daemon_state(&d))
    );
    claim_fg(s0.hwnd);
    assert!(wait_settled(&d, 4, Duration::from_secs(4)));
    let mut parked = false;
    for &s in [s1.hwnd, s2.hwnd].iter().cycle().take(6) {
        claim_fg(s);
        if wait_settled(&d, 4, Duration::from_secs(4))
            && tile_of(&daemon_state(&d), browser.hwnd)
                .is_some_and(|t| t["parked"].as_bool() == Some(true))
        {
            parked = true;
            break;
        }
    }
    assert!(parked, "setup: the maximized browser must park");
    assert!(
        wait_until(Duration::from_secs(2), || {
            window_region_kind(browser.hwnd) != 0 && has_park_marker(browser.hwnd)
        }),
        "setup: the parked browser must carry a hiding region and marker"
    );
    thread::sleep(Duration::from_millis(400));
    probe_browser_windows("maximized-parked");
    let journal = d.call_output(&["db", "sql", "SELECT raw_json FROM recovery_windows"]);
    println!(
        "PROBE journal={:?}",
        String::from_utf8_lossy(&journal.stdout)
    );
    d.stop();
    thread::sleep(Duration::from_millis(500));
    probe_browser_windows("maximized-after-stop");
    d.start();
    thread::sleep(Duration::from_millis(1500));
    probe_browser_windows("maximized-after-restart");
    let _ = d.call_args(&["stop"]);
    drop(browser);
    drop((s0, s1, s2));
    let _ = d.p.take().map(|mut p| p.kill());
}

/// #182 probe 3: a disposable Chrome window hidden with `ShowWindow(SW_HIDE)` (the shape Chrome's background-mode
/// close leaves: visible=0, normal rect, process alive) while it is (a) the active visible tile and (b) parked behind
/// the hiding region; then a clean test-daemon stop and restart. Shows what Planor's hide handling and journal
/// restore do to a hidden browser window.
#[test]
#[ignore]
fn chrome_hidden_window_planor_probe() {
    aware();
    let Some(exe) = Browser::exe("chrome") else {
        println!("SKIPPED_NO_CHROME");
        return;
    };
    let foreign = tileable_windows_of_exe(Browser::class("chrome"), &exe);
    assert!(
        foreign.is_empty(),
        "close the open chrome windows first (titles {foreign:?})"
    );
    // (a) hidden while it is the active visible tile.
    {
        let mut d = Daemon::new("chrome-hide-a");
        tile_process(&d, Browser::class("chrome"), "chrome.exe");
        d.start();
        let browser = Browser::launch("chrome").expect("chrome launch");
        let s0 = Sentinel::at(0, 0, 40, 40);
        let s1 = Sentinel::at(1, 0, 120, 40);
        assert!(
            wait_settled(&d, 3, Duration::from_secs(6)),
            "layout did not settle; tiles: {}",
            tiles_summary(&daemon_state(&d))
        );
        claim_fg(browser.hwnd);
        assert!(wait_settled(&d, 3, Duration::from_secs(4)));
        probe_browser_windows("a-tiled");
        unsafe { ShowWindow(browser.hwnd as _, SW_HIDE) };
        thread::sleep(Duration::from_millis(800));
        probe_browser_windows("a-hidden");
        let st = daemon_state(&d);
        println!(
            "PROBE a-state tiles={} parked={:?}",
            st["tiles"].as_array().map(|t| t.len()).unwrap_or(0),
            st["parked"]
        );
        d.stop();
        thread::sleep(Duration::from_millis(500));
        probe_browser_windows("a-after-stop");
        d.start();
        thread::sleep(Duration::from_millis(1200));
        probe_browser_windows("a-after-restart");
        let _ = d.call_args(&["stop"]);
        drop(browser);
        drop((s0, s1));
        let _ = d.p.take().map(|mut p| p.kill());
    }
    // (b) hidden while it is parked behind the hiding region.
    {
        let mut d = Daemon::new("chrome-hide-b");
        tile_process(&d, Browser::class("chrome"), "chrome.exe");
        d.start();
        let browser = Browser::launch("chrome").expect("chrome launch");
        let s0 = Sentinel::at(0, 0, 40, 40);
        let s1 = Sentinel::at(1, 0, 120, 40);
        let s2 = Sentinel::at(2, 0, 200, 40);
        assert!(
            wait_settled(&d, 4, Duration::from_secs(6)),
            "layout did not settle; tiles: {}",
            tiles_summary(&daemon_state(&d))
        );
        claim_fg(browser.hwnd);
        assert!(wait_settled(&d, 4, Duration::from_secs(4)));
        let mut parked = false;
        for &s in [s0.hwnd, s1.hwnd, s2.hwnd].iter().cycle().take(9) {
            claim_fg(s);
            if wait_settled(&d, 4, Duration::from_secs(4))
                && tile_of(&daemon_state(&d), browser.hwnd)
                    .is_some_and(|t| t["parked"].as_bool() == Some(true))
            {
                parked = true;
                break;
            }
        }
        assert!(parked, "setup: the browser must park");
        assert!(
            wait_until(Duration::from_secs(2), || {
                window_region_kind(browser.hwnd) != 0 && has_park_marker(browser.hwnd)
            }),
            "setup: parked browser must carry a region and marker"
        );
        probe_browser_windows("b-parked");
        unsafe { ShowWindow(browser.hwnd as _, SW_HIDE) };
        thread::sleep(Duration::from_millis(800));
        probe_browser_windows("b-hidden");
        let st = daemon_state(&d);
        println!(
            "PROBE b-state tiles={} parked={:?}",
            st["tiles"].as_array().map(|t| t.len()).unwrap_or(0),
            st["parked"]
        );
        d.stop();
        thread::sleep(Duration::from_millis(500));
        probe_browser_windows("b-after-stop");
        d.start();
        thread::sleep(Duration::from_millis(1200));
        probe_browser_windows("b-after-restart");
        let _ = d.call_args(&["stop"]);
        drop(browser);
        drop((s0, s1, s2));
        let _ = d.p.take().map(|mut p| p.kill());
    }
}

/// #182 reproduction probe: a disposable Chrome window parked behind the hiding region, then a clean test-daemon
/// stop, restart, and force-kill adoption, with a read-only window-state snapshot after each step. Prints every
/// `PROBE` line with `--nocapture`; asserts only the setup so a snapshot shows the real state even when it is wrong.
#[test]
#[ignore]
fn chrome_park_stop_restart_window_state_probe() {
    aware();
    let Some(exe) = Browser::exe("chrome") else {
        println!("SKIPPED_NO_CHROME");
        return;
    };
    let foreign = tileable_windows_of_exe(Browser::class("chrome"), &exe);
    assert!(
        foreign.is_empty(),
        "close the open chrome windows first (titles {foreign:?})"
    );
    probe_browser_windows("before-daemon");
    let mut d = Daemon::new("chrome-probe");
    tile_process(&d, Browser::class("chrome"), "chrome.exe");
    d.start();
    let browser = Browser::launch("chrome").expect("chrome launch");
    assert_ne!(
        browser.hwnd, 0,
        "no frame-counting chrome window appeared within 15 s"
    );
    thread::sleep(Duration::from_millis(500));
    probe_browser_windows("launched");
    let s0 = Sentinel::at(0, 0, 40, 40);
    let s1 = Sentinel::at(1, 0, 120, 40);
    let s2 = Sentinel::at(2, 0, 200, 40);
    assert!(
        wait_settled(&d, 4, Duration::from_secs(6)),
        "layout did not settle; tiles: {}",
        tiles_summary(&daemon_state(&d))
    );
    claim_fg(browser.hwnd);
    assert!(
        wait_settled(&d, 4, Duration::from_secs(4)),
        "layout did not settle after focusing the browser"
    );
    let mut parked = false;
    for &s in [s0.hwnd, s1.hwnd, s2.hwnd].iter().cycle().take(9) {
        claim_fg(s);
        if wait_settled(&d, 4, Duration::from_secs(4))
            && tile_of(&daemon_state(&d), browser.hwnd)
                .is_some_and(|t| t["parked"].as_bool() == Some(true))
        {
            parked = true;
            break;
        }
    }
    assert!(
        parked,
        "setup: focusing the sentinels must park the browser"
    );
    assert!(
        wait_until(Duration::from_secs(2), || {
            window_region_kind(browser.hwnd) != 0 && has_park_marker(browser.hwnd)
        }),
        "setup: the parked browser must carry a hiding region and marker"
    );
    thread::sleep(Duration::from_millis(500));
    probe_browser_windows("parked");
    d.stop();
    thread::sleep(Duration::from_millis(500));
    probe_browser_windows("after-clean-stop");
    d.start();
    assert!(
        wait_settled(&d, 4, Duration::from_secs(6)),
        "layout did not settle after restart; tiles: {}",
        tiles_summary(&daemon_state(&d))
    );
    thread::sleep(Duration::from_millis(500));
    probe_browser_windows("after-restart");
    // Park again, then kill the daemon without a restore (a crashed or force-killed session).
    let mut parked2 = false;
    for &s in [s2.hwnd, s1.hwnd, s0.hwnd].iter().cycle().take(12) {
        claim_fg(s);
        if wait_settled(&d, 4, Duration::from_secs(4))
            && tile_of(&daemon_state(&d), browser.hwnd)
                .is_some_and(|t| t["parked"].as_bool() == Some(true))
        {
            parked2 = true;
            break;
        }
    }
    assert!(parked2, "second park did not happen");
    assert!(
        wait_until(Duration::from_secs(2), || {
            window_region_kind(browser.hwnd) != 0 && has_park_marker(browser.hwnd)
        }),
        "second park must carry a hiding region and marker"
    );
    probe_browser_windows("parked-again");
    d.kill();
    thread::sleep(Duration::from_millis(500));
    probe_browser_windows("after-kill");
    d.start();
    thread::sleep(Duration::from_millis(1500));
    probe_browser_windows("after-adoption-start");
    let _ = d.call_args(&["stop"]);
    drop(browser);
    thread::sleep(Duration::from_millis(300));
    probe_browser_windows("after-browser-drop");
    drop((s0, s1, s2));
    let _ = d.p.take().map(|mut p| p.kill());
}

#[test]
#[ignore]
fn firefox_keeps_painting_while_parked() {
    browser_keeps_painting_while_parked("firefox");
}

/// N-037: a window owning a D3D11 flip-model swapchain (a video) groups with its neighbour like any other tile, keeps its
/// size, and keeps presenting while grouped.
#[test]
#[ignore]
fn a_video_window_groups_with_its_neighbour_and_keeps_presenting() {
    aware();
    let s0 = Sentinel::at(0, 0, 40, 40);
    let video = VideoWindow::new(120, 80, 640, 480);
    let mut d = Daemon::new_animated("video-group");
    tile_video_class(&d);
    d.start();
    assert!(
        wait_settled(&d, 2, Duration::from_secs(6)),
        "the two windows did not settle"
    );
    claim_fg(video.hwnd);
    assert!(
        wait_settled(&d, 2, Duration::from_secs(4)),
        "layout did not settle after focusing the video"
    );
    thread::sleep(Duration::from_millis(300));
    let before = video.presents();
    assert!(d.call_args(&["key", "stack_toggle"]), "stack_toggle failed");
    thread::sleep(Duration::from_millis(900));
    let st = daemon_state(&d);
    let grouped = st["strips"][0]["columns"].as_array().is_some_and(|cols| {
        cols.iter().any(|c| {
            let m: Vec<i64> = c["members"]
                .as_array()
                .map(|m| m.iter().filter_map(|v| v.as_i64()).collect())
                .unwrap_or_default();
            m.contains(&(video.hwnd as i64)) && m.contains(&(s0.hwnd as i64))
        })
    });
    assert!(
        grouped,
        "expected the video window and its neighbour in one group, observed {}",
        st["strips"][0]["columns"]
    );
    let after = video.presents();
    assert!(
        after > before + 10,
        "expected the grouped video to keep presenting (> 10 frames), observed {} new frames",
        after - before
    );
}

/// N-038: a video window dragged to another screen must reach its destination slot size and keep presenting without a
/// long scaling delay: its client reaches the final size within 600 ms of the drop and never stops presenting for more
/// than 400 ms (the cover holds at most 320 ms).
#[test]
#[ignore]
fn a_video_moved_to_another_screen_scales_without_a_long_delay() {
    aware();
    let ms = mons();
    if ms.len() < 2 {
        println!("SKIPPED_ONE_MONITOR");
        return;
    }
    let (_, wr) = ms[1];
    let resident = Sentinel::at(0, 0, wr.left + 100, wr.top + 100);
    let video = VideoWindow::new(120, 80, 640, 480);
    let mut d = Daemon::new_animated("video-transfer");
    tile_video_class(&d);
    d.start();
    assert!(
        wait_settled(&d, 2, Duration::from_secs(6)),
        "the windows did not settle"
    );
    thread::sleep(Duration::from_millis(400));
    let r = video.rect();
    let from = ((r.left + r.right) / 2, r.top + 12);
    let to = (wr.right - 6, (wr.top + wr.bottom) / 2);
    let mut cursor = POINT::default();
    unsafe { GetCursorPos(&mut cursor) };
    unsafe { SetCursorPos(from.0, from.1) };
    thread::sleep(Duration::from_millis(80));
    unsafe {
        windows_sys::Win32::UI::Input::KeyboardAndMouse::mouse_event(
            windows_sys::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_LEFTDOWN,
            0,
            0,
            0,
            0,
        )
    };
    thread::sleep(Duration::from_millis(80));
    for i in 1..=20 {
        unsafe {
            SetCursorPos(
                from.0 + (to.0 - from.0) * i / 20,
                from.1 + (to.1 - from.1) * i / 20,
            )
        };
        thread::sleep(Duration::from_millis(15));
    }
    thread::sleep(Duration::from_millis(250));
    unsafe {
        windows_sys::Win32::UI::Input::KeyboardAndMouse::mouse_event(
            windows_sys::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_LEFTUP,
            0,
            0,
            0,
            0,
        )
    };
    let dropped = Instant::now();
    let mut last_presents = video.presents();
    let mut last_change = Instant::now();
    let mut longest_gap = Duration::ZERO;
    let mut settled_at: Option<Duration> = None;
    let mut prev_rect = video.rect();
    let mut stable_since = Instant::now();
    while dropped.elapsed() < Duration::from_millis(1500) {
        let p = video.presents();
        if p != last_presents {
            longest_gap = longest_gap.max(last_change.elapsed());
            last_presents = p;
            last_change = Instant::now();
        }
        let now = video.rect();
        if now.left != prev_rect.left
            || now.top != prev_rect.top
            || now.right != prev_rect.right
            || now.bottom != prev_rect.bottom
        {
            prev_rect = now;
            stable_since = Instant::now();
        } else if settled_at.is_none() && stable_since.elapsed() > Duration::from_millis(150) {
            settled_at = Some(dropped.elapsed() - Duration::from_millis(150));
        }
        thread::sleep(Duration::from_millis(5));
    }
    unsafe { SetCursorPos(cursor.x, cursor.y) };
    let on_target = monitor_of_rect(&video.rect()) == Some(1);
    assert!(
        on_target,
        "expected the video on monitor 1 after the drop, observed rect {:?}",
        {
            let r = video.rect();
            [r.left, r.top, r.right, r.bottom]
        }
    );
    let settled = settled_at.expect("the video never stopped moving or resizing");
    assert!(
        settled < Duration::from_millis(600),
        "expected the video at its final size within 600 ms of the drop, observed {settled:?}"
    );
    assert!(
        longest_gap < Duration::from_millis(400),
        "expected the video to keep presenting (no gap over 400 ms), observed a {longest_gap:?} gap"
    );
    drop(resident);
}

fn monitor_of_rect(v: &RECT) -> Option<usize> {
    mons()
        .iter()
        .enumerate()
        .max_by_key(|(_, m)| overlap(v, &m.0))
        .filter(|(_, m)| overlap(v, &m.0) > 0)
        .map(|(i, _)| i)
}
