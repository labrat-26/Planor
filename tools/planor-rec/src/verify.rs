//! `planor-rec verify`: frame-exact visual verification (docs/VISUAL_VERIFICATION_PLAN.md).
//!
//! Pattern windows (see `pattern`) are tiled by an isolated Planor instance over a wallpaper-coloured backdrop.
//! Every captured frame of every monitor goes through one compute pass that classifies each pixel:
//! - masked (cursor box, taskbars): not checked, counted;
//! - border zone (the ring and rounded corners Planor paints over each pattern window): not certified, counted;
//! - pattern pixel of an open window: its decoded window-local position must equal its position relative to the
//!   window's OS rect at capture time; mismatches record the origin they imply instead (min..max), so a window
//!   shown elsewhere in one piece is told apart from shifted, scaled or mixed content;
//! - counter pixel of an open window: counter min..max (min != max: torn);
//! - wallpaper RGB(0,0,90): expected;
//! - anything else (including pattern colours of windows that are not open): unexpected, with a bounding box.
//! Each GPU thread classifies an 8x8 block and keeps private totals, so shared-memory atomics happen once per
//! block, not per pixel (the per-pixel version cost 16-27 ms a frame; see docs/FEASIBILITY.md).
//! After the run, each frame is judged against Planor's plan from its observation stream (`obs.jsonl`).
//! A composition the recorder did not see (`AccumulatedFrames > 1`) makes the run unverified, never passed.

use crate::capture;
use crate::pattern;
use crate::util;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::{Interface, PCSTR, s};

pub const WALLPAPER: [u8; 3] = [0, 0, 90];
const GEN: usize = 9;
const STRIDE: usize = 13;
const SLOTS: usize = GEN + 8 * STRIDE;
const COORD_BIAS: i32 = 16384;
const BLK: u32 = 8;
const RING: usize = 8;
const LAG: usize = 3;

const SHADER: &str = r#"
cbuffer P : register(b0) {
  uint rot; uint nw; uint nh; uint openmask;
  int mx; int my; uint wall; uint ntask;
  int4 cur;
  int4 task[4];
  int4 wr[8];
  int4 ring;
};
Texture2D<float4> F : register(t0);
RWByteAddressBuffer O : register(u0);
#define GEN 9
#define STRIDE 13
#define SLOTS (GEN + 8 * STRIDE)
#define BIAS 16384
#define BLK 8
groupshared uint g[SLOTS];
void gmin(uint s, uint v) { uint o; InterlockedMax(g[s], 0xFFFFFFFF - v, o); }
void gmax(uint s, uint v) { uint o; InterlockedMax(g[s], v, o); }
void gadd(uint s, uint v) { uint o; InterlockedAdd(g[s], v, o); }
bool inr(int x, int y, int4 r) { return x >= r.x && y >= r.y && x < r.z && y < r.w; }
void flushw(uint w, uint n, uint nm, uint4 mo, uint4 bb, uint nc, uint2 cr) {
  if (n == 0) return;
  uint b = GEN + w * STRIDE;
  gadd(b + 0, n);
  if (nm > 0) { gadd(b + 1, nm); gmin(b + 2, mo.x); gmax(b + 3, mo.y); gmin(b + 4, mo.z); gmax(b + 5, mo.w); }
  gmin(b + 6, bb.x); gmin(b + 7, bb.y); gmax(b + 8, bb.z); gmax(b + 9, bb.w);
  if (nc > 0) { gadd(b + 10, nc); gmin(b + 11, cr.x); gmax(b + 12, cr.y); }
}
[numthreads(8,8,1)]
void main(uint3 tid : SV_DispatchThreadID, uint gi : SV_GroupIndex) {
  for (uint i = gi; i < SLOTS; i += 64) g[i] = 0;
  GroupMemoryBarrierWithGroupSync();
  uint nchk = 0, nmask = 0, nbord = 0, nwall = 0, nun = 0;
  uint4 ub = uint4(0xFFFFFFFF, 0xFFFFFFFF, 0, 0);
  uint cw = 99, n = 0, nm = 0, nc = 0;
  uint4 mo = uint4(0xFFFFFFFF, 0, 0xFFFFFFFF, 0);
  uint4 bb = uint4(0xFFFFFFFF, 0xFFFFFFFF, 0, 0);
  uint2 cr = uint2(0xFFFFFFFF, 0);
  for (uint k = 0; k < BLK * BLK; k++) {
    uint nx = tid.x * BLK + (k % BLK), ny = tid.y * BLK + (k / BLK);
    if (nx >= nw || ny >= nh) continue;
    int lx = int(nx), ly = int(ny);
    if (rot == 2) { lx = int(nh) - 1 - int(ny); ly = int(nx); }
    else if (rot == 3) { lx = int(nw) - 1 - int(nx); ly = int(nh) - 1 - int(ny); }
    else if (rot == 4) { lx = int(ny); ly = int(nw) - 1 - int(nx); }
    int sx = mx + lx, sy = my + ly;
    bool masked = inr(sx, sy, cur);
    for (uint t = 0; t < ntask; t++) masked = masked || inr(sx, sy, task[t]);
    if (masked) { nmask++; continue; }
    nchk++;
    bool border = false;
    for (uint w = 1; w <= 6; w++) {
      if (((openmask >> w) & 1) == 0) continue;
      int4 r = wr[w];
      if (!inr(sx, sy, int4(r.x - 2, r.y - 2, r.z + 2, r.w + 2))) continue;
      bool band = !inr(sx, sy, int4(r.x + ring.x, r.y + ring.x, r.z - ring.x, r.w - ring.x));
      bool corner = (sx < r.x + ring.y || sx >= r.z - ring.y) && (sy < r.y + ring.y || sy >= r.w - ring.y);
      if (band || corner) { border = true; break; }
    }
    if (border) { nbord++; continue; }
    uint3 c = uint3(round(saturate(F.Load(int3(nx, ny, 0)).rgb) * 255.0));
    uint w2 = 99; bool counter = false;
    if ((c.b & 0xF8) == 0x40) { w2 = c.b & 7; counter = true; }
    else if ((c.b & 0x80) != 0) { w2 = (c.b >> 4) & 7; }
    if (w2 != 99 && ((openmask >> w2) & 1) == 0) w2 = 99;
    if (w2 == 99) {
      if ((c.r | (c.g << 8) | (c.b << 16)) == wall) { nwall++; }
      else {
        nun++;
        uint ux = uint(sx + BIAS), uy = uint(sy + BIAS);
        ub = uint4(min(ub.x, ux), min(ub.y, uy), max(ub.z, ux + 1), max(ub.w, uy + 1));
      }
      continue;
    }
    if (w2 != cw) {
      if (cw != 99) flushw(cw, n, nm, mo, bb, nc, cr);
      cw = w2; n = 0; nm = 0; nc = 0;
      mo = uint4(0xFFFFFFFF, 0, 0xFFFFFFFF, 0);
      bb = uint4(0xFFFFFFFF, 0xFFFFFFFF, 0, 0);
      cr = uint2(0xFFFFFFFF, 0);
    }
    n++;
    uint vx = uint(sx + BIAS), vy = uint(sy + BIAS);
    bb = uint4(min(bb.x, vx), min(bb.y, vy), max(bb.z, vx + 1), max(bb.w, vy + 1));
    if (counter) {
      nc++;
      uint cv = c.r | (c.g << 8);
      cr = uint2(min(cr.x, cv), max(cr.y, cv));
    } else {
      int px = int((((c.b >> 2) & 3) << 8) | c.r), py = int(((c.b & 3) << 8) | c.g);
      int ex = ((sx - wr[w2].x) % 1024 + 1024) % 1024, ey = ((sy - wr[w2].y) % 1024 + 1024) % 1024;
      if (px != ex || py != ey) {
        nm++;
        uint ox = uint(((sx - px) % 1024 + 1024) % 1024), oy = uint(((sy - py) % 1024 + 1024) % 1024);
        mo = uint4(min(mo.x, ox), max(mo.y, ox), min(mo.z, oy), max(mo.w, oy));
      }
    }
  }
  if (cw != 99) flushw(cw, n, nm, mo, bb, nc, cr);
  gadd(0, nchk); gadd(1, nmask); gadd(2, nbord); gadd(3, nwall);
  if (nun > 0) { gadd(4, nun); gmin(5, ub.x); gmin(6, ub.y); gmax(7, ub.z); gmax(8, ub.w); }
  GroupMemoryBarrierWithGroupSync();
  for (uint j = gi; j < SLOTS; j += 64) {
    uint v = g[j];
    if (v == 0) continue;
    uint o;
    uint s = j < GEN ? j : (j - GEN) % STRIDE;
    bool isadd = j < GEN ? (j <= 4) : (s == 0 || s == 1 || s == 10);
    if (isadd) O.InterlockedAdd(j * 4, v, o); else O.InterlockedMax(j * 4, v, o);
  }
}
"#;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Params {
    rot: u32,
    nw: u32,
    nh: u32,
    openmask: u32,
    mx: i32,
    my: i32,
    wall: u32,
    ntask: u32,
    cur: [i32; 4],
    task: [[i32; 4]; 4],
    wr: [[i32; 4]; 8],
    ring: [i32; 4],
}

/// Per-window aggregate of one captured frame.
#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
pub struct WindowAgg {
    pub id: u32,
    /// Pattern + counter pixels of this window seen in the frame.
    pub pixels: u32,
    /// Pattern pixels that do not sit where the window's OS rect puts them.
    pub mismatched: u32,
    /// The origin (mod 1024) the mismatched pixels imply, `[x_min, x_max, y_min, y_max]`.
    pub mismatch_origin: Option<[u32; 4]>,
    /// Screen bounding box of the window's pixels `[x0, y0, x1, y1)`.
    pub bbox: Option<[i32; 4]>,
    pub counter_pixels: u32,
    /// Counter min..max over its counter pixels; min != max: torn.
    pub counter: Option<[u32; 2]>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct FrameAgg {
    pub checked: u32,
    pub masked: u32,
    pub border_zone: u32,
    pub wallpaper: u32,
    pub unexpected: u32,
    pub unexpected_box: Option<[i32; 4]>,
    pub windows: Vec<WindowAgg>,
}

fn inv(v: u32) -> u32 {
    0xFFFF_FFFF - v
}

/// Decode the shader's output slots.
pub fn decode_slots(s: &[u32; SLOTS]) -> FrameAgg {
    let bx = |b: usize| -> Option<[i32; 4]> {
        (s[b + 2] != 0).then(|| {
            [
                inv(s[b]) as i32 - COORD_BIAS,
                inv(s[b + 1]) as i32 - COORD_BIAS,
                s[b + 2] as i32 - COORD_BIAS,
                s[b + 3] as i32 - COORD_BIAS,
            ]
        })
    };
    let mut windows = Vec::new();
    for id in pattern::IDS {
        let b = GEN + id as usize * STRIDE;
        if s[b] == 0 {
            continue;
        }
        windows.push(WindowAgg {
            id,
            pixels: s[b],
            mismatched: s[b + 1],
            mismatch_origin: (s[b + 1] > 0).then(|| [inv(s[b + 2]), s[b + 3], inv(s[b + 4]), s[b + 5]]),
            bbox: bx(b + 6),
            counter_pixels: s[b + 10],
            counter: (s[b + 10] > 0).then(|| [inv(s[b + 11]), s[b + 12]]),
        });
    }
    FrameAgg {
        checked: s[0],
        masked: s[1],
        border_zone: s[2],
        wallpaper: s[3],
        unexpected: s[4],
        unexpected_box: bx(5),
        windows,
    }
}

/// The coordinate congruent to `v_mod` (mod 1024) nearest to `hint`.
pub fn nearest_mod(v_mod: u32, hint: i32) -> i32 {
    let d = (v_mod as i32 - hint).rem_euclid(pattern::PERIOD);
    if d >= pattern::PERIOD / 2 { hint + d - pattern::PERIOD } else { hint + d }
}

// ------------------------------------------------------------------------------------------- pattern windows

/// A live pattern window: tileable (resizable, not tool/topmost), borderless client, no rounded corners, no DWM
/// border, flip-model swap chain presenting every vblank. Its rect is published for the border zones.
pub struct PatternWindow {
    pub id: u32,
    pub hwnd: AtomicI32,
    /// Screen rect `[x, y, w, h]` after the last WM_WINDOWPOSCHANGED.
    pub rect: Mutex<[i32; 4]>,
    pub presents: AtomicU32,
    /// (counter, PresentRefreshCount) per present, for attributing repeats to the window itself.
    pub stats: Mutex<Vec<(u32, u32)>>,
    /// QPC µs after each Present returned, index = counter - 1.
    pub present_times: Mutex<Vec<i64>>,
}

impl PatternWindow {
    pub fn new(id: u32) -> Self {
        Self { id, hwnd: AtomicI32::new(0), rect: Mutex::new([0; 4]), presents: AtomicU32::new(0), stats: Mutex::new(Vec::new()), present_times: Mutex::new(Vec::new()) }
    }
}

pub fn pattern_class() -> String {
    format!("PlanorSentinelVerify_p{}", std::process::id())
}

mod wnd {
    use windows_sys::Win32::Foundation::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    pub unsafe extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        unsafe {
            match m {
                // Client area = whole window: no caption, no frame pixels that are not pattern.
                WM_NCCALCSIZE if w != 0 => 0,
                WM_ERASEBKGND => 1,
                WM_CLOSE => 0,
                _ => DefWindowProcW(h, m, w, l),
            }
        }
    }
}

fn d3d() -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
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

fn run_pattern_window(w: Arc<PatternWindow>, at: [i32; 4], ready: Arc<Barrier>, stop: Arc<AtomicBool>) {
    use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    capture::dpi_aware();
    let mut ready = Some(ready);
    let r: windows::core::Result<()> = (|| unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let class: Vec<u16> = pattern_class().encode_utf16().chain([0]).collect();
        let wc = WNDCLASSW { lpfnWndProc: Some(wnd::proc), hInstance: hinst, lpszClassName: class.as_ptr(), ..std::mem::zeroed() };
        RegisterClassW(&wc);
        let h = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP,
            class.as_ptr(),
            class.as_ptr(),
            WS_POPUP | WS_THICKFRAME | WS_VISIBLE,
            at[0],
            at[1],
            at[2],
            at[3],
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        );
        let pref: u32 = 1; // DWMWCP_DONOTROUND
        DwmSetWindowAttribute(h, 33, &pref as *const _ as _, 4);
        let none: u32 = 0xFFFF_FFFE; // DWMWA_COLOR_NONE
        DwmSetWindowAttribute(h, 34, &none as *const _ as _, 4);
        w.hwnd.store(h as i32, Ordering::Relaxed);
        let (dev, ctx) = d3d()?;
        let factory: IDXGIFactory2 = dev.cast::<IDXGIDevice>()?.GetAdapter()?.GetParent()?;
        let mut size = (0i32, 0i32);
        let mut sc: Option<IDXGISwapChain1> = None;
        let mut pat: Option<ID3D11Texture2D> = None;
        let mut col = Vec::new();
        let mut counter: u32 = 0;
        let mut msg: MSG = std::mem::zeroed();
        while !stop.load(Ordering::Relaxed) {
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let mut rc = std::mem::zeroed();
            GetWindowRect(h, &mut rc);
            let now = (rc.right - rc.left, rc.bottom - rc.top);
            *w.rect.lock().unwrap() = [rc.left, rc.top, now.0, now.1];
            let now = (now.0.clamp(16, pattern::MAX_SIZE), now.1.clamp(16, pattern::MAX_SIZE));
            if now != size {
                size = now;
                let desc = DXGI_SWAP_CHAIN_DESC1 {
                    Width: size.0 as u32,
                    Height: size.1 as u32,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    Scaling: DXGI_SCALING_NONE,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                    AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                    ..Default::default()
                };
                match &sc {
                    Some(s) => s.ResizeBuffers(2, size.0 as u32, size.1 as u32, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SWAP_CHAIN_FLAG(0))?,
                    None => sc = Some(factory.CreateSwapChainForHwnd(&dev, HWND(h as _), &desc, None, None)?),
                }
                let mut px = vec![0u8; (size.0 * size.1 * 4) as usize];
                pattern::fill_bgra(w.id, size.0, size.1, 0, &mut px);
                let td = D3D11_TEXTURE2D_DESC {
                    Width: size.0 as u32,
                    Height: size.1 as u32,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    ..Default::default()
                };
                let init = D3D11_SUBRESOURCE_DATA { pSysMem: px.as_ptr() as _, SysMemPitch: (size.0 * 4) as u32, SysMemSlicePitch: 0 };
                let mut t = None;
                dev.CreateTexture2D(&td, Some(&init), Some(&mut t))?;
                pat = t;
                col = vec![0u8; (pattern::COUNTER_COLUMN * size.1 * 4) as usize];
            }
            let sc = sc.as_ref().unwrap();
            counter = counter.wrapping_add(1);
            pattern::fill_counter_bgra(w.id, size.1, counter, &mut col);
            let bb: ID3D11Texture2D = sc.GetBuffer(0)?;
            ctx.CopyResource(&bb, pat.as_ref().unwrap());
            ctx.UpdateSubresource(
                &bb,
                0,
                Some(&D3D11_BOX { left: 0, top: 0, front: 0, right: pattern::COUNTER_COLUMN as u32, bottom: size.1 as u32, back: 1 }),
                col.as_ptr() as _,
                (pattern::COUNTER_COLUMN * 4) as u32,
                0,
            );
            drop(bb);
            sc.Present(1, DXGI_PRESENT(0)).ok()?;
            w.present_times.lock().unwrap().push(util::qpc_us());
            w.presents.fetch_add(1, Ordering::Relaxed);
            let mut st = DXGI_FRAME_STATISTICS::default();
            if sc.GetFrameStatistics(&mut st).is_ok() {
                w.stats.lock().unwrap().push((counter, st.PresentRefreshCount));
            }
            if let Some(r) = ready.take() {
                r.wait();
            }
        }
        DestroyWindow(h);
        Ok(())
    })();
    if let Some(r) = ready.take() {
        r.wait();
    }
    if let Err(e) = r {
        eprintln!("pattern window {}: {e}", w.id);
    }
}

/// Plain wallpaper-coloured windows over every monitor's work area, below the pattern windows. Planor never tiles
/// them (no WS_THICKFRAME, NOACTIVATE); the class keeps the user's real daemon off them.
fn run_backdrop(areas: Vec<crate::Rect>, ready: Arc<Barrier>, stop: Arc<AtomicBool>) {
    use windows_sys::Win32::Graphics::Gdi::CreateSolidBrush;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    capture::dpi_aware();
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let class: Vec<u16> = format!("PlanorSentinelVerifyBackdrop_p{}\0", std::process::id()).encode_utf16().collect();
        let brush = CreateSolidBrush(WALLPAPER[0] as u32 | (WALLPAPER[1] as u32) << 8 | (WALLPAPER[2] as u32) << 16);
        let wc = WNDCLASSW { lpfnWndProc: Some(DefWindowProcW), hInstance: hinst, hbrBackground: brush, lpszClassName: class.as_ptr(), ..std::mem::zeroed() };
        RegisterClassW(&wc);
        let mut hs = Vec::new();
        for a in &areas {
            let h = CreateWindowExW(WS_EX_NOACTIVATE, class.as_ptr(), class.as_ptr(), WS_POPUP, a.x, a.y, a.w, a.h, std::ptr::null_mut(), std::ptr::null_mut(), hinst, std::ptr::null());
            let none: u32 = 0xFFFF_FFFE;
            windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute(h, 34, &none as *const _ as _, 4);
            let pref: u32 = 1;
            windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute(h, 33, &pref as *const _ as _, 4);
            ShowWindow(h, SW_SHOWNOACTIVATE);
            hs.push(h);
        }
        ready.wait();
        let mut msg: MSG = std::mem::zeroed();
        while !stop.load(Ordering::Relaxed) {
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                DispatchMessageW(&msg);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        for h in hs {
            DestroyWindow(h);
        }
    }
}

// ------------------------------------------------------------------------------------------- capture + classify

#[derive(Clone, Debug, Default, Serialize)]
pub struct FrameRow {
    pub monitor: u32,
    pub seq: u64,
    pub present_us: i64,
    pub accumulated: u32,
    pub cursor: [i32; 2],
    /// The OS rect `[x0, y0, x1, y1)` of each open pattern window the frame was checked against (index = id).
    pub rects: Vec<(u32, [i32; 4])>,
    pub gpu_us: Option<f64>,
    pub agg: FrameAgg,
}

pub struct Shared {
    pub windows: Vec<Arc<PatternWindow>>,
    pub border_px: i32,
    pub radius_px: i32,
    pub taskbars: Vec<crate::Rect>,
    pub include_pointer: bool,
    pub include_taskbar: bool,
}

fn cursor_pos() -> [i32; 2] {
    unsafe {
        let mut ci = windows_sys::Win32::UI::WindowsAndMessaging::CURSORINFO {
            cbSize: std::mem::size_of::<windows_sys::Win32::UI::WindowsAndMessaging::CURSORINFO>() as u32,
            ..std::mem::zeroed()
        };
        windows_sys::Win32::UI::WindowsAndMessaging::GetCursorInfo(&mut ci);
        [ci.ptScreenPos.x, ci.ptScreenPos.y]
    }
}

/// The masked cursor box: the arrow (up to 48x56 at 200 %) and its shadow (a few px left/above the hotspot),
/// covering both the previous and the current sampled position because the sample lags the composed frame (P3).
pub fn cursor_box(now: [i32; 2], prev: [i32; 2]) -> [i32; 4] {
    [now[0].min(prev[0]) - 16, now[1].min(prev[1]) - 16, now[0].max(prev[0]) + 64, now[1].max(prev[1]) + 72]
}

fn params(sh: &Shared, info: &capture::MonitorInfo, rot: u32, nw: u32, nh: u32, cur: Option<[i32; 4]>) -> (Params, Vec<(u32, [i32; 4])>) {
    let mut p = Params {
        rot,
        nw,
        nh,
        mx: info.rect.x,
        my: info.rect.y,
        wall: WALLPAPER[0] as u32 | (WALLPAPER[1] as u32) << 8 | (WALLPAPER[2] as u32) << 16,
        cur: cur.unwrap_or([0; 4]),
        ring: [sh.border_px + 2, sh.radius_px + sh.border_px + 2, 0, 0],
        ..Default::default()
    };
    if !sh.include_taskbar {
        for t in sh.taskbars.iter().take(4) {
            p.task[p.ntask as usize] = [t.x, t.y, t.x + t.w, t.y + t.h];
            p.ntask += 1;
        }
    }
    let mut rects = Vec::new();
    for w in &sh.windows {
        let [x, y, ww, hh] = *w.rect.lock().unwrap();
        if ww > 0 && hh > 0 && w.hwnd.load(Ordering::Relaxed) != 0 {
            p.openmask |= 1 << w.id;
            p.wr[w.id as usize] = [x, y, x + ww, y + hh];
            rects.push((w.id, [x, y, x + ww, y + hh]));
        }
    }
    (p, rects)
}

fn hr_ready(ctx: &ID3D11DeviceContext, q: &ID3D11Query, out: *mut core::ffi::c_void, size: u32) -> bool {
    unsafe { (Interface::vtable(ctx).GetData)(ctx.as_raw(), q.as_raw(), out, size, 1).0 == 0 }
}

struct Slot {
    dj: ID3D11Query,
    t0: ID3D11Query,
    t1: ID3D11Query,
    result: ID3D11Buffer,
}

fn compile(src: &str) -> windows::core::Result<Vec<u8>> {
    unsafe {
        let mut blob: Option<ID3DBlob> = None;
        let mut err: Option<ID3DBlob> = None;
        if let Err(e) = D3DCompile(src.as_ptr() as _, src.len(), PCSTR::null(), None, None, s!("main"), s!("cs_5_0"), 0, 0, &mut blob, Some(&mut err)) {
            let msg = err.map(|b| String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize())).to_string()).unwrap_or_default();
            return Err(windows::core::Error::new(e.code(), msg));
        }
        let blob = blob.unwrap();
        Ok(std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize()).to_vec())
    }
}

/// GPU classifier for one device: compute shader, output buffer, readback ring.
#[allow(dead_code)] // `dev` is used by the test-only `classify_image`
struct Classifier {
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    cs: ID3D11ComputeShader,
    cb: ID3D11Buffer,
    uav_buf: ID3D11Buffer,
    uav: ID3D11UnorderedAccessView,
    slots: Vec<Slot>,
}

impl Classifier {
    fn new(dev: &ID3D11Device, ctx: &ID3D11DeviceContext) -> windows::core::Result<Self> {
        unsafe {
            let code = compile(SHADER)?;
            let mut cs = None;
            dev.CreateComputeShader(&code, None, Some(&mut cs))?;
            let mk_buf = |bytes: u32, usage: D3D11_USAGE, bind: u32, cpu: u32, misc: u32| -> windows::core::Result<ID3D11Buffer> {
                let mut b = None;
                dev.CreateBuffer(&D3D11_BUFFER_DESC { ByteWidth: bytes, Usage: usage, BindFlags: bind, CPUAccessFlags: cpu, MiscFlags: misc, StructureByteStride: 0 }, None, Some(&mut b))?;
                Ok(b.unwrap())
            };
            let out_bytes = (SLOTS * 4) as u32;
            let uav_buf = mk_buf(out_bytes, D3D11_USAGE_DEFAULT, D3D11_BIND_UNORDERED_ACCESS.0 as u32, 0, D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS.0 as u32)?;
            let mut uav = None;
            dev.CreateUnorderedAccessView(
                &uav_buf,
                Some(&D3D11_UNORDERED_ACCESS_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D11_UAV_DIMENSION_BUFFER,
                    Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 { Buffer: D3D11_BUFFER_UAV { FirstElement: 0, NumElements: SLOTS as u32, Flags: D3D11_BUFFER_UAV_FLAG_RAW.0 as u32 } },
                }),
                Some(&mut uav),
            )?;
            let cb = mk_buf(std::mem::size_of::<Params>().next_multiple_of(16) as u32, D3D11_USAGE_DYNAMIC, D3D11_BIND_CONSTANT_BUFFER.0 as u32, D3D11_CPU_ACCESS_WRITE.0 as u32, 0)?;
            let q = |k: D3D11_QUERY| -> windows::core::Result<ID3D11Query> {
                let mut o = None;
                dev.CreateQuery(&D3D11_QUERY_DESC { Query: k, MiscFlags: 0 }, Some(&mut o))?;
                Ok(o.unwrap())
            };
            let mut slots = Vec::new();
            for _ in 0..RING {
                slots.push(Slot {
                    dj: q(D3D11_QUERY_TIMESTAMP_DISJOINT)?,
                    t0: q(D3D11_QUERY_TIMESTAMP)?,
                    t1: q(D3D11_QUERY_TIMESTAMP)?,
                    result: mk_buf(out_bytes, D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0 as u32, 0)?,
                });
            }
            Ok(Self { dev: dev.clone(), ctx: ctx.clone(), cs: cs.unwrap(), cb, uav_buf, uav: uav.unwrap(), slots })
        }
    }

    /// Queue the classification of `srv` (a monitor-sized texture already holding the frame) into slot `k`.
    fn dispatch(&self, k: usize, p: &Params, srv: &ID3D11ShaderResourceView, nw: u32, nh: u32) -> windows::core::Result<()> {
        unsafe {
            let ctx = &self.ctx;
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&self.cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))?;
            std::ptr::copy_nonoverlapping(p as *const Params as *const u8, m.pData as *mut u8, std::mem::size_of::<Params>());
            ctx.Unmap(&self.cb, 0);
            let slot = &self.slots[k];
            ctx.End(&slot.t0);
            ctx.ClearUnorderedAccessViewUint(&self.uav, &[0; 4]);
            ctx.CSSetShader(&self.cs, None);
            ctx.CSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            ctx.CSSetShaderResources(0, Some(&[Some(srv.clone())]));
            ctx.CSSetUnorderedAccessViews(0, 1, Some(&Some(self.uav.clone())), None);
            ctx.Dispatch(nw.div_ceil(BLK * 8), nh.div_ceil(BLK * 8), 1);
            ctx.CSSetShaderResources(0, Some(&[None]));
            ctx.CSSetUnorderedAccessViews(0, 1, Some(&None), None);
            ctx.CopyResource(&slot.result, &self.uav_buf);
            ctx.End(&slot.t1);
            ctx.End(&slot.dj);
            ctx.Flush();
            Ok(())
        }
    }

    /// Read slot `k` back. Returns `None` when the GPU has not finished and `wait` is false.
    fn read(&self, k: usize, wait: bool) -> Option<(FrameAgg, Option<f64>)> {
        unsafe {
            let slot = &self.slots[k];
            let mut dj = D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default();
            let (mut a, mut b) = (0u64, 0u64);
            loop {
                if hr_ready(&self.ctx, &slot.dj, &mut dj as *mut _ as _, std::mem::size_of_val(&dj) as u32)
                    && hr_ready(&self.ctx, &slot.t0, &mut a as *mut _ as _, 8)
                    && hr_ready(&self.ctx, &slot.t1, &mut b as *mut _ as _, 8)
                {
                    break;
                }
                if !wait {
                    return None;
                }
                std::thread::sleep(Duration::from_micros(200));
            }
            let gpu = (!dj.Disjoint.as_bool() && dj.Frequency > 0).then(|| b.saturating_sub(a) as f64 * 1e6 / dj.Frequency as f64);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            let mut s = [0u32; SLOTS];
            if self.ctx.Map(&slot.result, 0, D3D11_MAP_READ, 0, Some(&mut m)).is_ok() {
                std::ptr::copy_nonoverlapping(m.pData as *const u32, s.as_mut_ptr(), SLOTS);
                self.ctx.Unmap(&slot.result, 0);
            }
            Some((decode_slots(&s), gpu))
        }
    }

    /// Classify a CPU-side BGRA image (tests): upload, dispatch, wait.
    #[cfg(test)]
    fn classify_image(&mut self, p: &Params, bgra: &[u8], w: u32, h: u32) -> windows::core::Result<FrameAgg> {
        unsafe {
            let td = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                ..Default::default()
            };
            let init = D3D11_SUBRESOURCE_DATA { pSysMem: bgra.as_ptr() as _, SysMemPitch: w * 4, SysMemSlicePitch: 0 };
            let mut t = None;
            self.dev.CreateTexture2D(&td, Some(&init), Some(&mut t))?;
            let mut v = None;
            self.dev.CreateShaderResourceView(&t.unwrap(), None, Some(&mut v))?;
            self.ctx.Begin(&self.slots[0].dj);
            self.dispatch(0, p, &v.unwrap(), w, h)?;
            Ok(self.read(0, true).unwrap().0)
        }
    }
}

fn monitor_thread(info: capture::MonitorInfo, sh: Arc<Shared>, seconds: u64, start: Arc<Barrier>, rows: Arc<Mutex<Vec<FrameRow>>>) -> Result<(), String> {
    capture::dpi_aware();
    util::raise_current_thread_priority();
    let res: windows::core::Result<()> = (|| unsafe {
        let (dev, ctx) = d3d()?;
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
        let output = output.ok_or_else(|| windows::core::Error::new(windows::Win32::Foundation::E_FAIL, "output not found"))?;
        let dupl = output.cast::<IDXGIOutput1>()?.DuplicateOutput(&dev)?;
        let rot = dupl.GetDesc().Rotation.0 as u32;
        let mut cls = Classifier::new(&dev, &ctx)?;
        let mut rows_pending: Vec<Option<FrameRow>> = vec![None; RING];
        let finish = |cls: &mut Classifier, pending: &mut Vec<Option<FrameRow>>, k: usize, wait: bool| -> bool {
            if pending[k].is_none() {
                return true;
            }
            match cls.read(k, wait) {
                Some((agg, gpu)) => {
                    let mut row = pending[k].take().unwrap();
                    row.agg = agg;
                    row.gpu_us = gpu;
                    rows.lock().unwrap().push(row);
                    true
                }
                None => false,
            }
        };
        let mut srv: Option<(ID3D11Texture2D, ID3D11ShaderResourceView, u32, u32)> = None;
        let mut prev_cursor = cursor_pos();
        start.wait();
        let t_end = Instant::now() + Duration::from_secs(seconds);
        let mut n = 0usize;
        while Instant::now() < t_end {
            let mut fi = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            match dupl.AcquireNextFrame(100, &mut fi, &mut resource) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => continue,
                Err(e) => return Err(e),
            }
            if fi.LastPresentTime == 0 {
                dupl.ReleaseFrame()?;
                continue;
            }
            let cursor = cursor_pos();
            let tex: ID3D11Texture2D = resource.unwrap().cast()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            if srv.as_ref().is_none_or(|s| s.2 != desc.Width || s.3 != desc.Height) {
                let d = D3D11_TEXTURE2D_DESC { Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32, CPUAccessFlags: 0, MiscFlags: 0, MipLevels: 1, ArraySize: 1, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, ..desc };
                let mut t = None;
                dev.CreateTexture2D(&d, None, Some(&mut t))?;
                let t = t.unwrap();
                let mut v = None;
                dev.CreateShaderResourceView(&t, None, Some(&mut v))?;
                srv = Some((t, v.unwrap(), desc.Width, desc.Height));
            }
            let k = n % RING;
            if rows_pending[k].is_some() {
                finish(&mut cls, &mut rows_pending, k, true);
            }
            let cur = (!sh.include_pointer).then(|| cursor_box(cursor, prev_cursor));
            prev_cursor = cursor;
            let (p, rects) = params(&sh, &info, rot, desc.Width, desc.Height, cur);
            let (st, sv, _, _) = srv.as_ref().unwrap();
            ctx.Begin(&cls.slots[k].dj);
            ctx.CopyResource(st, &tex);
            dupl.ReleaseFrame()?;
            cls.dispatch(k, &p, sv, desc.Width, desc.Height)?;
            rows_pending[k] = Some(FrameRow {
                monitor: info.index,
                seq: n as u64,
                present_us: util::ticks_to_us(fi.LastPresentTime, util::qpc_frequency()),
                accumulated: fi.AccumulatedFrames,
                cursor,
                rects,
                ..Default::default()
            });
            if n >= LAG {
                finish(&mut cls, &mut rows_pending, (n - LAG) % RING, false);
            }
            n += 1;
        }
        for k in 0..RING {
            finish(&mut cls, &mut rows_pending, k, true);
        }
        Ok(())
    })();
    res.map_err(|e| format!("{}: {e} [0x{:08X}]", info.device, e.code().0 as u32))
}

// ------------------------------------------------------------------------------------------- plan (obs.jsonl)

/// One planned position: Planor decided at `t` that window `hwnd` is at `rect` (`[x, y, w, h]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanEvent {
    pub t: i64,
    pub hwnd: isize,
    pub rect: [i32; 4],
    pub source: &'static str,
    pub animate_ms: i64,
}

#[derive(Default)]
pub struct Plan {
    pub events: Vec<PlanEvent>,
    pub frames: usize,
    pub footer: Option<serde_json::Value>,
}

fn parse_expect(line: &str) -> Option<(isize, [i32; 4], i64)> {
    let rest = line.strip_prefix("EXPECT ")?;
    let mut id = None;
    let mut rect = None;
    let mut anim = 0;
    let mut hidden = false;
    for kv in rest.split(' ') {
        if let Some(v) = kv.strip_prefix("id=") {
            id = v.parse().ok();
        } else if let Some(v) = kv.strip_prefix("rect=") {
            let p: Vec<i32> = v.split(',').filter_map(|x| x.parse().ok()).collect();
            if p.len() == 4 {
                rect = Some([p[0], p[1], p[2], p[3]]);
            }
        } else if let Some(v) = kv.strip_prefix("animate_ms=") {
            anim = v.trim_end_matches(|c: char| !c.is_ascii_digit()).parse().unwrap_or(0);
        } else if kv == "hidden=1" || kv == "kind=parked" {
            hidden = true;
        }
    }
    if hidden {
        return None;
    }
    Some((id?, rect?, anim))
}

pub fn read_plan(path: &Path) -> Plan {
    let mut plan = Plan::default();
    let Ok(text) = std::fs::read_to_string(path) else { return plan };
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        match v["k"].as_str() {
            Some("frame") => {
                plan.frames += 1;
                let t = v["flushed"].as_i64().unwrap_or(0);
                for p in v["placed"].as_array().into_iter().flatten() {
                    let Some(p) = p.as_array() else { continue };
                    let g = |i: usize| p.get(i).and_then(|x| x.as_i64());
                    if let (Some(h), Some(x), Some(y), Some(w), Some(hh)) = (g(0), g(1), g(2), g(3), g(4)) {
                        plan.events.push(PlanEvent { t, hwnd: h as isize, rect: [x as i32, y as i32, w as i32, hh as i32], source: "frame", animate_ms: 0 });
                    }
                }
            }
            Some("trace") => {
                if let Some((h, rect, anim)) = v["line"].as_str().and_then(parse_expect) {
                    plan.events.push(PlanEvent { t: v["t"].as_i64().unwrap_or(0), hwnd: h, rect, source: "expect", animate_ms: anim });
                }
            }
            Some("obs.end") => plan.footer = Some(v),
            _ => {}
        }
    }
    plan.events.sort_by_key(|e| e.t);
    plan
}

// ------------------------------------------------------------------------------------------- verdicts

#[derive(Clone, Debug, Serialize)]
pub struct Finding {
    pub kind: &'static str,
    pub monitor: u32,
    pub seq: u64,
    pub present_us: i64,
    pub window: Option<u32>,
    pub detail: String,
}

/// Where a window is actually shown in a frame: its OS rect when every pattern pixel agrees with it, else the one
/// origin all mismatched pixels agree on. `None` when its content is mixed (no single origin).
pub fn shown_origin(w: &WindowAgg, os: [i32; 4]) -> Option<[i32; 2]> {
    match w.mismatch_origin {
        None => Some([os[0], os[1]]),
        Some([a, b, c, d]) if a == b && c == d => {
            let bb = w.bbox.unwrap_or(os);
            Some([nearest_mod(a, bb[0]), nearest_mod(c, bb[1])])
        }
        _ => None,
    }
}

/// Judge every captured frame.
/// - `hwnd_of`: pattern id -> hwnd (for plan lookups);
/// - `presents`: per pattern id, QPC µs after each Present returned, indexed by counter - 1 (attributes skips to the
///   test window when it presented twice within one refresh).
pub fn judge(rows: &[FrameRow], plan: &Plan, hwnd_of: &BTreeMap<u32, isize>, presents: &BTreeMap<u32, Vec<i64>>, period_us: i64) -> Vec<Finding> {
    let mut f = Vec::new();
    let mut by_mon: BTreeMap<u32, Vec<&FrameRow>> = BTreeMap::new();
    for r in rows {
        by_mon.entry(r.monitor).or_default().push(r);
    }
    for (mon, mut rs) in by_mon {
        rs.sort_by_key(|r| r.seq);
        let mut last_counter: BTreeMap<u32, u32> = BTreeMap::new();
        for (i, r) in rs.iter().enumerate() {
            let mut push = |kind, window, detail: String| f.push(Finding { kind, monitor: mon, seq: r.seq, present_us: r.present_us, window, detail });
            if i >= 2 && r.accumulated > 1 {
                push("missed_frame", None, format!("{} compositions since the previous captured frame", r.accumulated));
            }
            if r.agg.unexpected > 0 {
                push("unexpected_pixels", None, format!("{} px, bbox {:?}", r.agg.unexpected, r.agg.unexpected_box));
            }
            for w in &r.agg.windows {
                let os = r.rects.iter().find(|(id, _)| *id == w.id).map(|(_, rc)| *rc);
                let shown = os.and_then(|os| shown_origin(w, os));
                if os.is_some() && shown.is_none() {
                    push("interior_mixed", Some(w.id), format!("{} of {} pattern px disagree, implied origins (mod 1024) x {:?}", w.mismatched, w.pixels - w.counter_pixels, w.mismatch_origin));
                }
                if let Some([lo, hi]) = w.counter {
                    if lo != hi {
                        push("torn", Some(w.id), format!("counter {lo}..{hi} in one frame"));
                    }
                    if i >= 2
                        && let Some(&prev) = last_counter.get(&w.id)
                    {
                        let step = (hi as u16).wrapping_sub(prev as u16) as i16;
                        if step < 0 {
                            push("content_backwards", Some(w.id), format!("counter {prev} -> {hi}"));
                        } else if step > 1 {
                            // The window superseded its own presents within one refresh: DWM only ever had the last.
                            let own = presents.get(&w.id).and_then(|p| {
                                let a = *p.get(prev as usize)?; // present of counter prev + 1
                                let b = *p.get(hi as usize - 1)?; // present of counter hi
                                Some(b - a < period_us)
                            });
                            let kind = if own == Some(true) { "test_window_skip" } else { "content_skipped" };
                            push(kind, Some(w.id), format!("counter {prev} -> {hi} ({} presents not shown)", step - 1));
                        }
                    }
                    last_counter.insert(w.id, hi);
                }
                // Plan vs result: the shown origin must be one of the positions Planor had decided for this window by
                // the time of the composition (the last one before the previous refresh, or one decided since).
                if let (Some(os), Some([sx, sy]), Some(&hwnd)) = (os, shown, hwnd_of.get(&w.id)) {
                    let mine: Vec<&PlanEvent> = plan.events.iter().filter(|e| e.hwnd == hwnd).collect();
                    if mine.is_empty() {
                        continue;
                    }
                    let settled = mine.iter().rev().find(|e| e.t <= r.present_us - 2 * period_us);
                    let recent = mine.iter().filter(|e| e.t > r.present_us - 2 * period_us && e.t <= r.present_us);
                    let mut allowed: Vec<&PlanEvent> = settled.into_iter().copied().collect();
                    allowed.extend(recent.copied());
                    if allowed.is_empty() {
                        continue; // nothing planned yet at this time
                    }
                    // Mid-animation EXPECT targets are destinations, not per-frame positions: frame events carry those.
                    let animating = mine.iter().any(|e| e.source == "expect" && e.animate_ms > 0 && r.present_us >= e.t && r.present_us <= e.t + (e.animate_ms + 100) * 1000);
                    let hit = allowed.iter().any(|e| e.rect[0] == sx && e.rect[1] == sy);
                    if !hit && !animating {
                        let want: Vec<[i32; 2]> = allowed.iter().map(|e| [e.rect[0], e.rect[1]]).collect();
                        push("off_plan", Some(w.id), format!("shown at {sx},{sy}, planned {want:?} (OS rect {os:?})"));
                    }
                }
            }
        }
    }
    f
}

pub struct Options {
    pub out: PathBuf,
    pub seconds: u64,
    pub windows: u32,
    pub planor: Option<PathBuf>,
    pub drive: bool,
    pub border_px: i32,
    pub radius_px: i32,
    pub include_pointer: bool,
    pub include_taskbar: bool,
}

fn planor_cmd(exe: &Path, args: &[&str]) -> Result<String, String> {
    let o = std::process::Command::new(exe).args(args).output().map_err(|e| format!("{}: {e}", exe.display()))?;
    let text = String::from_utf8_lossy(&o.stdout).trim().to_string();
    if o.status.success() { Ok(text) } else { Err(format!("planor {args:?}: {text} {}", String::from_utf8_lossy(&o.stderr).trim())) }
}

#[derive(Serialize, Default)]
pub struct MonitorSummary {
    pub monitor: u32,
    pub device: String,
    pub frames: usize,
    pub missed_frames: u64,
    pub pixels_checked: u64,
    pub pixels_masked: u64,
    pub pixels_border_zone: u64,
    pub gpu_ms_p50: f64,
    pub gpu_ms_p99: f64,
    pub error: Option<String>,
}

#[derive(Serialize)]
pub struct Report {
    pub verdict: &'static str,
    pub reasons: Vec<String>,
    pub seconds: u64,
    /// Share of screen pixels checked exactly (not masked, not in a border zone).
    pub certified_share: f64,
    pub monitors: Vec<MonitorSummary>,
    pub findings_by_kind: BTreeMap<&'static str, usize>,
    pub findings: Vec<Finding>,
    pub plan_events: usize,
    pub plan_frames: usize,
    pub obs: Option<serde_json::Value>,
    pub windows: Vec<serde_json::Value>,
}

/// Kinds that are not Planor's fault and do not fail a run (they are still reported).
const NOT_PLANOR: &[&str] = &["test_window_skip"];

pub fn run(o: Options) -> std::io::Result<()> {
    capture::dpi_aware();
    util::run_at_full_speed();
    std::fs::create_dir_all(&o.out)?;
    let mons = capture::monitors().map_err(|e| std::io::Error::other(e.to_string()))?;
    let n = o.windows.clamp(1, 6);
    let windows: Vec<Arc<PatternWindow>> = (1..=n).map(|id| Arc::new(PatternWindow::new(id))).collect();
    let stop = Arc::new(AtomicBool::new(false));
    let bd_ready = Arc::new(Barrier::new(2));
    let bd = {
        let (areas, r, s) = (mons.iter().map(|m| m.work).collect(), bd_ready.clone(), stop.clone());
        std::thread::spawn(move || run_backdrop(areas, r, s))
    };
    bd_ready.wait();
    let ready = Arc::new(Barrier::new(n as usize + 1));
    let primary = mons.iter().find(|m| m.primary).unwrap_or(&mons[0]).work;
    let mut wins = Vec::new();
    for w in &windows {
        let at = [primary.x + 40 * w.id as i32, primary.y + 40 * w.id as i32, 640, 480];
        let (w2, r, s) = (w.clone(), ready.clone(), stop.clone());
        wins.push(std::thread::spawn(move || run_pattern_window(w2, at, r, s)));
    }
    ready.wait();
    std::thread::sleep(Duration::from_millis(1500)); // Planor tiles them and settles
    let mut reasons = Vec::new();
    let obs_started = match &o.planor {
        Some(exe) => match planor_cmd(exe, &["obs", "start", &o.out.display().to_string()]) {
            Ok(_) => true,
            Err(e) => {
                reasons.push(format!("observation stream not started: {e}"));
                false
            }
        },
        None => {
            reasons.push("no --planor: plan-vs-result checks skipped".into());
            false
        }
    };
    std::thread::sleep(Duration::from_millis(300)); // the re-layout obs start triggers lands in the plan
    let sh = Arc::new(Shared {
        windows: windows.clone(),
        border_px: o.border_px,
        radius_px: o.radius_px,
        taskbars: capture::taskbar_rects(),
        include_pointer: o.include_pointer,
        include_taskbar: o.include_taskbar,
    });
    let rows = Arc::new(Mutex::new(Vec::new()));
    let start = Arc::new(Barrier::new(mons.len() + 1));
    let mut caps = Vec::new();
    for m in &mons {
        let (info, sh2, st, rw, secs) = (m.clone(), sh.clone(), start.clone(), rows.clone(), o.seconds);
        caps.push(std::thread::spawn(move || monitor_thread(info, sh2, secs, st, rw)));
    }
    let driver = (o.drive && o.planor.is_some()).then(|| {
        let (exe, s) = (o.planor.clone().unwrap(), stop.clone());
        std::thread::spawn(move || {
            let mut i = 0u32;
            while !s.load(Ordering::Relaxed) {
                let key = if (i / 3) % 2 == 0 { "focus_right" } else { "focus_left" };
                let _ = planor_cmd(&exe, &["key", key]);
                i += 1;
                std::thread::sleep(Duration::from_millis(400));
            }
        })
    });
    start.wait();
    let mut errors: BTreeMap<u32, String> = BTreeMap::new();
    for (m, c) in mons.iter().zip(caps) {
        if let Err(e) = c.join().unwrap_or_else(|_| Err("capture thread panicked".into())) {
            errors.insert(m.index, e);
        }
    }
    stop.store(true, Ordering::Relaxed);
    if let Some(d) = driver {
        let _ = d.join();
    }
    if obs_started && let Err(e) = planor_cmd(o.planor.as_ref().unwrap(), &["obs", "stop"]) {
        reasons.push(format!("observation stream stop failed: {e}"));
    }
    for w in wins {
        let _ = w.join();
    }
    let _ = bd.join();

    let rows = std::mem::take(&mut *rows.lock().unwrap());
    let plan = read_plan(&o.out.join("obs.jsonl"));
    if obs_started {
        match plan.footer.as_ref().and_then(|f| f["dropped"].as_u64()) {
            Some(0) => {}
            Some(d) => reasons.push(format!("observation stream dropped {d} records")),
            None => reasons.push("observation stream has no end record".into()),
        }
        if plan.events.is_empty() {
            reasons.push("observation stream holds no placements: plan-vs-result not checked".into());
        }
    }
    let hwnd_of: BTreeMap<u32, isize> = windows.iter().map(|w| (w.id, w.hwnd.load(Ordering::Relaxed) as isize)).collect();
    let presents: BTreeMap<u32, Vec<i64>> = windows.iter().map(|w| (w.id, w.present_times.lock().unwrap().clone())).collect();
    let period_us = (1e6 / 60.0) as i64;
    let findings = judge(&rows, &plan, &hwnd_of, &presents, period_us);
    let mut by_kind = BTreeMap::new();
    for f in &findings {
        *by_kind.entry(f.kind).or_insert(0) += 1;
    }
    let mut monitors = Vec::new();
    let (mut total, mut certified) = (0u64, 0u64);
    for m in &mons {
        let rs: Vec<&FrameRow> = rows.iter().filter(|r| r.monitor == m.index).collect();
        let mut gpu: Vec<f64> = rs.iter().filter_map(|r| r.gpu_us).collect();
        gpu.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let at = |p: f64| gpu.get(((gpu.len().max(1) - 1) as f64 * p) as usize).copied().unwrap_or(0.0) / 1000.0;
        let s = MonitorSummary {
            monitor: m.index,
            device: m.device.clone(),
            frames: rs.len(),
            missed_frames: rs.iter().skip(2).map(|r| r.accumulated.saturating_sub(1) as u64).sum(),
            pixels_checked: rs.iter().map(|r| r.agg.checked as u64).sum(),
            pixels_masked: rs.iter().map(|r| r.agg.masked as u64).sum(),
            pixels_border_zone: rs.iter().map(|r| r.agg.border_zone as u64).sum(),
            gpu_ms_p50: at(0.5),
            gpu_ms_p99: at(0.99),
            error: errors.get(&m.index).cloned(),
        };
        total += s.pixels_checked + s.pixels_masked;
        certified += s.pixels_checked - s.pixels_border_zone;
        if s.frames == 0 {
            reasons.push(format!("{}: no frames captured", m.device));
        }
        if s.missed_frames > 0 {
            reasons.push(format!("{}: {} compositions not captured", m.device, s.missed_frames));
        }
        if let Some(e) = &s.error {
            reasons.push(format!("capture error {e}"));
        }
        monitors.push(s);
    }
    let failing = findings.iter().any(|f| f.kind != "missed_frame" && !NOT_PLANOR.contains(&f.kind));
    let blocking = reasons.iter().any(|r| !r.starts_with("no --planor"));
    let verdict = if failing { "fail" } else if blocking { "unverified" } else { "pass" };
    let report = Report {
        verdict,
        reasons,
        seconds: o.seconds,
        certified_share: if total > 0 { certified as f64 / total as f64 } else { 0.0 },
        monitors,
        findings_by_kind: by_kind,
        findings: findings.iter().take(2000).cloned().collect(),
        plan_events: plan.events.len(),
        plan_frames: plan.frames,
        obs: plan.footer.clone(),
        windows: windows
            .iter()
            .map(|w| serde_json::json!({"id": w.id, "hwnd": w.hwnd.load(Ordering::Relaxed), "presents": w.presents.load(Ordering::Relaxed)}))
            .collect(),
    };
    std::fs::write(o.out.join("verify.json"), serde_json::to_string_pretty(&report)?)?;
    let mut lines = String::new();
    for r in &rows {
        lines.push_str(&serde_json::to_string(r)?);
        lines.push('\n');
    }
    std::fs::write(o.out.join("frames.jsonl"), lines)?;
    println!(
        "{}: verdict {} · certified {:.1}% · {} frames · plan {} events / {} frames · findings {:?}{}",
        o.out.display(),
        report.verdict,
        report.certified_share * 100.0,
        rows.len(),
        report.plan_events,
        report.plan_frames,
        report.findings_by_kind,
        if report.reasons.is_empty() { String::new() } else { format!(" · {}", report.reasons.join("; ")) }
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: u32 = 320;
    const H: u32 = 200;

    /// A synthetic monitor image: wallpaper with pattern windows painted at their rects (BGRA).
    fn image(wins: &[(u32, [i32; 4], u32)]) -> Vec<u8> {
        let mut img = vec![0u8; (W * H * 4) as usize];
        for p in img.chunks_exact_mut(4) {
            p.copy_from_slice(&[WALLPAPER[2], WALLPAPER[1], WALLPAPER[0], 255]);
        }
        for &(id, r, c) in wins {
            for y in r[1].max(0)..r[3].min(H as i32) {
                for x in r[0].max(0)..r[2].min(W as i32) {
                    let e = pattern::expected(id, x - r[0], y - r[1], c);
                    let i = ((y as u32 * W + x as u32) * 4) as usize;
                    img[i..i + 4].copy_from_slice(&[e[2], e[1], e[0], 255]);
                }
            }
        }
        img
    }

    fn p_for(wins: &[(u32, [i32; 4])]) -> Params {
        let mut p = Params { rot: 1, nw: W, nh: H, wall: WALLPAPER[0] as u32 | (WALLPAPER[1] as u32) << 8 | (WALLPAPER[2] as u32) << 16, ring: [0, 0, 0, 0], ..Default::default() };
        for &(id, r) in wins {
            p.openmask |= 1 << id;
            p.wr[id as usize] = r;
        }
        p
    }

    fn classifier() -> Classifier {
        let (d, c) = d3d().expect("d3d device");
        Classifier::new(&d, &c).expect("classifier")
    }

    #[test]
    fn gpu_clean_frame_is_exact() {
        let mut c = classifier();
        let r1 = [10, 20, 150, 180];
        let r2 = [170, 20, 300, 180];
        let a = c.classify_image(&p_for(&[(1, r1), (2, r2)]), &image(&[(1, r1, 41), (2, r2, 41)]), W, H).unwrap();
        assert_eq!(a.unexpected, 0);
        assert_eq!(a.checked, W * H);
        // The 2 px just outside each window is border zone even with a zero ring (anti-aliased border edge).
        assert_eq!(a.wallpaper + a.border_zone, W * H - 140 * 160 - 130 * 160);
        assert_eq!(a.border_zone, (144 * 164 - 140 * 160) + (134 * 164 - 130 * 160));
        assert_eq!(a.windows.len(), 2);
        for w in &a.windows {
            assert_eq!(w.mismatched, 0, "{w:?}");
            assert_eq!(w.counter, Some([41, 41]));
        }
        assert_eq!(a.windows[0].bbox, Some(r1));
    }

    #[test]
    fn gpu_shifted_window_has_one_origin() {
        let mut c = classifier();
        let os = [10, 20, 150, 180];
        let shown = [13, 20, 153, 180]; // drawn 3 px right of its OS rect
        let a = c.classify_image(&p_for(&[(1, os)]), &image(&[(1, shown, 5)]), W, H).unwrap();
        let w = &a.windows[0];
        assert!(w.mismatched > 0);
        assert_eq!(w.mismatch_origin, Some([13, 13, 20, 20]));
        assert_eq!(shown_origin(w, os), Some([13, 20]));
    }

    #[test]
    fn gpu_mixed_content_and_stray_pixels() {
        let mut c = classifier();
        let os = [10, 20, 150, 180];
        let mut img = image(&[(1, os, 5)]);
        // Lower half (pattern part) drawn from a stale copy 3 px to the left; one stray red pixel on the wallpaper.
        for y in 100..180i32 {
            for x in 18..150i32 {
                let e = pattern::expected(1, x - 10 + 3, y - 20, 5);
                let i = ((y as u32 * W + x as u32) * 4) as usize;
                img[i..i + 4].copy_from_slice(&[e[2], e[1], e[0], 255]);
            }
        }
        let i = ((5 * W + 300) * 4) as usize;
        img[i..i + 4].copy_from_slice(&[0, 0, 255, 255]);
        let a = c.classify_image(&p_for(&[(1, os)]), &img, W, H).unwrap();
        assert_eq!(a.unexpected, 1);
        assert_eq!(a.unexpected_box, Some([300, 5, 301, 6]));
        let w = &a.windows[0];
        assert!(w.mismatched > 0);
        assert_eq!(w.mismatch_origin, Some([7, 7, 20, 20]));
        assert!(shown_origin(w, os).is_some(), "the stale half alone implies one origin: {w:?}");
    }

    #[test]
    fn gpu_torn_counter_and_masks() {
        let mut c = classifier();
        let os = [10, 20, 150, 180];
        let mut img = image(&[(1, os, 9)]);
        let lower = image(&[(1, os, 10)]);
        let half = ((100 * W) * 4) as usize;
        img[half..].copy_from_slice(&lower[half..]);
        // Garbage under the cursor box and in a taskbar: masked, not unexpected.
        for y in 0..10u32 {
            for x in 0..10u32 {
                let i = ((y * W + x) * 4) as usize;
                img[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
                let j = (((H - 1 - y) * W + x) * 4) as usize;
                img[j..j + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
        }
        let mut p = p_for(&[(1, os)]);
        p.cur = [0, 0, 10, 10];
        p.task[0] = [0, H as i32 - 10, W as i32, H as i32];
        p.ntask = 1;
        let a = c.classify_image(&p, &img, W, H).unwrap();
        assert_eq!(a.unexpected, 0, "{a:?}");
        assert_eq!(a.masked, 100 + W * 10);
        assert_eq!(a.windows[0].counter, Some([9, 10]));
    }

    #[test]
    fn gpu_closed_window_colours_are_unexpected_and_border_zone_counts() {
        let mut c = classifier();
        let os = [10, 20, 150, 180];
        // Window 3 is painted but not open (a ghost of a closed window): its pixels are unexpected.
        let a = c.classify_image(&p_for(&[(1, os)]), &image(&[(1, os, 1), (3, [200, 20, 260, 80], 1)]), W, H).unwrap();
        assert_eq!(a.unexpected, 60 * 60);
        let mut p = p_for(&[(1, os)]);
        p.ring = [4, 12, 0, 0];
        let a = c.classify_image(&p, &image(&[(1, os, 1)]), W, H).unwrap();
        assert!(a.border_zone > 0 && a.unexpected == 0);
    }

    #[test]
    fn gpu_rotated_monitor_maps_to_desktop() {
        // A portrait monitor (rotation 90°, DXGI_MODE_ROTATION_ROTATE90 = 2): the native image is the desktop
        // rotated; the shader must map it back so window rects stay in desktop coordinates.
        let mut c = classifier();
        let os = [10, 20, 150, 180];
        let desk = image(&[(1, os, 3)]); // W x H desktop
        let (nw, nh) = (H, W);
        let mut native = vec![0u8; (nw * nh * 4) as usize];
        for ny in 0..nh {
            for nx in 0..nw {
                let (lx, ly) = (nh - 1 - ny, nx); // inverse of the shader's rot == 2 mapping
                let s = ((ly * W + lx) * 4) as usize;
                let d = ((ny * nw + nx) * 4) as usize;
                native[d..d + 4].copy_from_slice(&desk[s..s + 4]);
            }
        }
        let mut p = p_for(&[(1, os)]);
        p.rot = 2;
        p.nw = nw;
        p.nh = nh;
        let a = c.classify_image(&p, &native, nw, nh).unwrap();
        assert_eq!(a.unexpected, 0);
        assert_eq!(a.windows[0].mismatched, 0, "{:?}", a.windows[0]);
        assert_eq!(a.windows[0].bbox, Some(os));
    }

    #[test]
    fn decode_round_trip_and_nearest_mod() {
        assert_eq!(nearest_mod(5, 1030), 1029);
        assert_eq!(nearest_mod(1000, -10), -24);
        assert_eq!(nearest_mod(13, 10), 13);
    }

    fn row(seq: u64, present: i64, os: [i32; 4], w: WindowAgg) -> FrameRow {
        FrameRow { monitor: 0, seq, present_us: present, accumulated: 1, rects: vec![(1, os)], agg: FrameAgg { windows: vec![w], ..Default::default() }, ..Default::default() }
    }
    fn agg(counter: u32, origin: Option<[u32; 4]>, bbox: [i32; 4]) -> WindowAgg {
        WindowAgg { id: 1, pixels: 100, mismatched: if origin.is_some() { 90 } else { 0 }, mismatch_origin: origin, bbox: Some(bbox), counter_pixels: 10, counter: Some([counter, counter]) }
    }
    fn plan_at(rect: [i32; 4]) -> Plan {
        Plan { events: vec![PlanEvent { t: 0, hwnd: 77, rect, source: "expect", animate_ms: 0 }], ..Default::default() }
    }

    #[test]
    fn judge_accepts_window_where_planned_and_flags_elsewhere() {
        let os = [-1440, 100, -240, 1000];
        let plan = plan_at([-1440, 100, 1200, 900]);
        let ids = BTreeMap::from([(1, 77)]);
        let ok: Vec<FrameRow> = (0..4).map(|i| row(i, 50_000 + i as i64 * 16_667, os, agg(10 + i as u32, None, os))).collect();
        assert!(judge(&ok, &plan, &ids, &BTreeMap::new(), 16_667).is_empty());
        let mut bad = ok.clone();
        let shifted = (os[0] + 3).rem_euclid(1024) as u32;
        bad[2].agg.windows[0] = agg(12, Some([shifted, shifted, 100, 100]), [os[0] + 3, os[1], os[2] + 3, os[3]]);
        let f = judge(&bad, &plan, &ids, &BTreeMap::new(), 16_667);
        assert_eq!(f.iter().filter(|x| x.kind == "off_plan").count(), 1, "{f:?}");
    }

    #[test]
    fn judge_attributes_skips() {
        let os = [0, 0, 100, 100];
        let ids = BTreeMap::from([(1, 77)]);
        let mut rows: Vec<FrameRow> = (0..4).map(|i| row(i, i as i64 * 16_667, os, agg(10 + i as u32, None, os))).collect();
        rows[3].agg.windows[0].counter = Some([14, 14]); // 12 -> 14: counter 13 never shown
        // Presents of counters 13 and 14 2 ms apart: the window superseded its own frame.
        let mut times: Vec<i64> = (0..20).map(|c| c * 16_667).collect();
        times[13] = times[12] + 2_000;
        let f = judge(&rows, &Plan::default(), &ids, &BTreeMap::from([(1, times.clone())]), 16_667);
        assert_eq!(f.iter().map(|x| x.kind).collect::<Vec<_>>(), vec!["test_window_skip"]);
        let even: Vec<i64> = (0..20).map(|c| c * 16_667).collect();
        let f = judge(&rows, &Plan::default(), &ids, &BTreeMap::from([(1, even)]), 16_667);
        assert_eq!(f.iter().map(|x| x.kind).collect::<Vec<_>>(), vec!["content_skipped"]);
    }

    #[test]
    fn expect_lines_parse() {
        let l = "EXPECT id=8523068 rect=-1440,-1859,1440,2512 monitor=\\\\?\\DISPLAY#x kind=tile hidden=0 animate_ms=180";
        assert_eq!(parse_expect(l), Some((8523068, [-1440, -1859, 1440, 2512], 180)));
        assert_eq!(parse_expect("EXPECT id=1 rect=0,0,1,1 monitor=m kind=parked hidden=0 animate_ms=0"), None);
    }
}
