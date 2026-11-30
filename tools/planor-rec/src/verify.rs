//! `planor-rec verify`: frame-exact visual verification (docs/VISUAL_VERIFICATION_PLAN.md).
//!
//! Pattern windows (see `pattern`) are tiled by an isolated Planor instance over a wallpaper-coloured backdrop.
//! Every captured frame of every monitor goes through a compute shader that classifies each pixel:
//! - pattern pixel of window `id`: its decoded position gives the window's origin (mod 1024); all pixels of one
//!   window must agree (else its content is shifted, scaled or mixed with a stale copy);
//! - counter pixel of window `id`: all must carry one counter (else the window is torn);
//! - wallpaper RGB(0,0,90): expected;
//! - inside a mask zone (taskbar, cursor): not checked, counted;
//! - inside a border zone (the border ring and rounded corners Planor paints over each window): colour-checked
//!   only, counted as uncertified until the overlay is rendered exactly (plan P6);
//! - anything else: an unexpected pixel, with its bounding box.
//! Only per-window aggregates come back to the CPU (a few hundred bytes per frame). After the run each frame's
//! window origins are compared with Planor's placements from its observation stream (`obs.jsonl`): a window must
//! show exactly where Planor last placed it before that composition.
//! A frame the recorder did not see (`AccumulatedFrames > 1`) makes the run unverified, never passed.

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
const MAX_ZONES: usize = 64;
/// General slots, then one block of `STRIDE` per window id 0..=7.
const GEN: usize = 8;
const STRIDE: usize = 12;
const SLOTS: usize = GEN + 8 * STRIDE;
const COORD_BIAS: i32 = 16384;
const RING: usize = 8;
const LAG: usize = 3;

const SHADER: &str = r#"
cbuffer P : register(b0) {
  uint rot; uint nw; uint nh; uint nzones;
  int mx; int my; uint wall; uint pad;
  int4 zone[64];
  uint4 zkind[16];
};
Texture2D<float4> F : register(t0);
RWByteAddressBuffer O : register(u0);
#define GEN 8
#define STRIDE 12
#define SLOTS (GEN + 8 * STRIDE)
#define BIAS 16384
groupshared uint g[SLOTS];
void inv_min(uint slot, uint v) { uint o; InterlockedMax(g[slot], 0xFFFFFFFF - v, o); }
void put_max(uint slot, uint v) { uint o; InterlockedMax(g[slot], v, o); }
void add(uint slot, uint v) { uint o; InterlockedAdd(g[slot], v, o); }
[numthreads(16,16,1)]
void main(uint3 id : SV_DispatchThreadID, uint gi : SV_GroupIndex) {
  for (uint i = gi; i < SLOTS; i += 256) g[i] = 0;
  GroupMemoryBarrierWithGroupSync();
  if (id.x < nw && id.y < nh) {
    int lx = int(id.x), ly = int(id.y);
    if (rot == 2) { lx = int(nh) - 1 - int(id.y); ly = int(id.x); }
    else if (rot == 3) { lx = int(nw) - 1 - int(id.x); ly = int(nh) - 1 - int(id.y); }
    else if (rot == 4) { lx = int(id.y); ly = int(nw) - 1 - int(id.x); }
    int sx = mx + lx, sy = my + ly;
    uint kind = 2; // 2 = open screen
    for (uint z = 0; z < nzones; z++) {
      int4 r = zone[z];
      if (sx >= r.x && sy >= r.y && sx < r.z && sy < r.w) {
        uint k = zkind[z / 4][z % 4];
        kind = min(kind, k);
        if (k == 0) break;
      }
    }
    uint3 c = uint3(round(saturate(F.Load(int3(id.xy, 0)).rgb) * 255.0));
    uint b = c.b;
    if (kind == 0) {
      add(1, 1); // masked
    } else {
      add(0, 1); // checked
      uint wid = 99;
      bool counter = false;
      if ((b & 0xF8) == 0x40 && (b & 7) >= 1 && (b & 7) <= 6) { wid = b & 7; counter = true; }
      else if ((b & 0x80) != 0 && ((b >> 4) & 7) >= 1 && ((b >> 4) & 7) <= 6) { wid = (b >> 4) & 7; }
      if (kind == 1) {
        // Border zone: colour-checked only. Pattern-looking pixels here may be border blends; never feed them
        // into a window's origin statistics.
        add(2, 1);
      } else if (wid != 99) {
        uint base = GEN + wid * STRIDE;
        uint ux = uint(sx + BIAS), uy = uint(sy + BIAS);
        add(base + 0, 1);
        inv_min(base + 5, ux); inv_min(base + 6, uy); put_max(base + 7, ux + 1); put_max(base + 8, uy + 1);
        if (counter) {
          uint cv = c.r | (c.g << 8);
          add(base + 9, 1);
          inv_min(base + 10, cv); put_max(base + 11, cv);
        } else {
          int px = int(((b >> 2) & 3) << 8 | c.r);
          int py = int((b & 3) << 8 | c.g);
          uint ox = uint(((sx - px) % 1024 + 1024) % 1024);
          uint oy = uint(((sy - py) % 1024 + 1024) % 1024);
          inv_min(base + 1, ox); put_max(base + 2, ox); inv_min(base + 3, oy); put_max(base + 4, oy);
        }
      } else if ((c.r | (c.g << 8) | (c.b << 16)) == wall) {
        add(3, 1);
      } else {
        add(4, 1);
        uint ux = uint(sx + BIAS), uy = uint(sy + BIAS);
        inv_min(GEN + 0 * STRIDE + 5, ux); inv_min(GEN + 0 * STRIDE + 6, uy);
        put_max(GEN + 0 * STRIDE + 7, ux + 1); put_max(GEN + 0 * STRIDE + 8, uy + 1);
      }
    }
  }
  GroupMemoryBarrierWithGroupSync();
  for (uint j = gi; j < SLOTS; j += 256) {
    uint v = g[j];
    if (v == 0) continue;
    uint o;
    uint slot = j < GEN ? 99 : (j - GEN) % STRIDE;
    if (j < GEN || slot == 0 || slot == 9) O.InterlockedAdd(j * 4, v, o);
    else O.InterlockedMax(j * 4, v, o);
  }
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct Params {
    rot: u32,
    nw: u32,
    nh: u32,
    nzones: u32,
    mx: i32,
    my: i32,
    wall: u32,
    pad: u32,
    zone: [[i32; 4]; MAX_ZONES],
    zkind: [[u32; 4]; MAX_ZONES / 4],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZoneKind {
    Mask = 0,
    Border = 1,
}

/// Per-window aggregate of one captured frame.
#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
pub struct WindowAgg {
    pub id: u32,
    pub pixels: u32,
    /// Window origin modulo 1024 as min..max over its pattern pixels; min == max for an intact window.
    pub origin_mod: Option<[u32; 4]>,
    /// Screen bounding box of the window's pattern + counter pixels `[x0, y0, x1, y1)`.
    pub bbox: Option<[i32; 4]>,
    pub counter_pixels: u32,
    /// Counter min..max over its counter pixels; min == max unless torn.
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
    let bx = |base: usize| -> Option<[i32; 4]> {
        (s[base + 7] != 0).then(|| {
            [
                inv(s[base + 5]) as i32 - COORD_BIAS,
                inv(s[base + 6]) as i32 - COORD_BIAS,
                s[base + 7] as i32 - COORD_BIAS,
                s[base + 8] as i32 - COORD_BIAS,
            ]
        })
    };
    let mut windows = Vec::new();
    for id in pattern::IDS {
        let b = GEN + id as usize * STRIDE;
        if s[b] == 0 {
            continue;
        }
        let pattern_px = s[b] - s[b + 9];
        windows.push(WindowAgg {
            id,
            pixels: s[b],
            origin_mod: (pattern_px > 0).then(|| [inv(s[b + 1]), s[b + 2], inv(s[b + 3]), s[b + 4]]),
            bbox: bx(b),
            counter_pixels: s[b + 9],
            counter: (s[b + 9] > 0).then(|| [inv(s[b + 10]), s[b + 11]]),
        });
    }
    FrameAgg {
        checked: s[0],
        masked: s[1],
        border_zone: s[2],
        wallpaper: s[3],
        unexpected: s[4],
        unexpected_box: bx(GEN),
        windows,
    }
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

fn zones(sh: &Shared, cursor: Option<([i32; 2], [i32; 2])>) -> Vec<([i32; 4], ZoneKind)> {
    let mut z = Vec::new();
    if !sh.include_taskbar {
        for t in &sh.taskbars {
            z.push(([t.x, t.y, t.x + t.w, t.y + t.h], ZoneKind::Mask));
        }
    }
    if !sh.include_pointer
        && let Some((now, prev)) = cursor
    {
        // The cursor is composited into the image on this hardware (P3) and its sampled position lags the
        // composed frame: mask the box covering both the previous and the current position.
        let (x0, y0) = (now[0].min(prev[0]) - 8, now[1].min(prev[1]) - 8);
        let (x1, y1) = (now[0].max(prev[0]) + 48, now[1].max(prev[1]) + 56);
        z.push(([x0, y0, x1, y1], ZoneKind::Mask));
    }
    let (b, r) = (sh.border_px + 2, sh.radius_px + sh.border_px + 2);
    for w in &sh.windows {
        let [x, y, ww, hh] = *w.rect.lock().unwrap();
        if ww <= 0 || hh <= 0 {
            continue;
        }
        let (x1, y1) = (x + ww, y + hh);
        // The border ring (inside the window rect, plus 2 px outside for anti-aliasing) and the four corners.
        z.push(([x - 2, y - 2, x1 + 2, y + b], ZoneKind::Border));
        z.push(([x - 2, y1 - b, x1 + 2, y1 + 2], ZoneKind::Border));
        z.push(([x - 2, y - 2, x + b, y1 + 2], ZoneKind::Border));
        z.push(([x1 - b, y - 2, x1 + 2, y1 + 2], ZoneKind::Border));
        z.push(([x - 2, y - 2, x + r, y + r], ZoneKind::Border));
        z.push(([x1 - r, y - 2, x1 + 2, y + r], ZoneKind::Border));
        z.push(([x - 2, y1 - r, x + r, y1 + 2], ZoneKind::Border));
        z.push(([x1 - r, y1 - r, x1 + 2, y1 + 2], ZoneKind::Border));
    }
    z.truncate(MAX_ZONES);
    z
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

fn hr_ready(ctx: &ID3D11DeviceContext, q: &ID3D11Query, out: *mut core::ffi::c_void, size: u32) -> bool {
    unsafe { (Interface::vtable(ctx).GetData)(ctx.as_raw(), q.as_raw(), out, size, 1).0 == 0 }
}

struct Slot {
    dj: ID3D11Query,
    t0: ID3D11Query,
    t1: ID3D11Query,
    result: ID3D11Buffer,
    row: Option<FrameRow>,
}

fn monitor_thread(
    info: capture::MonitorInfo,
    sh: Arc<Shared>,
    seconds: u64,
    start: Arc<Barrier>,
    rows: Arc<Mutex<Vec<FrameRow>>>,
) -> Result<(), String> {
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
        let mut blob: Option<ID3DBlob> = None;
        let mut err: Option<ID3DBlob> = None;
        if let Err(e) = D3DCompile(SHADER.as_ptr() as _, SHADER.len(), PCSTR::null(), None, None, s!("main"), s!("cs_5_0"), 0, 0, &mut blob, Some(&mut err)) {
            let msg = err.map(|b| String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize())).to_string()).unwrap_or_default();
            return Err(windows::core::Error::new(e.code(), msg));
        }
        let blob = blob.unwrap();
        let mut cs = None;
        dev.CreateComputeShader(std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize()), None, Some(&mut cs))?;
        let cs = cs.unwrap();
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
        let uav = uav.unwrap();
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
                row: None,
            });
        }
        let finish = |slot: &mut Slot, wait: bool| -> bool {
            let Some(mut row) = slot.row.take() else { return true };
            let mut dj = D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default();
            let (mut a, mut b) = (0u64, 0u64);
            loop {
                if hr_ready(&ctx, &slot.dj, &mut dj as *mut _ as _, std::mem::size_of_val(&dj) as u32)
                    && hr_ready(&ctx, &slot.t0, &mut a as *mut _ as _, 8)
                    && hr_ready(&ctx, &slot.t1, &mut b as *mut _ as _, 8)
                {
                    break;
                }
                if !wait {
                    slot.row = Some(row);
                    return false;
                }
                std::thread::sleep(Duration::from_micros(200));
            }
            if !dj.Disjoint.as_bool() && dj.Frequency > 0 {
                row.gpu_us = Some(b.saturating_sub(a) as f64 * 1e6 / dj.Frequency as f64);
            }
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            if ctx.Map(&slot.result, 0, D3D11_MAP_READ, 0, Some(&mut m)).is_ok() {
                let mut s = [0u32; SLOTS];
                std::ptr::copy_nonoverlapping(m.pData as *const u32, s.as_mut_ptr(), SLOTS);
                ctx.Unmap(&slot.result, 0);
                row.agg = decode_slots(&s);
            }
            rows.lock().unwrap().push(row);
            true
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
            if slots[k].row.is_some() {
                finish(&mut slots[k], true);
            }
            let z = zones(&sh, Some((cursor, prev_cursor)));
            prev_cursor = cursor;
            let mut p = Params { rot, nw: desc.Width, nh: desc.Height, nzones: z.len() as u32, mx: info.rect.x, my: info.rect.y, wall: WALLPAPER[0] as u32 | (WALLPAPER[1] as u32) << 8 | (WALLPAPER[2] as u32) << 16, pad: 0, zone: [[0; 4]; MAX_ZONES], zkind: [[0; 4]; MAX_ZONES / 4] };
            for (i, (r, kind)) in z.iter().enumerate() {
                p.zone[i] = *r;
                p.zkind[i / 4][i % 4] = *kind as u32;
            }
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))?;
            std::ptr::copy_nonoverlapping(&p as *const Params as *const u8, m.pData as *mut u8, std::mem::size_of::<Params>());
            ctx.Unmap(&cb, 0);
            let (st, sv, _, _) = srv.as_ref().unwrap();
            let slot = &slots[k];
            ctx.Begin(&slot.dj);
            ctx.CopyResource(st, &tex);
            dupl.ReleaseFrame()?;
            ctx.End(&slot.t0);
            ctx.ClearUnorderedAccessViewUint(&uav, &[0; 4]);
            ctx.CSSetShader(&cs, None);
            ctx.CSSetConstantBuffers(0, Some(&[Some(cb.clone())]));
            ctx.CSSetShaderResources(0, Some(&[Some(sv.clone())]));
            ctx.CSSetUnorderedAccessViews(0, 1, Some(&Some(uav.clone())), None);
            ctx.Dispatch(desc.Width.div_ceil(16), desc.Height.div_ceil(16), 1);
            ctx.CSSetShaderResources(0, Some(&[None]));
            ctx.CSSetUnorderedAccessViews(0, 1, Some(&None), None);
            ctx.CopyResource(&slot.result, &uav_buf);
            ctx.End(&slot.t1);
            ctx.End(&slot.dj);
            ctx.Flush();
            slots[k].row = Some(FrameRow {
                monitor: info.index,
                seq: n as u64,
                present_us: util::ticks_to_us(fi.LastPresentTime, util::qpc_frequency()),
                accumulated: fi.AccumulatedFrames,
                cursor,
                ..Default::default()
            });
            if n >= LAG {
                finish(&mut slots[(n - LAG) % RING], false);
            }
            n += 1;
        }
        for s in slots.iter_mut() {
            finish(s, true);
        }
        Ok(())
    })();
    res.map_err(|e| format!("{}: {e} [0x{:08X}]", info.device, e.code().0 as u32))
}

// ------------------------------------------------------------------------------------------- plan (obs.jsonl)

#[derive(Clone, Debug, Default)]
pub struct PlanFrame {
    pub flushed: i64,
    pub frame: u64,
    pub placed: Vec<(isize, [i32; 4])>,
}

pub fn read_plan(path: &Path) -> (Vec<PlanFrame>, Option<serde_json::Value>) {
    let mut out = Vec::new();
    let mut footer = None;
    let Ok(text) = std::fs::read_to_string(path) else { return (out, None) };
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        match v["k"].as_str() {
            Some("frame") => {
                let placed = v["placed"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|p| {
                                let p = p.as_array()?;
                                Some((p[0].as_i64()? as isize, [p[1].as_i64()? as i32, p[2].as_i64()? as i32, p[3].as_i64()? as i32, p[4].as_i64()? as i32]))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                out.push(PlanFrame { flushed: v["flushed"].as_i64().unwrap_or(0), frame: v["frame"].as_u64().unwrap_or(0), placed });
            }
            Some("obs.end") => footer = Some(v),
            _ => {}
        }
    }
    (out, footer)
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
    pub plan_frame: Option<u64>,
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
    pub pixels_certified: u64,
    pub gpu_ms_p99: f64,
    pub error: Option<String>,
}

#[derive(Serialize)]
pub struct Report {
    pub verdict: &'static str,
    pub reasons: Vec<String>,
    pub seconds: u64,
    pub certified_share: f64,
    pub monitors: Vec<MonitorSummary>,
    pub findings_by_kind: BTreeMap<&'static str, usize>,
    pub findings: Vec<Finding>,
    pub obs: Option<serde_json::Value>,
    pub windows: Vec<serde_json::Value>,
}

/// Judge every captured frame. `hwnd_of` maps pattern id -> hwnd (for the plan lookup).
pub fn judge(rows: &[FrameRow], plan: &[PlanFrame], hwnd_of: &BTreeMap<u32, isize>, period_us: i64) -> Vec<Finding> {
    let mut f = Vec::new();
    let mut by_mon: BTreeMap<u32, Vec<&FrameRow>> = BTreeMap::new();
    for r in rows {
        by_mon.entry(r.monitor).or_default().push(r);
    }
    for (mon, mut rs) in by_mon {
        rs.sort_by_key(|r| r.seq);
        let mut last_counter: BTreeMap<u32, u32> = BTreeMap::new();
        for (i, r) in rs.iter().enumerate() {
            let push = |f: &mut Vec<Finding>, kind, window, detail: String, plan_frame| {
                f.push(Finding { kind, monitor: mon, seq: r.seq, present_us: r.present_us, window, detail, plan_frame })
            };
            if i >= 2 && r.accumulated > 1 {
                push(&mut f, "missed_frame", None, format!("{} compositions since the previous captured frame", r.accumulated), None);
            }
            if r.agg.unexpected > 0 {
                push(&mut f, "unexpected_pixels", None, format!("{} px, bbox {:?}", r.agg.unexpected, r.agg.unexpected_box), None);
            }
            // The plan in force for this composition: the last frame Planor flushed at least one refresh before.
            let pf = plan.iter().rev().find(|p| p.flushed <= r.present_us - period_us / 2);
            for w in &r.agg.windows {
                if let Some([a, b, c, d]) = w.origin_mod
                    && (a != b || c != d)
                {
                    push(&mut f, "interior_displaced", Some(w.id), format!("origin mod 1024 spans x {a}..{b}, y {c}..{d}: content shifted, scaled or mixed"), None);
                }
                if let Some([lo, hi]) = w.counter {
                    if lo != hi {
                        push(&mut f, "torn", Some(w.id), format!("counter {lo}..{hi} in one frame"), None);
                    }
                    if i >= 2
                        && let Some(&prev) = last_counter.get(&w.id)
                    {
                        let step = (hi as u16).wrapping_sub(prev as u16) as i16;
                        if step < 0 {
                            push(&mut f, "content_backwards", Some(w.id), format!("counter {prev} -> {hi}"), None);
                        } else if step > 1 {
                            push(&mut f, "content_skipped", Some(w.id), format!("counter {prev} -> {hi} ({} presents not shown)", step - 1), None);
                        }
                    }
                    last_counter.insert(w.id, hi);
                }
                // Plan vs result: the window's exact origin must be where Planor placed it.
                if let (Some(pf), Some(&hwnd), Some([ox, _, oy, _]), Some(bb)) = (pf, hwnd_of.get(&w.id), w.origin_mod, w.bbox)
                    && let Some((_, rect)) = pf.placed.iter().find(|(h, _)| *h == hwnd)
                {
                    let origin_x = bb[0] - pattern::resolve_local(bb[0], (bb[0] - ox as i32).rem_euclid(pattern::PERIOD), rect[0]);
                    let origin_y = bb[1] - pattern::resolve_local(bb[1], (bb[1] - oy as i32).rem_euclid(pattern::PERIOD), rect[1]);
                    if origin_x != rect[0] || origin_y != rect[1] {
                        push(&mut f, "off_plan", Some(w.id), format!("shown at {origin_x},{origin_y}, planned {},{} (plan frame {})", rect[0], rect[1], pf.frame), Some(pf.frame));
                    } else if bb[0] < rect[0] || bb[1] < rect[1] || bb[2] > rect[0] + rect[2] || bb[3] > rect[1] + rect[3] {
                        push(&mut f, "off_plan", Some(w.id), format!("visible extent {bb:?} leaves planned rect {rect:?}"), Some(pf.frame));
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

pub fn run(o: Options) -> std::io::Result<()> {
    capture::dpi_aware();
    util::run_at_full_speed();
    std::fs::create_dir_all(&o.out)?;
    let mons = capture::monitors().map_err(|e| std::io::Error::other(e.to_string()))?;
    let n = o.windows.clamp(1, 6);
    let windows: Vec<Arc<PatternWindow>> = (1..=n)
        .map(|id| Arc::new(PatternWindow { id, hwnd: AtomicI32::new(0), rect: Mutex::new([0; 4]), presents: AtomicU32::new(0), stats: Mutex::new(Vec::new()) }))
        .collect();
    let stop = Arc::new(AtomicBool::new(false));
    // Backdrop first (lowest), then the pattern windows above it.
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
    // Let Planor tile them and settle.
    std::thread::sleep(Duration::from_millis(1500));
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
    let obs_stop = if obs_started { planor_cmd(o.planor.as_ref().unwrap(), &["obs", "stop"]).ok() } else { None };
    let _ = obs_stop;
    for w in wins {
        let _ = w.join();
    }
    let _ = bd.join();

    let rows = std::mem::take(&mut *rows.lock().unwrap());
    let (plan, footer) = read_plan(&o.out.join("obs.jsonl"));
    if obs_started {
        match footer.as_ref().and_then(|f| f["dropped"].as_u64()) {
            Some(0) => {}
            Some(d) => reasons.push(format!("observation stream dropped {d} records")),
            None => reasons.push("observation stream has no end record".into()),
        }
    }
    let hwnd_of: BTreeMap<u32, isize> = windows.iter().map(|w| (w.id, w.hwnd.load(Ordering::Relaxed) as isize)).collect();
    let period_us = (1e6 / 60.0) as i64;
    let findings = judge(&rows, &plan, &hwnd_of, period_us);
    let mut by_kind = BTreeMap::new();
    for f in &findings {
        *by_kind.entry(f.kind).or_insert(0) += 1;
    }
    let mut monitors = Vec::new();
    let (mut checked, mut certified) = (0u64, 0u64);
    for m in &mons {
        let rs: Vec<&FrameRow> = rows.iter().filter(|r| r.monitor == m.index).collect();
        let mut gpu: Vec<f64> = rs.iter().filter_map(|r| r.gpu_us).collect();
        gpu.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let s = MonitorSummary {
            monitor: m.index,
            device: m.device.clone(),
            frames: rs.len(),
            missed_frames: rs.iter().skip(2).map(|r| r.accumulated.saturating_sub(1) as u64).sum(),
            pixels_checked: rs.iter().map(|r| r.agg.checked as u64).sum(),
            pixels_masked: rs.iter().map(|r| r.agg.masked as u64).sum(),
            pixels_border_zone: rs.iter().map(|r| r.agg.border_zone as u64).sum(),
            pixels_certified: rs.iter().map(|r| (r.agg.checked - r.agg.border_zone) as u64).sum(),
            gpu_ms_p99: gpu.get(gpu.len() * 99 / 100).copied().unwrap_or(0.0) / 1000.0,
            error: errors.get(&m.index).cloned(),
        };
        checked += s.pixels_checked + s.pixels_masked;
        certified += s.pixels_certified;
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
    let failing = findings.iter().any(|f| f.kind != "missed_frame");
    let verdict = if !reasons.iter().all(|r| r.starts_with("no --planor")) || monitors.iter().any(|m| m.missed_frames > 0) {
        if failing { "fail" } else { "unverified" }
    } else if failing {
        "fail"
    } else {
        "pass"
    };
    let report = Report {
        verdict,
        reasons,
        seconds: o.seconds,
        certified_share: if checked > 0 { certified as f64 / checked as f64 } else { 0.0 },
        monitors,
        findings_by_kind: by_kind,
        findings: findings.iter().take(2000).cloned().collect(),
        obs: footer,
        windows: windows
            .iter()
            .map(|w| {
                let st = w.stats.lock().unwrap();
                let mut steps: BTreeMap<i64, usize> = BTreeMap::new();
                for p in st.windows(2) {
                    *steps.entry(p[1].1 as i64 - p[0].1 as i64).or_insert(0) += 1;
                }
                serde_json::json!({"id": w.id, "hwnd": w.hwnd.load(Ordering::Relaxed), "presents": w.presents.load(Ordering::Relaxed), "present_refresh_steps": steps})
            })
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
        "{}: verdict {} · certified {:.1}% · {} frames · findings {:?}{}",
        o.out.display(),
        report.verdict,
        report.certified_share * 100.0,
        rows.len(),
        report.findings_by_kind,
        if report.reasons.is_empty() { String::new() } else { format!(" · {}", report.reasons.join("; ")) }
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slots_with(f: impl FnOnce(&mut [u32; SLOTS])) -> [u32; SLOTS] {
        let mut s = [0u32; SLOTS];
        f(&mut s);
        s
    }

    #[test]
    fn decode_slots_reads_window_blocks() {
        let s = slots_with(|s| {
            s[0] = 100;
            s[4] = 3;
            let b = GEN + 2 * STRIDE;
            s[b] = 50;
            s[b + 1] = inv(7);
            s[b + 2] = 7;
            s[b + 3] = inv(9);
            s[b + 4] = 9;
            s[b + 5] = inv((10 + COORD_BIAS) as u32);
            s[b + 6] = inv((-5 + COORD_BIAS) as u32);
            s[b + 7] = (20 + COORD_BIAS) as u32;
            s[b + 8] = (30 + COORD_BIAS) as u32;
            s[b + 9] = 4;
            s[b + 10] = inv(12);
            s[b + 11] = 12;
        });
        let a = decode_slots(&s);
        assert_eq!((a.checked, a.unexpected), (100, 3));
        assert_eq!(a.windows.len(), 1);
        let w = &a.windows[0];
        assert_eq!((w.id, w.pixels, w.counter_pixels), (2, 50, 4));
        assert_eq!(w.origin_mod, Some([7, 7, 9, 9]));
        assert_eq!(w.bbox, Some([10, -5, 20, 30]));
        assert_eq!(w.counter, Some([12, 12]));
    }

    fn row(seq: u64, present: i64, windows: Vec<WindowAgg>) -> FrameRow {
        FrameRow { monitor: 0, seq, present_us: present, accumulated: 1, agg: FrameAgg { windows, ..Default::default() }, ..Default::default() }
    }
    fn win(id: u32, origin: [i32; 2], bbox: [i32; 4], counter: u32) -> WindowAgg {
        let ox = origin[0].rem_euclid(1024) as u32;
        let oy = origin[1].rem_euclid(1024) as u32;
        WindowAgg { id, pixels: 1, origin_mod: Some([ox, ox, oy, oy]), bbox: Some(bbox), counter_pixels: 1, counter: Some([counter, counter]) }
    }

    #[test]
    fn judge_accepts_a_window_exactly_where_planned() {
        let plan = vec![PlanFrame { flushed: 0, frame: 1, placed: vec![(77, [-1440, 100, 1200, 900])] }];
        let rows: Vec<FrameRow> = (0..5).map(|i| row(i, 20_000 + i as i64 * 16_667, vec![win(1, [-1440, 100], [-1436, 104, -244, 996], 10 + i as u32)])).collect();
        let f = judge(&rows, &plan, &BTreeMap::from([(1, 77)]), 16_667);
        assert!(f.is_empty(), "{f:?}");
    }

    #[test]
    fn judge_flags_off_plan_tearing_skips_and_displacement() {
        let plan = vec![PlanFrame { flushed: 0, frame: 1, placed: vec![(77, [0, 0, 800, 600])] }];
        let mut rows: Vec<FrameRow> = (0..4).map(|i| row(i, 20_000 + i as i64 * 16_667, vec![win(1, [0, 0], [4, 4, 796, 596], 10 + i as u32)])).collect();
        rows[2].agg.windows[0] = win(1, [3, 0], [4, 4, 796, 596], 12); // shown 3 px right of the plan
        rows[3].agg.windows[0].counter = Some([20, 21]); // torn, and skipped 15..20
        rows.push(row(4, 90_000, vec![WindowAgg { origin_mod: Some([0, 5, 0, 0]), ..win(1, [0, 0], [4, 4, 796, 596], 22) }]));
        let f = judge(&rows, &plan, &BTreeMap::from([(1, 77)]), 16_667);
        let kinds: Vec<&str> = f.iter().map(|x| x.kind).collect();
        assert!(kinds.contains(&"off_plan"), "{kinds:?}");
        assert!(kinds.contains(&"torn"), "{kinds:?}");
        assert!(kinds.contains(&"content_skipped"), "{kinds:?}");
        assert!(kinds.contains(&"interior_displaced"), "{kinds:?}");
    }

    #[test]
    fn judge_flags_missed_compositions_after_warmup() {
        let mut rows: Vec<FrameRow> = (0..4).map(|i| row(i, i as i64 * 16_667, vec![])).collect();
        rows[0].accumulated = 30; // warm-up backlog: ignored
        rows[3].accumulated = 2;
        let f = judge(&rows, &[], &BTreeMap::new(), 16_667);
        assert_eq!(f.iter().filter(|x| x.kind == "missed_frame").count(), 1);
    }

    #[test]
    fn shader_compiles() {
        unsafe {
            let mut blob = None;
            let mut err: Option<ID3DBlob> = None;
            let r = D3DCompile(SHADER.as_ptr() as _, SHADER.len(), PCSTR::null(), None, None, s!("main"), s!("cs_5_0"), 0, 0, &mut blob, Some(&mut err));
            let msg = err.map(|b| String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize())).to_string());
            assert!(r.is_ok(), "{msg:?}");
        }
    }
}
