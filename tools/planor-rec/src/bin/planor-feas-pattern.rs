//! Feasibility spike P3 + P4 + P5 (docs/VISUAL_VERIFICATION_PLAN.md section 9). Throwaway probe.
//!
//! One flip-model pattern window per monitor presents once per vblank. Every pixel is predictable:
//!   counter column (x < 8):  R = c & 0xFF, G = (c >> 8) & 0xFF, B = 0x55
//!   pattern (x >= 8):        R = x & 0xFF, G = y & 0xFF, B = 0x80 | id << 4 | (x >> 8 & 3) << 2 | (y >> 8 & 3)
//! Every captured frame is read back over the window rect and checked pixel by pixel.
//! P3: exact colours (every R and G value 0..255 appears). P4: counter +1 per frame, no tearing (column top ==
//! bottom), present statistics. P5 (--move): the window on monitor 0 jumps between two x positions every 10
//! frames; the capture finds the first frame showing each move.
//! Pointer: at 4 s the cursor is parked inside window 0 for 3 s, unmasked.
//!
//! Usage: planor-feas-pattern --seconds 20 [--drive] [--move] --out <file.json>

use planor_rec::capture;
use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::{
    Arc, Barrier, Mutex,
    atomic::{AtomicBool, AtomicI32, Ordering},
};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

const SIZE: i32 = 512;
const COL: i32 = 8;

fn expected(id: u32, lx: i32, ly: i32, c: u32) -> [u8; 3] {
    if lx < COL {
        [(c & 0xFF) as u8, ((c >> 8) & 0xFF) as u8, 0x55]
    } else {
        [
            (lx & 0xFF) as u8,
            (ly & 0xFF) as u8,
            (0x80 | (id << 4) | (((lx >> 8) & 3) << 2) as u32 | ((ly >> 8) & 3) as u32) as u8,
        ]
    }
}

fn qpc_us() -> i64 {
    planor_rec::util::qpc_us()
}
fn arg(name: &str) -> Option<String> {
    let a: Vec<String> = std::env::args().collect();
    a.iter()
        .position(|x| x == name)
        .and_then(|i| a.get(i + 1).cloned())
}
fn flag(name: &str) -> bool {
    std::env::args().any(|x| x == name)
}

fn device() -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    unsafe {
        let (mut d, mut c) = (None, None);
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut d),
            None,
            Some(&mut c),
        )?;
        Ok((d.unwrap(), c.unwrap()))
    }
}

// ------------------------------------------------------------------------------------------- pattern window
#[derive(Clone, Copy, Serialize, Default)]
struct PresentRec {
    counter: u32,
    after_present_qpc_us: i64,
    present_count: u32,
    present_refresh_count: u32,
    sync_refresh_count: u32,
    sync_qpc_us: i64,
}

struct Shared {
    /// Screen position of the window's client origin (P5 moves it).
    x: AtomicI32,
    y: AtomicI32,
    /// (counter at which the move was issued, QPC after SetWindowPos returned, new x)
    moves: Mutex<Vec<(u32, i64, i32)>>,
    presents: Mutex<Vec<PresentRec>>,
    hwnd: Mutex<isize>,
}

mod win {
    use windows_sys::Win32::Foundation::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    pub unsafe extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        unsafe {
            match m {
                WM_NCHITTEST => HTTRANSPARENT as LRESULT,
                WM_ERASEBKGND => 1,
                _ => DefWindowProcW(h, m, w, l),
            }
        }
    }
}

fn pattern_window(
    id: u32,
    sh: Arc<Shared>,
    moving: bool,
    ready: Arc<Barrier>,
    stop: Arc<AtomicBool>,
) {
    use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    capture::dpi_aware();
    let r: windows::core::Result<()> = (|| unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let class: Vec<u16> = "PlanorSentinelFeasPattern\0".encode_utf16().collect();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(win::proc),
            hInstance: hinst,
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
        let (x0, y0) = (sh.x.load(Ordering::Relaxed), sh.y.load(Ordering::Relaxed));
        let h = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
            class.as_ptr(),
            class.as_ptr(),
            WS_POPUP | WS_VISIBLE,
            x0,
            y0,
            SIZE,
            SIZE,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        );
        let pref: u32 = 1; // DWMWCP_DONOTROUND
        DwmSetWindowAttribute(h, 33, &pref as *const _ as _, 4);
        *sh.hwnd.lock().unwrap() = h as isize;

        let (dev, ctx) = device()?;
        let factory: IDXGIFactory2 = dev.cast::<IDXGIDevice>()?.GetAdapter()?.GetParent()?;
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: SIZE as u32,
            Height: SIZE as u32,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_NONE,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: 0,
            ..Default::default()
        };
        let sc = factory.CreateSwapChainForHwnd(&dev, HWND(h as _), &desc, None, None)?;
        // Pattern texture (counter column left blank; it is written per frame).
        let mut px = vec![0u8; (SIZE * SIZE * 4) as usize];
        for y in 0..SIZE {
            for x in 0..SIZE {
                let e = expected(id, x, y, 0);
                let i = ((y * SIZE + x) * 4) as usize;
                px[i..i + 4].copy_from_slice(&[e[2], e[1], e[0], 255]);
            }
        }
        let td = D3D11_TEXTURE2D_DESC {
            Width: SIZE as u32,
            Height: SIZE as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: px.as_ptr() as _,
            SysMemPitch: (SIZE * 4) as u32,
            SysMemSlicePitch: 0,
        };
        let mut pat = None;
        dev.CreateTexture2D(&td, Some(&init), Some(&mut pat))?;
        let pat = pat.unwrap();
        let mut col = vec![0u8; (COL * SIZE * 4) as usize];
        ready.wait();
        let mut counter: u32 = 0;
        let alt = [x0, x0 - 64];
        let mut msg: MSG = std::mem::zeroed();
        while !stop.load(Ordering::Relaxed) {
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            counter = counter.wrapping_add(1);
            if moving && counter.is_multiple_of(10) {
                let nx = alt[((counter / 10) % 2) as usize];
                SetWindowPos(
                    h,
                    HWND_TOPMOST as _,
                    nx,
                    y0,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
                );
                sh.x.store(nx, Ordering::Relaxed);
                sh.moves.lock().unwrap().push((counter, qpc_us(), nx));
            }
            let e = expected(id, 0, 0, counter);
            for p in col.as_chunks_mut::<4>().0 {
                p.copy_from_slice(&[e[2], e[1], e[0], 255]);
            }
            let bb: ID3D11Texture2D = sc.GetBuffer(0)?;
            ctx.CopyResource(&bb, &pat);
            ctx.UpdateSubresource(
                &bb,
                0,
                Some(&D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: COL as u32,
                    bottom: SIZE as u32,
                    back: 1,
                }),
                col.as_ptr() as _,
                (COL * 4) as u32,
                0,
            );
            drop(bb);
            let hr = sc.Present(1, DXGI_PRESENT(0));
            let t = qpc_us();
            if hr.is_err() {
                return Err(windows::core::Error::from_hresult(hr));
            }
            let mut st = DXGI_FRAME_STATISTICS::default();
            let ok = sc.GetFrameStatistics(&mut st).is_ok();
            sh.presents.lock().unwrap().push(PresentRec {
                counter,
                after_present_qpc_us: t,
                present_count: if ok { st.PresentCount } else { 0 },
                present_refresh_count: if ok { st.PresentRefreshCount } else { 0 },
                sync_refresh_count: if ok { st.SyncRefreshCount } else { 0 },
                sync_qpc_us: if ok {
                    planor_rec::util::ticks_to_us(st.SyncQPCTime, planor_rec::util::qpc_frequency())
                } else {
                    0
                },
            });
        }
        DestroyWindow(h);
        Ok(())
    })();
    if let Err(e) = r {
        eprintln!("pattern window {id}: {e}");
    }
}

// ------------------------------------------------------------------------------------------- capture + check
#[derive(Clone, Serialize, Default)]
struct FrameRec {
    acquire_qpc_us: i64,
    last_present_qpc_us: i64,
    accumulated: u32,
    found_x: i32,
    counter: Option<u32>,
    torn: bool,
    mismatched: u32,
    max_diff: u8,
    first_bad: Option<[i32; 2]>,
    bad_box: Option<[i32; 4]>,
    dxgi_ptr_visible: bool,
    cursor: [i32; 2],
    cursor_showing: bool,
    bad_outside_cursor: u32,
    check_us: i64,
}

fn native_box(rot: i32, nw: u32, nh: u32, l: i32, t: i32, r: i32, b: i32) -> (u32, u32, u32, u32) {
    // monitor-local desktop rect [l,r)x[t,b) -> native box (left, top, right, bottom)
    match rot {
        2 => (t as u32, nh - r as u32, b as u32, nh - l as u32),
        3 => (nw - r as u32, nh - b as u32, nw - l as u32, nh - t as u32),
        4 => (nw - b as u32, l as u32, nw - t as u32, r as u32),
        _ => (l as u32, t as u32, r as u32, b as u32),
    }
}
fn to_desktop(rot: i32, nw: u32, nh: u32, x: u32, y: u32) -> (i32, i32) {
    let (x, y, nw, nh) = (x as i32, y as i32, nw as i32, nh as i32);
    match rot {
        2 => (nh - 1 - y, x),
        3 => (nw - 1 - x, nh - 1 - y),
        4 => (y, nw - 1 - x),
        _ => (x, y),
    }
}

struct CapOut {
    device: String,
    rotation: i32,
    frames: Vec<FrameRec>,
    error: Option<String>,
}

fn capture_thread(
    id: u32,
    info: capture::MonitorInfo,
    sh: Arc<Shared>,
    moving: bool,
    seconds: u64,
    start: Arc<Barrier>,
) -> CapOut {
    capture::dpi_aware();
    planor_rec::util::raise_current_thread_priority();
    let mut frames = Vec::new();
    let mut rotation = 1;
    let r: windows::core::Result<()> = (|| unsafe {
        let (dev, ctx) = device()?;
        let adapter = dev.cast::<IDXGIDevice>()?.GetAdapter()?;
        let mut output = None;
        let mut i = 0;
        while let Ok(o) = adapter.EnumOutputs(i) {
            let d = o.GetDesc()?;
            let n = d.DeviceName.iter().position(|&c| c == 0).unwrap_or(32);
            if String::from_utf16_lossy(&d.DeviceName[..n]) == info.device {
                output = Some(o);
            }
            i += 1;
        }
        let dupl = output
            .unwrap()
            .cast::<IDXGIOutput1>()?
            .DuplicateOutput(&dev)?;
        let dd = dupl.GetDesc();
        rotation = dd.Rotation.0;
        // Read a strip wide enough to contain both P5 positions.
        let (mx, my) = (info.rect.x, info.rect.y);
        let span_l = sh.x.load(Ordering::Relaxed) - mx - if moving { 64 } else { 0 };
        let span_t = sh.y.load(Ordering::Relaxed) - my;
        let (span_r, span_b) = (sh.x.load(Ordering::Relaxed) - mx + SIZE, span_t + SIZE);
        let mut staging: Option<ID3D11Texture2D> = None;
        start.wait();
        let t_end = Instant::now() + Duration::from_secs(seconds);
        while Instant::now() < t_end {
            let mut fi = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res = None;
            match dupl.AcquireNextFrame(100, &mut fi, &mut res) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => continue,
                Err(e) => return Err(e),
            }
            let t1 = qpc_us();
            let cur = unsafe {
                let mut ci = windows_sys::Win32::UI::WindowsAndMessaging::CURSORINFO {
                    cbSize: std::mem::size_of::<
                        windows_sys::Win32::UI::WindowsAndMessaging::CURSORINFO,
                    >() as u32,
                    ..std::mem::zeroed()
                };
                windows_sys::Win32::UI::WindowsAndMessaging::GetCursorInfo(&mut ci);
                ([ci.ptScreenPos.x, ci.ptScreenPos.y], ci.flags & 1 != 0)
            };
            if fi.LastPresentTime == 0 {
                dupl.ReleaseFrame()?;
                continue;
            }
            let tex: ID3D11Texture2D = res.unwrap().cast()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            let (bl, bt, br, bb) = native_box(
                rotation,
                desc.Width,
                desc.Height,
                span_l,
                span_t,
                span_r,
                span_b,
            );
            if staging.is_none() {
                let mut s = None;
                dev.CreateTexture2D(
                    &D3D11_TEXTURE2D_DESC {
                        Width: br - bl,
                        Height: bb - bt,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: desc.Format,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_STAGING,
                        BindFlags: 0,
                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                        MiscFlags: 0,
                    },
                    None,
                    Some(&mut s),
                )?;
                staging = s;
            }
            let st = staging.as_ref().unwrap();
            ctx.CopySubresourceRegion(
                st,
                0,
                0,
                0,
                0,
                &tex,
                0,
                Some(&D3D11_BOX {
                    left: bl,
                    top: bt,
                    front: 0,
                    right: br,
                    bottom: bb,
                    back: 1,
                }),
            );
            dupl.ReleaseFrame()?;
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(st, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            let (bw, bh) = (br - bl, bb - bt);
            let data = std::slice::from_raw_parts(m.pData as *const u8, (m.RowPitch * bh) as usize);
            // desktop(monitor-local) -> pixel
            let at = |dx: i32, dy: i32| -> [u8; 3] {
                // invert to_desktop for the box: search is cheap enough by mapping the four rotations
                let (nx, ny) = match rotation {
                    2 => (dy as u32, (desc.Height as i32 - 1 - dx) as u32),
                    3 => (
                        (desc.Width as i32 - 1 - dx) as u32,
                        (desc.Height as i32 - 1 - dy) as u32,
                    ),
                    4 => ((desc.Width as i32 - 1 - dy) as u32, dx as u32),
                    _ => (dx as u32, dy as u32),
                };
                let i = ((ny - bt) * m.RowPitch + (nx - bl) * 4) as usize;
                [data[i + 2], data[i + 1], data[i]]
            };
            let tc = qpc_us();
            // Locate the window: the left edge of the counter column is the pixel whose B is 0x55 and right
            // neighbour's B is 0x55 while the left neighbour's is not.
            let row = span_t + SIZE / 2;
            let mut found = None;
            for dx in span_l..span_r - COL {
                if at(dx, row)[2] == 0x55
                    && (dx == span_l || at(dx - 1, row)[2] != 0x55)
                    && at(dx + COL - 1, row)[2] == 0x55
                {
                    found = Some(dx);
                    break;
                }
            }
            let mut rec = FrameRec {
                acquire_qpc_us: t1,
                last_present_qpc_us: planor_rec::util::ticks_to_us(
                    fi.LastPresentTime,
                    planor_rec::util::qpc_frequency(),
                ),
                accumulated: fi.AccumulatedFrames,
                found_x: found.map(|v| v + mx).unwrap_or(i32::MIN),
                dxgi_ptr_visible: fi.PointerPosition.Visible.as_bool(),
                cursor: cur.0,
                cursor_showing: cur.1,
                ..Default::default()
            };
            if let Some(wx) = found {
                let top = at(wx, span_t);
                let bot = at(wx, span_t + SIZE - 1);
                let c = top[0] as u32 | (top[1] as u32) << 8;
                rec.counter = Some(c);
                rec.torn = top != bot;
                for ly in 0..SIZE {
                    for lx in 0..SIZE {
                        let got = at(wx + lx, span_t + ly);
                        let want = expected(id, lx, ly, c);
                        if got != want {
                            let d = (0..3)
                                .map(|k| (got[k] as i32 - want[k] as i32).unsigned_abs() as u8)
                                .max()
                                .unwrap();
                            rec.mismatched += 1;
                            rec.max_diff = rec.max_diff.max(d);
                            rec.first_bad.get_or_insert([lx, ly]);
                            let (sx, sy) = (wx + lx + mx, span_t + ly + my);
                            let b = rec.bad_box.get_or_insert([sx, sy, sx + 1, sy + 1]);
                            b[0] = b[0].min(sx);
                            b[1] = b[1].min(sy);
                            b[2] = b[2].max(sx + 1);
                            b[3] = b[3].max(sy + 1);
                            // cursor box: hotspot-relative 64x64 at most (cursor size up to 2x at 96 dpi)
                            let (cx, cy) = (rec.cursor[0], rec.cursor[1]);
                            if !(rec.cursor_showing
                                && sx >= cx - 32
                                && sx < cx + 64
                                && sy >= cy - 32
                                && sy < cy + 64)
                            {
                                rec.bad_outside_cursor += 1;
                            }
                        }
                    }
                }
            }
            rec.check_us = qpc_us() - tc;
            let _ = (bw, to_desktop as fn(i32, u32, u32, u32, u32) -> (i32, i32));
            ctx.Unmap(st, 0);
            frames.push(rec);
        }
        Ok(())
    })();
    CapOut {
        device: info.device,
        rotation,
        frames,
        error: r
            .err()
            .map(|e| format!("{e} [0x{:08X}]", e.code().0 as u32)),
    }
}

// ------------------------------------------------------------------------------------------- report
#[derive(Serialize)]
struct MonitorReport {
    device: String,
    rotation: i32,
    window: [i32; 2],
    frames: usize,
    frames_found: usize,
    missed_capture: u64,
    exact_frames: usize,
    mismatched_frames: usize,
    mismatched_in_pointer_window: usize,
    mismatched_outside_cursor_box: usize,
    dxgi_pointer_visible_frames: usize,
    max_diff: u8,
    first_bad: Option<[i32; 2]>,
    torn_frames: usize,
    counter_steps: BTreeMap<i64, usize>,
    presents: usize,
    present_refresh_steps: BTreeMap<i64, usize>,
    present_count_steps: BTreeMap<i64, usize>,
    check_ms_p99: f64,
    p5: Option<MoveReport>,
    error: Option<String>,
}
#[derive(Serialize)]
struct MoveReport {
    moves: usize,
    observed: usize,
    /// capture frames between the frame carrying the move's counter and the first frame showing the new x
    frames_after_counter: BTreeMap<i64, usize>,
    /// first frame showing the new x: its present time minus the SetWindowPos return, in refresh periods
    periods_after_setwindowpos: BTreeMap<i64, usize>,
}

fn main() {
    capture::dpi_aware();
    planor_rec::util::run_at_full_speed();
    let seconds: u64 = arg("--seconds").and_then(|s| s.parse().ok()).unwrap_or(20);
    let moving = flag("--move");
    let out = arg("--out").unwrap_or_else(|| "pattern.json".into());
    let mons = capture::monitors().expect("monitors");
    let stop = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(Barrier::new(mons.len() + 1));
    let start = Arc::new(Barrier::new(mons.len() + 1));
    let mut shared = Vec::new();
    let mut wins = Vec::new();
    let mut caps = Vec::new();
    for (k, m) in mons.iter().enumerate() {
        let sh = Arc::new(Shared {
            x: AtomicI32::new(m.rect.x + m.rect.w / 2 - SIZE / 2 + 64),
            y: AtomicI32::new(m.rect.y + m.rect.h / 2 - SIZE / 2),
            moves: Mutex::new(Vec::new()),
            presents: Mutex::new(Vec::new()),
            hwnd: Mutex::new(0),
        });
        shared.push(sh.clone());
        let (r, s) = (ready.clone(), stop.clone());
        let mv = moving && k == 0;
        wins.push(std::thread::spawn(move || {
            pattern_window(k as u32, sh, mv, r, s)
        }));
    }
    ready.wait();
    std::thread::sleep(Duration::from_millis(700));
    for (k, m) in mons.iter().enumerate() {
        let (sh, st, info) = (shared[k].clone(), start.clone(), m.clone());
        let mv = moving && k == 0;
        caps.push(std::thread::spawn(move || {
            capture_thread(k as u32, info, sh, mv, seconds, st)
        }));
    }
    let driver = flag("--drive").then(|| {
        let s = stop.clone();
        std::thread::spawn(move || drive(&s))
    });
    start.wait();
    // Pointer: park it inside window 0 from 4 s to 7 s.
    let t0 = qpc_us();
    let mut ptr_window = (0i64, 0i64);
    let (wx, wy) = (
        shared[0].x.load(Ordering::Relaxed),
        shared[0].y.load(Ordering::Relaxed),
    );
    if seconds >= 9 {
        let mut old = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
        unsafe {
            std::thread::sleep(Duration::from_secs(4));
            windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut old);
            ptr_window.0 = qpc_us();
            for i in 0..30 {
                windows_sys::Win32::UI::WindowsAndMessaging::SetCursorPos(
                    wx + 200 + i * 3,
                    wy + 200 + i * 2,
                );
                std::thread::sleep(Duration::from_millis(100));
            }
            windows_sys::Win32::UI::WindowsAndMessaging::SetCursorPos(old.x, old.y);
            ptr_window.1 = qpc_us();
        }
    }
    let _ = t0;
    let outs: Vec<CapOut> = caps.into_iter().map(|c| c.join().unwrap()).collect();
    stop.store(true, Ordering::Relaxed);
    for w in wins {
        let _ = w.join();
    }
    if let Some(d) = driver {
        let _ = d.join();
    }
    let period_us = 1_000_000.0 / 60.0;
    let mut reports = Vec::new();
    for (k, o) in outs.into_iter().enumerate() {
        let f = &o.frames;
        let skip = 2.min(f.len());
        let mut steps = BTreeMap::new();
        let mut prev: Option<u32> = None;
        for r in f.iter().skip(skip) {
            if let Some(c) = r.counter {
                if let Some(p) = prev {
                    *steps
                        .entry(c.wrapping_sub(p) as u16 as i16 as i64)
                        .or_insert(0) += 1;
                }
                prev = Some(c);
            }
        }
        let pres = shared[k].presents.lock().unwrap().clone();
        let mut prs = BTreeMap::new();
        let mut pcs = BTreeMap::new();
        for w in pres.windows(2) {
            *prs.entry(w[1].present_refresh_count as i64 - w[0].present_refresh_count as i64)
                .or_insert(0) += 1;
            *pcs.entry(w[1].present_count as i64 - w[0].present_count as i64)
                .or_insert(0) += 1;
        }
        let mut checks: Vec<i64> = f.iter().map(|r| r.check_us).collect();
        checks.sort();
        let in_ptr = |r: &FrameRec| {
            k == 0 && r.acquire_qpc_us >= ptr_window.0 && r.acquire_qpc_us <= ptr_window.1 + 50_000
        };
        let p5 = (moving && k == 0).then(|| {
            let moves = shared[0].moves.lock().unwrap().clone();
            let mut fac = BTreeMap::new();
            let mut pas = BTreeMap::new();
            let mut observed = 0;
            for (c, t, nx) in &moves {
                let Some(ci) = f.iter().position(|r| {
                    r.counter.is_some_and(|v| {
                        v as u16 >= *c as u16 && (v as u16).wrapping_sub(*c as u16) < 1000
                    })
                }) else {
                    continue;
                };
                let Some(xi) = f.iter().position(|r| {
                    r.last_present_qpc_us >= *t - 100_000
                        && r.found_x == *nx
                        && r.counter
                            .is_some_and(|v| (v as u16).wrapping_sub(*c as u16) < 10)
                }) else {
                    continue;
                };
                observed += 1;
                *fac.entry(xi as i64 - ci as i64).or_insert(0) += 1;
                *pas.entry(((f[xi].last_present_qpc_us - t) as f64 / period_us).round() as i64)
                    .or_insert(0) += 1;
            }
            MoveReport {
                moves: moves.len(),
                observed,
                frames_after_counter: fac,
                periods_after_setwindowpos: pas,
            }
        });
        reports.push(MonitorReport {
            device: o.device,
            rotation: o.rotation,
            window: [
                shared[k].x.load(Ordering::Relaxed),
                shared[k].y.load(Ordering::Relaxed),
            ],
            frames: f.len(),
            frames_found: f.iter().filter(|r| r.counter.is_some()).count(),
            missed_capture: f
                .iter()
                .skip(skip)
                .map(|r| r.accumulated.saturating_sub(1) as u64)
                .sum(),
            exact_frames: f
                .iter()
                .filter(|r| r.counter.is_some() && r.mismatched == 0)
                .count(),
            mismatched_frames: f.iter().filter(|r| r.mismatched > 0).count(),
            mismatched_in_pointer_window: f
                .iter()
                .filter(|r| r.mismatched > 0 && in_ptr(r))
                .count(),
            mismatched_outside_cursor_box: f.iter().filter(|r| r.bad_outside_cursor > 0).count(),
            dxgi_pointer_visible_frames: f.iter().filter(|r| r.dxgi_ptr_visible).count(),
            max_diff: f.iter().map(|r| r.max_diff).max().unwrap_or(0),
            first_bad: f.iter().find_map(|r| r.first_bad),
            torn_frames: f.iter().filter(|r| r.torn).count(),
            counter_steps: steps,
            presents: pres.len(),
            present_refresh_steps: prs,
            present_count_steps: pcs,
            check_ms_p99: checks.get(checks.len() * 99 / 100).copied().unwrap_or(0) as f64 / 1000.0,
            p5,
            error: o.error,
        });
        let mut csv = String::from(
            "acquire_qpc_us,last_present_qpc_us,accumulated,found_x,counter,torn,mismatched,max_diff\n",
        );
        for r in f {
            csv += &format!(
                "{},{},{},{},{},{},{},{},{},{},{},{}\n",
                r.acquire_qpc_us,
                r.last_present_qpc_us,
                r.accumulated,
                r.found_x,
                r.counter.map(|v| v.to_string()).unwrap_or_default(),
                r.torn as u8,
                r.mismatched,
                r.max_diff,
                r.bad_box
                    .map(|b| format!("{} {} {} {}", b[0], b[1], b[2], b[3]))
                    .unwrap_or_default(),
                format!("{} {}", r.cursor[0], r.cursor[1]),
                r.dxgi_ptr_visible as u8,
                r.bad_outside_cursor
            );
        }
        let _ = std::fs::write(format!("{}-m{k}.csv", out.trim_end_matches(".json")), csv);
    }
    let json = serde_json::to_string_pretty(&serde_json::json!({"seconds": seconds, "move": moving, "pointer_window_us": [ptr_window.0, ptr_window.1], "monitors": reports})).unwrap();
    std::fs::write(&out, &json).unwrap();
    println!("{json}");
}

fn drive(stop: &AtomicBool) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
    let tap = |vk: u8| unsafe {
        keybd_event(0x12, 0, 0, 0);
        keybd_event(vk, 0, KEYEVENTF_EXTENDEDKEY, 0);
        keybd_event(vk, 0, KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP, 0);
        keybd_event(0x12, 0, KEYEVENTF_KEYUP, 0);
    };
    let mut i = 0u32;
    while !stop.load(Ordering::Relaxed) {
        tap(if (i / 3).is_multiple_of(2) {
            0x27
        } else {
            0x25
        });
        i += 1;
        std::thread::sleep(Duration::from_millis(300));
    }
}
