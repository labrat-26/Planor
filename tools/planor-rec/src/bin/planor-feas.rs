//! Feasibility spike P1 + P2 (docs/VISUAL_VERIFICATION_PLAN.md section 9). Throwaway probe.
//!
//! P1: does DXGI desktop duplication see every composed frame on every monitor at once?
//!     A painter window per monitor changes colour once per DWM frame, so every composition has a change.
//!     Missed = AccumulatedFrames > 1 on any acquired frame.
//! P2: can a full-frame exact compare run on the GPU per frame per monitor? A compute shader compares the
//!     captured frame with a reference texture and writes only a mismatch count + bounding box.
//!
//! Usage: planor-feas --seconds 20 [--compare] [--drive] --out <file.json>
#![allow(clippy::too_many_arguments)]

use planor_rec::capture;
use serde::Serialize;
use std::sync::{
    Arc, Barrier,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::{Interface, PCSTR, s};

const SHADER: &str = r#"
Texture2D<float4> A : register(t0);
Texture2D<float4> B : register(t1);
RWByteAddressBuffer O : register(u0);
groupshared uint gc; groupshared uint gx0; groupshared uint gy0; groupshared uint gx1; groupshared uint gy1;
[numthreads(16,16,1)]
void main(uint3 id : SV_DispatchThreadID, uint gi : SV_GroupIndex) {
  if (gi == 0) { gc = 0; gx0 = 0; gy0 = 0; gx1 = 0; gy1 = 0; }
  GroupMemoryBarrierWithGroupSync();
  uint w, h; A.GetDimensions(w, h);
  if (id.x < w && id.y < h) {
    if (any(A.Load(int3(id.xy, 0)) != B.Load(int3(id.xy, 0)))) {
      uint o;
      InterlockedAdd(gc, 1, o);
      InterlockedMax(gx0, 0xFFFFFFFF - id.x, o); InterlockedMax(gy0, 0xFFFFFFFF - id.y, o);
      InterlockedMax(gx1, id.x + 1, o); InterlockedMax(gy1, id.y + 1, o);
    }
  }
  GroupMemoryBarrierWithGroupSync();
  if (gi == 0 && gc > 0) {
    uint o;
    O.InterlockedAdd(0, gc, o);
    O.InterlockedMax(4, gx0, o); O.InterlockedMax(8, gy0, o);
    O.InterlockedMax(12, gx1, o); O.InterlockedMax(16, gy1, o);
  }
}
"#;

const RING: usize = 8;
const LAG: usize = 4;

#[derive(Default, Clone, Serialize)]
struct FrameRec {
    seq: u64,
    acquire_qpc_us: i64,
    last_present_qpc_us: i64,
    accumulated: u32,
    acquire_wait_us: i64,
    cpu_submit_us: i64,
    gpu_copy_us: Option<f64>,
    gpu_compare_us: Option<f64>,
    mismatch: Option<u32>,
    counter: Option<u32>,
}

#[derive(Serialize, Default)]
struct Pct {
    n: usize,
    p50: f64,
    p95: f64,
    p99: f64,
    max: f64,
}

fn pct(mut v: Vec<f64>) -> Pct {
    if v.is_empty() {
        return Pct::default();
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let at = |p: f64| v[((v.len() - 1) as f64 * p).round() as usize];
    Pct {
        n: v.len(),
        p50: at(0.50),
        p95: at(0.95),
        p99: at(0.99),
        max: *v.last().unwrap(),
    }
}

#[derive(Serialize)]
struct MonitorSummary {
    index: u32,
    device: String,
    rect: [i32; 4],
    native: [u32; 2],
    rotation: i32,
    refresh_hz: f64,
    image_frames: usize,
    pointer_only: u64,
    presents_total: u64,
    missed_frames: u64,
    max_accumulated: u32,
    present_gap_ms: Pct,
    gaps_over_1_5x: usize,
    counter_steps: std::collections::BTreeMap<u32, usize>,
    acquire_wait_ms: Pct,
    cpu_submit_ms: Pct,
    gpu_copy_ms: Pct,
    gpu_compare_ms: Pct,
    readbacks_late: u64,
    readbacks_missing: usize,
    painter_frames: u64,
    errors: Vec<String>,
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

fn qpc_us() -> i64 {
    planor_rec::util::qpc_us()
}

// ---------------------------------------------------------------- painter (windows-sys)
mod painter {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use windows_sys::Win32::Foundation::*;
    use windows_sys::Win32::Graphics::Dwm::DwmFlush;
    use windows_sys::Win32::Graphics::Gdi::*;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    unsafe extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        unsafe {
            match m {
                WM_PAINT => {
                    let mut ps: PAINTSTRUCT = std::mem::zeroed();
                    let dc = BeginPaint(h, &mut ps);
                    let mut r: RECT = std::mem::zeroed();
                    GetClientRect(h, &mut r);
                    let color = GetWindowLongPtrW(h, GWLP_USERDATA) as u32;
                    let brush = CreateSolidBrush(color);
                    FillRect(dc, &r, brush);
                    DeleteObject(brush as _);
                    EndPaint(h, &ps);
                    0
                }
                WM_NCHITTEST => HTTRANSPARENT as LRESULT,
                WM_ERASEBKGND => 1,
                _ => DefWindowProcW(h, m, w, l),
            }
        }
    }

    pub fn color_of(counter: u64) -> u32 {
        // COLORREF 0x00BBGGRR: R = low byte, G = next byte, B = 0xC0 marker.
        (counter & 0xFF) as u32 | ((((counter >> 8) & 0xFF) as u32) << 8) | (0xC0 << 16)
    }

    pub fn run(x: i32, y: i32, size: i32, stop: &AtomicBool, frames: &AtomicU64) {
        unsafe {
            windows_sys::Win32::UI::HiDpi::SetThreadDpiAwarenessContext(
                windows_sys::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            );
            let hinst = GetModuleHandleW(std::ptr::null());
            let class: Vec<u16> = "PlanorSentinelFeasProbe\0".encode_utf16().collect();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(proc),
                hInstance: hinst,
                lpszClassName: class.as_ptr(),
                ..std::mem::zeroed()
            };
            RegisterClassW(&wc);
            let h = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class.as_ptr(),
                class.as_ptr(),
                WS_POPUP | WS_VISIBLE,
                x,
                y,
                size,
                size,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinst,
                std::ptr::null(),
            );
            let mut counter = 0u64;
            let mut msg: MSG = std::mem::zeroed();
            while !stop.load(Ordering::Relaxed) {
                while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                counter += 1;
                SetWindowLongPtrW(h, GWLP_USERDATA, color_of(counter) as isize);
                InvalidateRect(h, std::ptr::null(), 0);
                UpdateWindow(h);
                frames.store(counter, Ordering::Relaxed);
                DwmFlush();
            }
            DestroyWindow(h);
        }
    }
}

// ---------------------------------------------------------------- driver: Planor focus moves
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

// ---------------------------------------------------------------- capture + compare per monitor
fn hr_getdata(
    ctx: &ID3D11DeviceContext,
    q: &ID3D11Query,
    out: *mut core::ffi::c_void,
    size: u32,
) -> bool {
    // S_FALSE (not ready) is a success code in windows-rs, so call the vtable to see it.
    unsafe {
        let hr = (Interface::vtable(ctx).GetData)(ctx.as_raw(), q.as_raw(), out, size, 1);
        hr.0 == 0
    }
}

struct Slot {
    disjoint: ID3D11Query,
    t0: ID3D11Query,
    t1: ID3D11Query,
    t2: ID3D11Query,
    result: ID3D11Buffer,
    pixel: ID3D11Texture2D,
    seq: Option<usize>,
}

fn monitor_thread(
    info: capture::MonitorInfo,
    seconds: u64,
    compare: bool,
    start: Arc<Barrier>,
    stop: Arc<AtomicBool>,
    painter_frames: Arc<AtomicU64>,
) -> (MonitorSummary, Vec<FrameRec>) {
    capture::dpi_aware();
    planor_rec::util::raise_current_thread_priority();
    let mut errors = Vec::new();
    let mut recs: Vec<FrameRec> = Vec::new();
    let mut pointer_only = 0u64;
    let mut late = 0u64;
    let (mut native, mut rotation, mut refresh_hz) = ([0u32; 2], 0i32, 0f64);
    let res: windows::core::Result<()> = (|| unsafe {
        let mut dev = None;
        let mut ctx = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            Some(&mut ctx),
        )?;
        let dev: ID3D11Device = dev.unwrap();
        let ctx: ID3D11DeviceContext = ctx.unwrap();
        let adapter = dev.cast::<IDXGIDevice>()?.GetAdapter()?;
        let mut output = None;
        let mut i = 0;
        while let Ok(o) = adapter.EnumOutputs(i) {
            if capture_name(&o.GetDesc()?.DeviceName) == info.device {
                output = Some(o);
            }
            i += 1;
        }
        let out1: IDXGIOutput1 = output
            .ok_or_else(|| windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL))?
            .cast()?;
        let dupl = out1.DuplicateOutput(&dev)?;
        let dd = dupl.GetDesc();
        rotation = dd.Rotation.0;
        let rr = dd.ModeDesc.RefreshRate;
        refresh_hz = rr.Numerator as f64 / rr.Denominator.max(1) as f64;

        // Shader + resources.
        let mut blob: Option<ID3DBlob> = None;
        let mut err: Option<ID3DBlob> = None;
        let c = D3DCompile(
            SHADER.as_ptr() as _,
            SHADER.len(),
            PCSTR::null(),
            None,
            None,
            s!("main"),
            s!("cs_5_0"),
            0,
            0,
            &mut blob,
            Some(&mut err),
        );
        if let Err(e) = c {
            let msg = err
                .map(|b| {
                    String::from_utf8_lossy(std::slice::from_raw_parts(
                        b.GetBufferPointer() as *const u8,
                        b.GetBufferSize(),
                    ))
                    .to_string()
                })
                .unwrap_or_default();
            return Err(windows::core::Error::new(e.code(), msg));
        }
        let blob = blob.unwrap();
        let bytes =
            std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize());
        let mut cs = None;
        dev.CreateComputeShader(bytes, None, Some(&mut cs))?;
        let cs = cs.unwrap();

        let mut uav_buf = None;
        dev.CreateBuffer(
            &D3D11_BUFFER_DESC {
                ByteWidth: 32,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_UNORDERED_ACCESS.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS.0 as u32,
                StructureByteStride: 0,
            },
            None,
            Some(&mut uav_buf),
        )?;
        let uav_buf = uav_buf.unwrap();
        let mut uav = None;
        dev.CreateUnorderedAccessView(
            &uav_buf,
            Some(&D3D11_UNORDERED_ACCESS_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D11_UAV_DIMENSION_BUFFER,
                Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Buffer: D3D11_BUFFER_UAV {
                        FirstElement: 0,
                        NumElements: 8,
                        Flags: D3D11_BUFFER_UAV_FLAG_RAW.0 as u32,
                    },
                },
            }),
            Some(&mut uav),
        )?;
        let uav = uav.unwrap();

        let q = |kind: D3D11_QUERY| -> windows::core::Result<ID3D11Query> {
            let mut o = None;
            dev.CreateQuery(
                &D3D11_QUERY_DESC {
                    Query: kind,
                    MiscFlags: 0,
                },
                Some(&mut o),
            )?;
            Ok(o.unwrap())
        };
        let mut slots = Vec::new();
        for _ in 0..RING {
            let mut result = None;
            dev.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: 32,
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                    StructureByteStride: 0,
                },
                None,
                Some(&mut result),
            )?;
            let mut pixel = None;
            dev.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: 1,
                    Height: 1,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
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
                Some(&mut pixel),
            )?;
            slots.push(Slot {
                disjoint: q(D3D11_QUERY_TIMESTAMP_DISJOINT)?,
                t0: q(D3D11_QUERY_TIMESTAMP)?,
                t1: q(D3D11_QUERY_TIMESTAMP)?,
                t2: q(D3D11_QUERY_TIMESTAMP)?,
                result: result.unwrap(),
                pixel: pixel.unwrap(),
                seq: None,
            });
        }
        let mut cur: Option<(ID3D11Texture2D, ID3D11ShaderResourceView)> = None;
        let mut reference: Option<(ID3D11Texture2D, ID3D11ShaderResourceView)> = None;

        let read_slot =
            |slot: &mut Slot, recs: &mut Vec<FrameRec>, wait: bool, late: &mut u64| -> bool {
                let Some(seq) = slot.seq else { return true };
                let mut dj = D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default();
                let (mut a, mut b, mut c) = (0u64, 0u64, 0u64);
                loop {
                    let ok = hr_getdata(
                        &ctx,
                        &slot.disjoint,
                        &mut dj as *mut _ as _,
                        std::mem::size_of_val(&dj) as u32,
                    ) && hr_getdata(&ctx, &slot.t0, &mut a as *mut _ as _, 8)
                        && hr_getdata(&ctx, &slot.t1, &mut b as *mut _ as _, 8)
                        && hr_getdata(&ctx, &slot.t2, &mut c as *mut _ as _, 8);
                    if ok {
                        break;
                    }
                    if !wait {
                        *late += 1;
                        return false;
                    }
                    std::thread::sleep(Duration::from_micros(200));
                }
                let r = &mut recs[seq];
                if !dj.Disjoint.as_bool() && dj.Frequency > 0 {
                    let f = dj.Frequency as f64;
                    r.gpu_copy_us = Some(b.saturating_sub(a) as f64 * 1e6 / f);
                    if compare {
                        r.gpu_compare_us = Some(c.saturating_sub(b) as f64 * 1e6 / f);
                    }
                }
                let flags = if wait {
                    0
                } else {
                    D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32
                };
                let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                if compare
                    && ctx
                        .Map(&slot.result, 0, D3D11_MAP_READ, flags, Some(&mut m))
                        .is_ok()
                {
                    r.mismatch = Some(*(m.pData as *const u32));
                    ctx.Unmap(&slot.result, 0);
                }
                let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                if ctx
                    .Map(&slot.pixel, 0, D3D11_MAP_READ, flags, Some(&mut m))
                    .is_ok()
                {
                    let p = std::slice::from_raw_parts(m.pData as *const u8, 4); // B G R A
                    if p[0] == 0xC0 {
                        r.counter = Some(p[2] as u32 | (p[1] as u32) << 8);
                    }
                    ctx.Unmap(&slot.pixel, 0);
                }
                slot.seq = None;
                true
            };

        start.wait();
        let t_end = Instant::now() + Duration::from_secs(seconds);
        let mut n = 0usize;
        while Instant::now() < t_end {
            let mut fi = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            let t0 = qpc_us();
            match dupl.AcquireNextFrame(100, &mut fi, &mut resource) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => continue,
                Err(e) => return Err(e),
            }
            let t1 = qpc_us();
            if fi.LastPresentTime == 0 {
                pointer_only += 1;
                dupl.ReleaseFrame()?;
                continue;
            }
            let tex: ID3D11Texture2D = resource.unwrap().cast()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            native = [desc.Width, desc.Height];
            if cur.is_none() {
                let mk =
                    || -> windows::core::Result<(ID3D11Texture2D, ID3D11ShaderResourceView)> {
                        let d = D3D11_TEXTURE2D_DESC {
                            Usage: D3D11_USAGE_DEFAULT,
                            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                            CPUAccessFlags: 0,
                            MiscFlags: 0,
                            MipLevels: 1,
                            ArraySize: 1,
                            SampleDesc: DXGI_SAMPLE_DESC {
                                Count: 1,
                                Quality: 0,
                            },
                            ..desc
                        };
                        let mut t = None;
                        dev.CreateTexture2D(&d, None, Some(&mut t))?;
                        let t = t.unwrap();
                        let mut v = None;
                        dev.CreateShaderResourceView(&t, None, Some(&mut v))?;
                        Ok((t, v.unwrap()))
                    };
                cur = Some(mk()?);
                reference = Some(mk()?);
                ctx.CopyResource(&reference.as_ref().unwrap().0, &tex);
            }
            let k = n % RING;
            if slots[k].seq.is_some() {
                // Should have been read LAG frames ago; force it now.
                read_slot(&mut slots[k], &mut recs, true, &mut late);
            }
            let (ct, cv) = cur.as_ref().unwrap();
            let slot = &slots[k];
            ctx.Begin(&slot.disjoint);
            ctx.End(&slot.t0);
            ctx.CopyResource(ct, &tex);
            ctx.CopySubresourceRegion(
                &slot.pixel,
                0,
                0,
                0,
                0,
                &tex,
                0,
                Some(&D3D11_BOX {
                    left: desc.Width / 2,
                    top: desc.Height / 2,
                    front: 0,
                    right: desc.Width / 2 + 1,
                    bottom: desc.Height / 2 + 1,
                    back: 1,
                }),
            );
            ctx.End(&slot.t1);
            if compare {
                ctx.ClearUnorderedAccessViewUint(&uav, &[0; 4]);
                ctx.CSSetShader(&cs, None);
                ctx.CSSetShaderResources(
                    0,
                    Some(&[
                        Some(cv.clone()),
                        Some(reference.as_ref().unwrap().1.clone()),
                    ]),
                );
                ctx.CSSetUnorderedAccessViews(0, 1, Some(&Some(uav.clone())), None);
                ctx.Dispatch(desc.Width.div_ceil(16), desc.Height.div_ceil(16), 1);
                ctx.CSSetShaderResources(0, Some(&[None, None]));
                ctx.CSSetUnorderedAccessViews(0, 1, Some(&None), None);
                ctx.CopyResource(&slot.result, &uav_buf);
            }
            ctx.End(&slot.t2);
            ctx.End(&slot.disjoint);
            ctx.Flush();
            dupl.ReleaseFrame()?;
            let t2 = qpc_us();
            recs.push(FrameRec {
                seq: n as u64,
                acquire_qpc_us: t1,
                last_present_qpc_us: planor_rec::util::ticks_to_us(
                    fi.LastPresentTime,
                    planor_rec::util::qpc_frequency(),
                ),
                accumulated: fi.AccumulatedFrames,
                acquire_wait_us: t1 - t0,
                cpu_submit_us: t2 - t1,
                ..Default::default()
            });
            slots[k].seq = Some(n);
            if n >= LAG {
                let j = (n - LAG) % RING;
                read_slot(&mut slots[j], &mut recs, false, &mut late);
            }
            n += 1;
        }
        for s in slots.iter_mut() {
            read_slot(s, &mut recs, true, &mut late);
        }
        Ok(())
    })();
    stop.store(true, Ordering::Relaxed);
    if let Err(e) = res {
        errors.push(format!("{e} [0x{:08X}]", e.code().0 as u32));
    }
    let period_ms = if refresh_hz > 0.0 {
        1000.0 / refresh_hz
    } else {
        16.67
    };
    let gaps: Vec<f64> = recs
        .windows(2)
        .map(|w| (w[1].last_present_qpc_us - w[0].last_present_qpc_us) as f64 / 1000.0)
        .collect();
    let mut steps = std::collections::BTreeMap::new();
    let mut prev: Option<u32> = None;
    for r in &recs {
        if let Some(c) = r.counter {
            if let Some(p) = prev {
                *steps.entry(c.wrapping_sub(p) & 0xFFFF).or_insert(0) += 1;
            }
            prev = Some(c);
        }
    }
    let summary = MonitorSummary {
        index: info.index,
        device: info.device.clone(),
        rect: [info.rect.x, info.rect.y, info.rect.w, info.rect.h],
        native,
        rotation,
        refresh_hz,
        image_frames: recs.len(),
        pointer_only,
        // The first two acquisitions carry the backlog since DuplicateOutput: warm-up, not misses.
        presents_total: recs.iter().skip(2).map(|r| r.accumulated as u64).sum(),
        missed_frames: recs
            .iter()
            .skip(2)
            .map(|r| r.accumulated.saturating_sub(1) as u64)
            .sum(),
        max_accumulated: recs
            .iter()
            .skip(2)
            .map(|r| r.accumulated)
            .max()
            .unwrap_or(0),
        gaps_over_1_5x: gaps.iter().filter(|g| **g > period_ms * 1.5).count(),
        present_gap_ms: pct(gaps),
        counter_steps: steps,
        acquire_wait_ms: pct(recs
            .iter()
            .map(|r| r.acquire_wait_us as f64 / 1000.0)
            .collect()),
        cpu_submit_ms: pct(recs
            .iter()
            .map(|r| r.cpu_submit_us as f64 / 1000.0)
            .collect()),
        gpu_copy_ms: pct(recs
            .iter()
            .filter_map(|r| r.gpu_copy_us.map(|v| v / 1000.0))
            .collect()),
        gpu_compare_ms: pct(recs
            .iter()
            .filter_map(|r| r.gpu_compare_us.map(|v| v / 1000.0))
            .collect()),
        readbacks_late: late,
        readbacks_missing: recs.iter().filter(|r| r.gpu_copy_us.is_none()).count(),
        painter_frames: painter_frames.load(Ordering::Relaxed),
        errors,
    };
    (summary, recs)
}

fn capture_name(buf: &[u16]) -> String {
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..n])
}

#[derive(Serialize)]
struct Report {
    seconds: u64,
    compare: bool,
    drive: bool,
    monitors: Vec<MonitorSummary>,
}

fn main() {
    capture::dpi_aware();
    planor_rec::util::run_at_full_speed();
    let seconds: u64 = arg("--seconds").and_then(|s| s.parse().ok()).unwrap_or(20);
    let compare = flag("--compare");
    let drive_on = flag("--drive");
    let out = arg("--out").unwrap_or_else(|| "feas.json".into());
    let monitors = capture::monitors().expect("monitors");
    if flag("--baseline") {
        // Same Planor drive for the same time, no painter and no capture: the reference for P2's Planor impact.
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let d = std::thread::spawn(move || drive(&s));
        std::thread::sleep(Duration::from_secs(seconds));
        stop.store(true, Ordering::Relaxed);
        let _ = d.join();
        println!("{{\"baseline\": true, \"seconds\": {seconds}}}");
        return;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let start = Arc::new(Barrier::new(monitors.len() + 1));
    let mut painters = Vec::new();
    let mut threads = Vec::new();
    for m in &monitors {
        let frames = Arc::new(AtomicU64::new(0));
        let size = 256;
        let (x, y) = (
            m.rect.x + m.rect.w / 2 - size / 2,
            m.rect.y + m.rect.h / 2 - size / 2,
        );
        let (s2, f2) = (stop.clone(), frames.clone());
        painters.push(std::thread::spawn(move || {
            painter::run(x, y, size, &s2, &f2)
        }));
        let (info, st, sp, fr) = (m.clone(), start.clone(), stop.clone(), frames.clone());
        threads.push(std::thread::spawn(move || {
            monitor_thread(info, seconds, compare, st, sp, fr)
        }));
    }
    std::thread::sleep(Duration::from_millis(500)); // painters visible before capture starts
    let driver = drive_on.then(|| {
        let s = stop.clone();
        std::thread::spawn(move || drive(&s))
    });
    start.wait();
    let mut sums = Vec::new();
    let csv_base = out.trim_end_matches(".json").to_string();
    for t in threads {
        let (s, recs) = t.join().unwrap();
        let mut csv = String::from(
            "seq,acquire_qpc_us,last_present_qpc_us,accumulated,acquire_wait_us,cpu_submit_us,gpu_copy_us,gpu_compare_us,mismatch,counter\n",
        );
        for r in &recs {
            csv += &format!(
                "{},{},{},{},{},{},{},{},{},{}\n",
                r.seq,
                r.acquire_qpc_us,
                r.last_present_qpc_us,
                r.accumulated,
                r.acquire_wait_us,
                r.cpu_submit_us,
                r.gpu_copy_us.map(|v| format!("{v:.1}")).unwrap_or_default(),
                r.gpu_compare_us
                    .map(|v| format!("{v:.1}"))
                    .unwrap_or_default(),
                r.mismatch.map(|v| v.to_string()).unwrap_or_default(),
                r.counter.map(|v| v.to_string()).unwrap_or_default()
            );
        }
        let _ = std::fs::write(format!("{csv_base}-m{}.csv", s.index), csv);
        sums.push(s);
    }
    stop.store(true, Ordering::Relaxed);
    for p in painters {
        let _ = p.join();
    }
    if let Some(d) = driver {
        let _ = d.join();
    }
    let report = Report {
        seconds,
        compare,
        drive: drive_on,
        monitors: sums,
    };
    let json = serde_json::to_string_pretty(&report).unwrap();
    std::fs::write(&out, &json).unwrap();
    println!("{json}");
}
