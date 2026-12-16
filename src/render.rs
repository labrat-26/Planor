use super::*;
use planor::Rect;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::{Deref, DerefMut},
    sync::OnceLock,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation as F,
        Graphics::{
            Direct2D::{Common::*, *},
            Direct3D::*,
            Direct3D11::*,
            DirectComposition::*,
            Dxgi::{Common::*, *},
        },
    },
    core::Interface,
};
use windows_sys::Win32::{
    Graphics::Dwm::*, System::LibraryLoader::GetModuleHandleW, UI::WindowsAndMessaging::*,
};
#[derive(Clone)]
pub struct Tile {
    pub pinned: bool,
    /// A stack member hidden behind the visible peek: placed (parked) but never drawn.
    pub hidden: bool,
    /// Where this tile may be drawn: the strip's area. A deck member beyond the column is clipped to it,
    /// so it never paints over the taskbar.
    pub bound: Rect,
    pub fullscreen: bool,
    /// OS frame sampled via the backend for fullscreen tiles (#80); keeps render free of win32 calls.
    pub os_frame: Option<Rect>,
    pub preview: bool,
    pub id: isize,
    pub rect: Rect,
    pub monitor: String,
    pub color: Option<u32>,
    pub cookie: usize,
    pub cover: Option<Instant>,
}
/// Apply asynchronous window placement only while its scene is current. Test mode can add a
/// deterministic 20–50 ms delay to expose stale placement and handoff races without changing
/// production timing.
fn rescue_retry_due(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|at| now.saturating_duration_since(at) >= Duration::from_millis(150))
}

fn async_place_jitter_ms(epoch: u64, items: &[(isize, Rect)]) -> u64 {
    let key = items.iter().fold(epoch, |acc, (id, rect)| {
        acc.wrapping_mul(31)
            .wrapping_add(*id as u64)
            .wrapping_add(rect.x as u64)
            .wrapping_add(rect.y as u64)
    });
    20 + key % 31
}

fn place_async_for_epoch(epoch: u64, items: &[(isize, Rect)]) {
    use std::sync::atomic::Ordering;
    if crate::fault::is(crate::fault::Fault::AsyncPlaceJitter) {
        std::thread::sleep(Duration::from_millis(async_place_jitter_ms(epoch, items)));
    }
    if EPOCH.load(Ordering::Acquire) == epoch {
        win32::place_async(items);
    }
}

pub struct Scene {
    pub epoch: u64,
    pub input: Option<Instant>,
    pub input_qpc_us: Option<i64>,
    pub diagnostics: bool,
    pub monitors: std::sync::Arc<[(String, Rect, Rect)]>,
    pub tiles: Vec<Tile>,
    pub duration: u64,
    pub spring: bool,
    pub width: f32,
    pub radius: f32,
    /// Rectangles of unmanaged app windows (desktop coordinates): cut out of the overlay.
    pub holes: std::sync::Arc<[Rect]>,
    /// How long ago `holes` was computed, µs (holes refresh at most every 150 ms during live scrolls).
    pub holes_age_us: i64,
    /// Non-interactive animated SVG guidance cue shown during drag gestures (#112, #113, #115).
    pub cue: Option<crate::cue::GestureCue>,
    /// Border of the window being carried (screen rect of its live frame, colour): it is a real window with a hole
    /// in the overlay, so it has no tile; its border is drawn just outside the frame so the hole does not cut it.
    pub drag_border: Option<(Rect, u32)>,
    /// What caused this scene (scroll, drag_reflow, open_close, stack_switch, resize, ...): animation frame
    /// timings are reported per action.
    pub action: &'static str,
    /// Driven by the fingers (or the momentum after them): windows that move are drawn as DWM thumbnails
    /// and their real windows parked, so no app has to move or repaint 60+ times a second. A scene that is
    /// not live puts the real windows back.
    pub live: bool,
    /// When true, `apply_placements` must run OS placement even if `action == "idle"` (e.g. newborn
    /// snap-back, cancelled drag, or reload).
    pub force_place: bool,
    /// Window animations Planor draws itself (open, close, minimize, restore, full screen): each is a snapshot of
    /// the window scaled, moved and faded on the GPU over the scene's duration. Empty when none play.
    pub sprites: Vec<planor::anim::Sprite>,
    /// #190: opacity of the dragged window only (0.2..1, default 0.85). Every other Planor-drawn
    /// window stays fully opaque.
    pub drag_opacity: f32,
    /// Id of the window currently carried by a mouse or touchpad drag (`None` otherwise): the only
    /// window that may be drawn at `drag_opacity`.
    pub dragged_id: Option<isize>,
    /// #202/#208/#209: honour Windows/Planor reduced motion (static visuals, no pulses or shimmers).
    pub reduced_motion: bool,
    /// #208: white insertion bar between target slot edges / monitor edge during drag and group mode.
    pub slot_bar: Option<crate::cue::SlotBar>,
    /// #206: live shadow copies of the stack layout while a drag is held still.
    pub shadow_preview: Vec<ShadowTile>,
}

/// One live shadow copy of a window in the hold preview (#206): screen rect, window id and opacity.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShadowTile {
    pub id: isize,
    /// Recovery cookie of the window: the capture source key is `(id, cookie)`.
    pub cookie: usize,
    pub rect: Rect,
    /// True only for the copy of the dragged window itself (drawn at `drag_opacity`).
    pub dragged: bool,
    /// `drag_opacity` for the dragged copy, 1.0 for every other window's copy.
    pub opacity: f32,
}
pub enum Message {
    Scene(Scene),
    /// Holes, tile border colour, and gesture-cue patch that must not interrupt an in-flight
    /// animation or `open_close` handoff (no new epoch, no motion reset).
    OverlayUpdate {
        seq: u64,
        #[cfg_attr(not(test), allow(dead_code))]
        update_id: u64,
        holes: std::sync::Arc<[Rect]>,
        colors: Vec<(isize, Option<u32>)>,
        cue: Option<crate::cue::GestureCue>,
        drag_border: Option<(Rect, u32)>,
        slot_bar: Option<crate::cue::SlotBar>,
        shadow_preview: Vec<ShadowTile>,
    },
    /// Monitors (name, bounds) to build overlay hosts for ahead of the first scene.
    Warm(Vec<(String, Rect)>),
    Clear(crossbeam_channel::Sender<()>),
    Stop(crossbeam_channel::Sender<()>),
}
/// Apply an `OverlayUpdate` patch in-place to `scene` without altering epoch, action, duration,
/// or tile geometry.
pub(crate) fn apply_overlay_update(
    scene: &mut Scene,
    holes: std::sync::Arc<[Rect]>,
    colors: &[(isize, Option<u32>)],
    cue: Option<crate::cue::GestureCue>,
    slot_bar: Option<crate::cue::SlotBar>,
    shadow_preview: Vec<ShadowTile>,
) {
    scene.holes = holes;
    scene.cue = cue;
    scene.slot_bar = slot_bar;
    scene.shadow_preview = shadow_preview;
    for tile in &mut scene.tiles {
        if let Some(&(_, c)) = colors.iter().find(|&&(id, _)| id == tile.id) {
            tile.color = c;
        }
    }
}
// The overlay is WS_EX_TRANSPARENT: every click falls through to whatever is underneath (the taskbar
// included). WM_NCHITTEST/HTTRANSPARENT cannot do this: it only passes clicks to windows owned by the
// same thread, so a topmost overlay swallowed clicks meant for explorer.exe's taskbar. Peek clicks are
// caught by the low-level mouse hook in win32.rs, which reads the rectangles published in `win32::PEEKS`.
unsafe extern "system" fn proc(h: HWND, m: u32, w: usize, l: isize) -> isize {
    // DirectComposition owns the overlay surface; suppress GDI background erases so
    // ShowWindow / SetWindowRgn never flash a solid brush over the monitor.
    if m == WM_ERASEBKGND {
        return 1;
    }
    unsafe { DefWindowProcW(h, m, w, l) }
}
use windows::{
    Graphics::{
        Capture::*,
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
    },
    Win32::System::WinRT::{Direct3D11::*, Graphics::Capture::*},
};
/// Off-thread destructor for native handles whose `Drop` can block. `GraphicsCaptureSession::Close()`
/// and `Direct3D11CaptureFramePool::Close()` are synchronous WinRT calls; called on the render thread
/// (an STA, unlike the MTA capture worker that created them) they blocked for minutes in session 150
/// (incidents 244-248: `STALL render ... span=render.hosts` growing to 241 s while the render thread
/// sat in `host.pictures.retain`). `retire` only sends on an unbounded channel; workers block on
/// `recv` when idle. Two workers keep one wedged drop from starving the rest of the cleanup.
struct DropReaper<T: Send + 'static> {
    tx: crossbeam_channel::Sender<T>,
}
impl<T: Send + 'static> DropReaper<T> {
    fn new(threads: usize, name: &'static str) -> Self {
        let (tx, rx) = crossbeam_channel::unbounded::<T>();
        for i in 0..threads.max(1) {
            let rx = rx.clone();
            let _ = std::thread::Builder::new()
                .name(format!("{name}{i}"))
                .spawn(move || {
                    // The WGC objects were created on the MTA capture worker; close them on MTA too.
                    let _ = unsafe {
                        windows::Win32::System::Com::CoInitializeEx(
                            None,
                            windows::Win32::System::Com::COINIT_MULTITHREADED,
                        )
                    };
                    while let Ok(item) = rx.recv() {
                        let started = Instant::now();
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                            drop(item);
                        }));
                        let ms = started.elapsed().as_millis();
                        if ms >= 250 {
                            crate::diag::trace(format!(
                                "SLOW {name} drop: {ms} ms (worker thread, render not blocked)"
                            ));
                        }
                    }
                })
                .ok();
        }
        Self { tx }
    }
    fn retire(&self, item: T) {
        if let Err(crossbeam_channel::SendError(item)) = self.tx.send(item) {
            // No worker could be started: never drop blocking handles on the caller (render) thread.
            crate::diag::trace("drop reaper unavailable; retired handle left to process exit");
            std::mem::forget(item);
        }
    }
}
static CAPTURE_REAPER: OnceLock<DropReaper<SourceCore>> = OnceLock::new();
fn capture_reaper() -> &'static DropReaper<SourceCore> {
    CAPTURE_REAPER.get_or_init(|| DropReaper::new(2, "Planor.CaptureReap"))
}
/// Wraps a value whose drop must happen on `reaper` instead of the thread that discards it. Used
/// for capture source results travelling through channels: a queued or failed delivery dropped by
/// receiver disconnect, send failure or render-state teardown retires its WGC core through
/// `CAPTURE_REAPER`; it is never closed on the render thread. Generic so the drop paths are tested.
struct ReapOnDrop<T: Send + 'static> {
    value: Option<T>,
    reaper: &'static DropReaper<T>,
}
impl<T: Send + 'static> ReapOnDrop<T> {
    fn new(value: T, reaper: &'static DropReaper<T>) -> Self {
        Self {
            value: Some(value),
            reaper,
        }
    }
    /// Claim the value for the current thread; dropping the wrapper afterwards does not reap it.
    fn take(&mut self) -> Option<T> {
        self.value.take()
    }
}
impl<T: Send + 'static> Drop for ReapOnDrop<T> {
    fn drop(&mut self) {
        if let Some(value) = self.value.take() {
            self.reaper.retire(value);
        }
    }
}
/// WGC handles of one capture source: the only part whose destruction can block, so the only part
/// handed to `CAPTURE_REAPER`. It must hold no Direct2D or D3D resource (see `Source`).
struct SourceCore {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    winrt: IDirect3DDevice,
    size: windows::Graphics::SizeInt32,
    hwnd: isize,
}
// The frame pool is free-threaded and the capture session is agile, so the core can cross from the
// MTA capture worker to the render thread and on to the reaper.
unsafe impl Send for SourceCore {}
impl Drop for SourceCore {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}
/// Render-thread-owned picture of a capture source. `bitmap` is created from the render thread's
/// single-threaded Direct2D device context (`D2D1_FACTORY_TYPE_SINGLE_THREADED`) and wraps `copy`,
/// which live frames are copied into in place. Both belong to that render thread: `bitmap` must be
/// released before `copy`, and both before `SourceCore` goes to the background WGC reaper.
struct Source {
    core: std::mem::ManuallyDrop<SourceCore>,
    bitmap: Option<ID2D1Bitmap1>,
    /// The GPU texture `bitmap` wraps; live frames are copied into it in place.
    copy: Option<ID3D11Texture2D>,
    /// `Source` owns a Direct2D bitmap on the single-threaded render context: never send it across
    /// threads. Only `SourceCore` crosses to the render thread from the capture worker.
    _render_thread_only: std::marker::PhantomData<*const ()>,
}
/// Release the render-thread-owned picture on this thread, then hand the WGC core to the reaper
/// (non-blocking send). Generic so the ordering and drop threads are tested without GPU objects.
fn retire_source<P, C>(picture: P, core: C, reaper: &DropReaper<C>)
where
    C: Send + 'static,
{
    drop(picture);
    reaper.retire(core);
}
impl Drop for Source {
    fn drop(&mut self) {
        // Direct2D release must stay on the render thread; only the WGC handles go to the reaper.
        // A tuple drops left to right: `bitmap` (which wraps `copy`) before its texture.
        let picture = (self.bitmap.take(), self.copy.take());
        let core = unsafe { std::mem::ManuallyDrop::take(&mut self.core) };
        retire_source(picture, core, capture_reaper());
    }
}
impl Deref for Source {
    type Target = SourceCore;
    fn deref(&self) -> &SourceCore {
        &self.core
    }
}
impl DerefMut for Source {
    fn deref_mut(&mut self) -> &mut SourceCore {
        &mut self.core
    }
}
impl SourceCore {
    /// Create the WGC frame pool and capture session. Called on the MTA capture worker; the core is
    /// handed to the render thread, which owns its Direct2D picture.
    fn new(id: isize, gpu: &ID3D11Device) -> windows::core::Result<Self> {
        unsafe {
            let factory: IGraphicsCaptureItemInterop =
                windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
            let item: GraphicsCaptureItem = factory.CreateForWindow(F::HWND(id as _))?;
            let size = item.Size()?;
            let dx: IDXGIDevice = gpu.cast()?;
            let winrt: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dx)?.cast()?;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &winrt,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                size,
            )?;
            let session = pool.CreateCaptureSession(&item)?;
            let _ = session.SetIsCursorCaptureEnabled(false);
            let _ = session.SetIsBorderRequired(false);
            session.StartCapture()?;
            Ok(SourceCore {
                pool,
                session,
                winrt,
                size,
                hwnd: id,
            })
        }
    }
}
impl Source {
    /// Wrap a core built on the capture worker. Only the render thread builds a `Source`, so every
    /// `bitmap`/`copy` it allocates is released on that same thread in `Drop`.
    fn from_core(core: SourceCore) -> Self {
        Self {
            core: std::mem::ManuallyDrop::new(core),
            bitmap: None,
            copy: None,
            _render_thread_only: std::marker::PhantomData,
        }
    }
    fn update(&mut self, surface: &Surface, after: i64) -> windows::core::Result<()> {
        unsafe {
            let mut newest = None;
            for _ in 0..2 {
                match self.pool.TryGetNextFrame() {
                    Ok(f) => newest = Some(f),
                    Err(_) => break,
                }
            }
            let Some(frame) = newest else {
                if self.bitmap.is_none() {
                    // A window that is not repainting gives WGC nothing to deliver: ask it for one paint.
                    windows_sys::Win32::Graphics::Gdi::RedrawWindow(
                        self.hwnd as _,
                        std::ptr::null(),
                        std::ptr::null_mut(),
                        windows_sys::Win32::Graphics::Gdi::RDW_INVALIDATE
                            | windows_sys::Win32::Graphics::Gdi::RDW_ALLCHILDREN,
                    );
                }
                return Ok(());
            };
            if frame.SystemRelativeTime()?.Duration < after {
                frame.Close()?;
                return Ok(());
            }
            let size = frame.ContentSize()?;
            if size.Width != self.size.Width || size.Height != self.size.Height {
                frame.Close()?;
                if size.Width > 0 && size.Height > 0 {
                    self.pool.Recreate(
                        &self.winrt,
                        DirectXPixelFormat::B8G8R8A8UIntNormalized,
                        2,
                        size,
                    )?;
                    self.size = size
                }
                return Ok(());
            }
            self.store(surface, frame)
        }
    }
    /// Refresh the picture of a window that is moving (scroll, drag, open/close) so its stand-in keeps
    /// playing instead of freezing on the frame captured when the motion started. Only a frame of the
    /// same size as the current picture is taken (copied in place, no allocation); a resize is left to
    /// the settled path, which keeps the origin-size picture for the length of the motion.
    fn update_live(&mut self, surface: &Surface) -> windows::core::Result<bool> {
        unsafe {
            let (Some(copy), Some(_)) = (&self.copy, &self.bitmap) else {
                return Ok(false);
            };
            let mut newest = None;
            for _ in 0..2 {
                match self.pool.TryGetNextFrame() {
                    Ok(f) => newest = Some(f),
                    Err(_) => break,
                }
            }
            let Some(frame) = newest else {
                return Ok(false);
            };
            // The pool's buffers keep the size the pool was created with: after the window resizes, the
            // frame texture still matches the picture while only `ContentSize` tells the content changed,
            // so comparing textures alone would copy a cropped picture or one with a blank band (#108
            // review M1). Resize the pool like `update` and keep the current picture until the settled
            // path stores a frame of the new size.
            let content = frame.ContentSize()?;
            let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
            let tex: ID3D11Texture2D = access.GetInterface()?;
            let (mut got, mut have) = (
                D3D11_TEXTURE2D_DESC::default(),
                D3D11_TEXTURE2D_DESC::default(),
            );
            tex.GetDesc(&mut got);
            copy.GetDesc(&mut have);
            let action = live_frame_action(
                (content.Width, content.Height),
                (self.size.Width, self.size.Height),
                (got.Width, got.Height),
                (have.Width, have.Height),
                got.Format == have.Format,
            );
            if action == LiveFrame::Copy {
                surface.gpu.GetImmediateContext()?.CopyResource(copy, &tex);
            }
            frame.Close()?;
            if action == LiveFrame::Resize {
                self.pool.Recreate(
                    &self.winrt,
                    DirectXPixelFormat::B8G8R8A8UIntNormalized,
                    2,
                    content,
                )?;
                self.size = content;
            }
            Ok(action == LiveFrame::Copy)
        }
    }
    unsafe fn store(
        &mut self,
        surface: &Surface,
        frame: Direct3D11CaptureFrame,
    ) -> windows::core::Result<()> {
        unsafe {
            let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
            let tex: ID3D11Texture2D = access.GetInterface()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            // Live updates (every drawn frame while windows move): copy into the texture the bitmap
            // already wraps when the size still matches, so a frame costs one GPU copy and no
            // allocation. The bitmap shows the new pixels without being recreated.
            if let Some(copy) = &self.copy {
                let mut have = D3D11_TEXTURE2D_DESC::default();
                copy.GetDesc(&mut have);
                if have.Width == desc.Width
                    && have.Height == desc.Height
                    && have.Format == desc.Format
                {
                    surface.gpu.GetImmediateContext()?.CopyResource(copy, &tex);
                    frame.Close()?;
                    if self.bitmap.is_none() {
                        // The picture was dropped (stale or rejected blank capture): wrap the same texture again.
                        let dx: IDXGISurface = copy.cast()?;
                        self.bitmap = Some(surface.context.CreateBitmapFromDxgiSurface(&dx, None)?);
                    }
                    return Ok(());
                }
            }
            desc.Usage = D3D11_USAGE_DEFAULT;
            desc.CPUAccessFlags = 0;
            desc.MiscFlags = 0;
            desc.BindFlags =
                D3D11_BIND_SHADER_RESOURCE.0 as u32 | D3D11_BIND_RENDER_TARGET.0 as u32;
            let mut copy = None;
            surface.gpu.CreateTexture2D(&desc, None, Some(&mut copy))?;
            let copy = copy.unwrap();
            surface.gpu.GetImmediateContext()?.CopyResource(&copy, &tex);
            frame.Close()?;
            let dx: IDXGISurface = copy.cast()?;
            self.bitmap = Some(surface.context.CreateBitmapFromDxgiSurface(&dx, None)?);
            self.copy = Some(copy);
            Ok(())
        }
    }
    /// True when every probe pixel of `texture` is pure black (R=G=B=0): an uninitialized or
    /// unpainted capture surface, the frame WGC can deliver first for a window parked off-screen
    /// before it has painted (N-082, incident 366). One 1x1 copy per probe point into a tiny
    /// staging texture, read back once; only used for an opening sprite that is not confirmed
    /// painted yet, so no per-frame cost on settled windows.
    fn picture_is_blank_black(gpu: &ID3D11Device, texture: &ID3D11Texture2D) -> bool {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            if desc.Width < 2 || desc.Height < 2 || desc.SampleDesc.Count != 1 {
                return false;
            }
            let axis = BLANK_PROBE_AXIS as u32;
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: axis,
                Height: axis,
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
            };
            let mut staging = None;
            if gpu
                .CreateTexture2D(&staging_desc, None, Some(&mut staging))
                .is_err()
            {
                return false;
            }
            let Some(staging) = staging else {
                return false;
            };
            let Ok(ctx) = gpu.GetImmediateContext() else {
                return false;
            };
            for (i, (x, y)) in blank_probe_points(desc.Width as i32, desc.Height as i32)
                .into_iter()
                .enumerate()
            {
                let src = D3D11_BOX {
                    left: x as u32,
                    top: y as u32,
                    front: 0,
                    right: x as u32 + 1,
                    bottom: y as u32 + 1,
                    back: 1,
                };
                ctx.CopySubresourceRegion(
                    &staging,
                    0,
                    (i as u32) % axis,
                    (i as u32) / axis,
                    0,
                    texture,
                    0,
                    Some(&src),
                );
            }
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            if ctx
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .is_err()
            {
                return false;
            }
            let mut all_black = true;
            for gy in 0..axis as usize {
                let row = (mapped.pData as *const u8).add(gy * mapped.RowPitch as usize);
                for gx in 0..axis as usize {
                    let px = row.add(gx * 4);
                    if *px != 0 || *px.add(1) != 0 || *px.add(2) != 0 {
                        all_black = false;
                    }
                }
            }
            ctx.Unmap(&staging, 0);
            all_black
        }
    }
}
struct SharedDevices {
    generation: u64,
    gpu: ID3D11Device,
    dev: IDCompositionDevice,
    d2d: ID2D1Device,
}
thread_local! {
    /// One D3D11 device (with its DirectComposition and Direct2D devices) for the render thread's lifetime.
    /// It used to be one per overlay host, created again on every display change; the old devices were
    /// never fully released (240 AMD driver threads, +500 MB RAM, +700 MB VRAM, +10k handles per display
    /// blip in the user's daemon). Hosts now only make their own target, surface and context.
    static SHARED: std::cell::RefCell<Option<SharedDevices>> =
        const { std::cell::RefCell::new(None) };
    static SHARED_GEN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}
pub(crate) fn should_reset_shared_device(current_gen: Option<u64>, dead_gen: u64) -> bool {
    current_gen == Some(dead_gen)
}
/// Production invalidation decision for multi-host GPU resets: resets `shared_gen` at most once
/// for `dead_gen` and clears every host currently bound to `dead_gen` (including `D2DERR_RECREATE_TARGET`
/// where `GetDeviceRemovedReason` is still `OK`).
pub(crate) fn plan_device_invalidation(
    shared_gen: &mut Option<u64>,
    host_gens: &mut [Option<u64>],
    dead_gen: u64,
) -> bool {
    let reset = should_reset_shared_device(*shared_gen, dead_gen);
    if reset {
        *shared_gen = None;
    }
    for g in host_gens {
        if *g == Some(dead_gen) {
            *g = None;
        }
    }
    reset
}
pub(crate) fn bump_host_generation(host_generation: &mut u64, next_host_gen: &mut u64) {
    *host_generation = *next_host_gen;
    *next_host_gen += 1;
}
pub(crate) fn accept_source_delivery(host_generation: u64, job_generation: u64) -> bool {
    host_generation == job_generation
}
#[allow(clippy::too_many_arguments)]
fn record_visible_frame_state(
    last_draw: &mut DrawSig,
    want_visible: &mut bool,
    last_draw_valid: &mut bool,
    cue: Option<&CueDraw>,
    cards: &[CardDraw],
    lines: &[BorderLine],
    holes: &[Rect],
    width: f32,
    radius: f32,
    dpi: f32,
    has_pictures: bool,
    draw_succeeded: bool,
) {
    *want_visible = true;
    last_draw.set_from(cue, cards, lines, holes, width, radius, dpi);
    *last_draw_valid = draw_succeeded && !has_pictures;
}
fn clear_hidden_frame_state(
    last_draw: &mut DrawSig,
    want_visible: &mut bool,
    last_draw_valid: &mut bool,
    desired_rgn_holes: &mut Vec<Rect>,
) {
    *want_visible = false;
    last_draw.clear();
    *last_draw_valid = false;
    desired_rgn_holes.clear();
}
/// #67: turn the last settled scene into a static frame again. Windows are already where they belong, so it
/// repaints (and re-requests the WGC capture sources `Host::invalidate_gpu` dropped) without animating, going
/// live, or forcing OS placement.
pub(crate) fn idle_scene_from_settled(mut settled: Scene) -> Scene {
    settled.action = "idle";
    settled.duration = 0;
    settled.live = false;
    settled.force_place = false;
    settled.cue = None;
    settled.slot_bar = None;
    settled.shadow_preview.clear();
    settled.sprites.clear();
    settled
}
/// A redraw of the last live or cue-bearing scene (no new layout arrived): same epoch and layout,
/// no animation and no OS placement (its targets already match), preserving `live` and `cue`.
pub(crate) fn live_redraw_scene(mut settled: Scene) -> Scene {
    settled.action = "idle";
    settled.duration = 0;
    settled.force_place = false;
    settled.sprites.clear();
    settled
}
/// The frame an `OverlayUpdate` (holes, border colours, or gesture cue) re-arms from the settled
/// scene. Keeps `live` and `cue` intact without moving windows (#108 re-review F1, #112).
pub(crate) fn overlay_patched_settled_scene(mut settled: Scene) -> Scene {
    settled.action = "idle";
    settled.duration = 0;
    settled.force_place = false;
    settled.sprites.clear();
    settled
}
/// #67: whether a recovered surface needs the settled scene re-armed to rebuild its WGC pictures. A still-dead
/// device, a scene already queued, or no settled scene means there is nothing to do.
pub(crate) fn needs_scene_rearm(
    recovered: bool,
    dead_gen: Option<u64>,
    scene_queued: bool,
    has_settled: bool,
) -> bool {
    recovered && dead_gen.is_none() && !scene_queued && has_settled
}
fn should_draw_on_recovery(want_visible: bool, last_draw: &DrawSig) -> bool {
    want_visible && !last_draw.is_empty()
}
/// Reset `SHARED` only if it still holds `dead_gen`, so a multi-host device loss creates at most
/// one replacement D3D11 device per dead generation instead of one per monitor.
fn reset_shared_devices_if_generation(dead_gen: u64) -> bool {
    SHARED.with(|s| {
        let mut slot = s.borrow_mut();
        let mut current = slot.as_ref().map(|d| d.generation);
        let reset = plan_device_invalidation(&mut current, &mut [], dead_gen);
        if reset {
            *slot = None;
        }
        reset
    })
}
/// True if an HRESULT indicates a D3D11/DXGI/D2D device-lost or target-recreate condition.
pub(crate) fn is_device_lost_hr(code: i32) -> bool {
    const DXGI_ERROR_DEVICE_REMOVED: i32 = 0x887A_0005u32 as i32;
    const DXGI_ERROR_DEVICE_HUNG: i32 = 0x887A_0006u32 as i32;
    const DXGI_ERROR_DEVICE_RESET: i32 = 0x887A_0007u32 as i32;
    const DXGI_ERROR_DRIVER_INTERNAL_ERROR: i32 = 0x887A_0020u32 as i32;
    const D2DERR_RECREATE_TARGET: i32 = 0x8899_000Cu32 as i32;
    matches!(
        code,
        DXGI_ERROR_DEVICE_REMOVED
            | DXGI_ERROR_DEVICE_HUNG
            | DXGI_ERROR_DEVICE_RESET
            | DXGI_ERROR_DRIVER_INTERNAL_ERROR
            | D2DERR_RECREATE_TARGET
    )
}
/// The OS error code or HRESULT of a boxed Windows/GPU error, for the `exceptions.error_code` column.
fn error_code(err: &(dyn std::error::Error + 'static)) -> Option<i64> {
    if let Some(we) = err.downcast_ref::<windows::core::Error>() {
        return Some(we.code().0 as i64);
    }
    err.downcast_ref::<std::io::Error>()
        .and_then(|e| e.raw_os_error())
        .map(i64::from)
}
fn is_device_lost_error(err: &(dyn std::error::Error + 'static)) -> bool {
    if let Some(we) = err.downcast_ref::<windows::core::Error>()
        && is_device_lost_hr(we.code().0)
    {
        return true;
    }
    let msg = err.to_string();
    msg.contains("0x887A0005")
        || msg.contains("0x887A0006")
        || msg.contains("0x887A0007")
        || msg.contains("0x887A0020")
        || msg.contains("0x8899000C")
}
/// Bounded backoff for recreating a lost DirectComposition/D3D11 surface without spinning or log spam.
#[derive(Default, Debug, Clone)]
pub(crate) struct SurfaceRecovery {
    pub attempts: u32,
    pub next_retry: Option<Instant>,
    pub logged: bool,
}
impl SurfaceRecovery {
    pub(crate) fn retry_delay(attempt: u32) -> Duration {
        match attempt {
            0 => Duration::ZERO,
            1 => Duration::from_millis(250),
            2 => Duration::from_millis(500),
            3 => Duration::from_millis(1000),
            _ => Duration::from_millis(2000),
        }
    }
    pub(crate) fn can_try(&self, now: Instant) -> bool {
        self.next_retry.is_none_or(|t| now >= t)
    }
    /// Returns true if this failure should be logged (first failure in an outage).
    pub(crate) fn record_failure(&mut self, now: Instant) -> bool {
        self.attempts = self.attempts.saturating_add(1);
        self.next_retry = Some(now + Self::retry_delay(self.attempts));
        let first = !self.logged;
        self.logged = true;
        first
    }
    pub(crate) fn reset(&mut self) {
        self.attempts = 0;
        self.next_retry = None;
        self.logged = false;
    }
}
fn shared_devices() -> Result<(u64, ID3D11Device, IDCompositionDevice, ID2D1Device)> {
    SHARED.with(|s| {
        if let Some(d) = s.borrow().as_ref() {
            // A removed device (driver reset, GPU switch) is replaced instead of reused.
            if unsafe { d.gpu.GetDeviceRemovedReason() }.is_ok() {
                return Ok((d.generation, d.gpu.clone(), d.dev.clone(), d.d2d.clone()));
            }
        }
        let d = unsafe {
            let mut device = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                F::HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )?;
            let gpu = device.unwrap();
            let dx: IDXGIDevice = gpu.cast()?;
            let dev: IDCompositionDevice = DCompositionCreateDevice(&dx)?;
            let factory: ID2D1Factory1 =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let d2d = factory.CreateDevice(&dx)?;
            let generation = SHARED_GEN.with(|g| {
                let next = g.get().wrapping_add(1).max(1);
                g.set(next);
                next
            });
            SharedDevices {
                generation,
                gpu,
                dev,
                d2d,
            }
        };
        let out = (d.generation, d.gpu.clone(), d.dev.clone(), d.d2d.clone());
        *s.borrow_mut() = Some(d);
        Ok(out)
    })
}
/// D3D11 devices are free-threaded; the capture worker only uses this one to create its capture source.
struct SendDevice(ID3D11Device);
unsafe impl Send for SendDevice {}
#[derive(Clone, Copy, Debug, PartialEq)]
struct CardDraw {
    rect: Rect,
    spinner_alpha: f32,
    spinner_angle_rad: f32,
    /// Optional host-local clip rect when sliding out from underneath a neighbour tile.
    clip: Option<Rect>,
    /// True when this cover card slides out from underneath existing tiles (drawn before `pictures`).
    underneath: bool,
}
/// A tile border: its rectangle, colour, and the area it may paint in (#36), all in host-local pixels. The clip is
/// the tile's `bound` (the strip's work area): a grouped window's border is drawn around the whole window, which
/// can reach past the work area into the taskbar while it glides or while its deck is taller than the strip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BorderLine {
    pub rect: Rect,
    pub color: u32,
    pub clip: Rect,
    /// Borders for regular strip tiles paint behind opening/closing/minimizing sprites so a focused neighbour's
    /// border never slices through an overlapping sprite; sprite, card and drag borders paint above sprites.
    pub above_sprites: bool,
    /// True for borders belonging to an underneath opening/closing sprite or cover card: painted in the
    /// underneath pass (before `pictures` and stationary live-window clears) so they stay behind neighbours.
    pub underneath: bool,
}
/// #36: host-local border for `drawn` (screen) clipped to `bound` (screen): the rectangle is kept whole so the
/// rounded corners stay where they are, and only the part inside `bound` is painted.
/// The carried window's border is drawn on ONE monitor: the one holding the window's centre. A window straddling
/// monitors (or one whose frame grows when it crosses a DPI boundary) must not leave outline fragments on a
/// neighbouring screen.
/// #190: `animation.drag_opacity` belongs to the dragged window alone (clamped to its 0.2 floor).
/// Every other Planor-drawn window stays fully opaque: neighbours moving aside, carried group
/// members, open/close/minimize/fullscreen sprites, scroll stand-ins and the other hold-preview
/// copies never use the drag opacity, whatever the scene action is.
pub(crate) fn drag_only_opacity(dragged: bool, drag_opacity: f32) -> f32 {
    if dragged {
        drag_opacity.clamp(0.2, 1.0)
    } else {
        1.0
    }
}

/// Opacity of a Planor-drawn window stand-in or sprite in a scene. While `moving` (or drawn as a
/// live stand-in) only the dragged window (`dragged_id`) uses `drag_opacity`; every other window
/// stays fully opaque whatever the scene `action` is. At rest every window is fully opaque.
pub(crate) fn drawn_window_opacity(
    id: isize,
    dragged_id: Option<isize>,
    drag_opacity: f32,
    action: &str,
    moving: bool,
) -> f32 {
    let _ = action;
    if moving {
        drag_only_opacity(dragged_id == Some(id), drag_opacity)
    } else {
        1.0
    }
}

pub(crate) fn drag_border_belongs_here(frame: Rect, monitor: Rect) -> bool {
    let (cx, cy) = (frame.x + frame.w / 2, frame.y + frame.h / 2);
    cx >= monitor.x && cx < monitor.x + monitor.w && cy >= monitor.y && cy < monitor.y + monitor.h
}
pub(crate) fn border_line(drawn: Rect, color: u32, bound: Rect, host: Rect) -> BorderLine {
    border_line_layered(drawn, color, bound, host, false, false)
}
pub(crate) fn border_line_above(drawn: Rect, color: u32, bound: Rect, host: Rect) -> BorderLine {
    border_line_layered(drawn, color, bound, host, true, false)
}
pub(crate) fn border_line_underneath(
    drawn: Rect,
    color: u32,
    bound: Rect,
    host: Rect,
) -> BorderLine {
    border_line_layered(drawn, color, bound, host, false, true)
}
fn border_line_layered(
    drawn: Rect,
    color: u32,
    bound: Rect,
    host: Rect,
    above_sprites: bool,
    underneath: bool,
) -> BorderLine {
    let local = |r: Rect| Rect {
        x: r.x - host.x,
        y: r.y - host.y,
        ..r
    };
    BorderLine {
        rect: local(drawn),
        color,
        clip: local(bound),
        above_sprites,
        underneath,
    }
}
#[derive(Clone, Debug)]
struct CueDraw {
    /// Live pictures for the drop strip cells: (destination in host pixels, source rect, picture).
    pictures: Vec<(Rect, Rect, ID2D1Bitmap1)>,
    cue: crate::cue::GestureCue,
    host_origin: (i32, i32),
    world_holes: Vec<Rect>,
    phase_ms: u64,
    phase_bucket: u64,
}
#[derive(Clone, Default, PartialEq, Eq)]
struct DrawSig {
    cue: Option<(
        Rect,
        Option<Rect>,
        bool,
        crate::cue::CueInput,
        crate::cue::CueKind,
        u64,
    )>,
    cards: Vec<(Rect, u32, u32, Option<Rect>, bool)>,
    lines: Vec<BorderLine>,
    holes: Vec<Rect>,
    width_bits: u32,
    radius_bits: u32,
    dpi_bits: u32,
}
impl DrawSig {
    fn cue_key(
        c: &CueDraw,
    ) -> (
        Rect,
        Option<Rect>,
        bool,
        crate::cue::CueInput,
        crate::cue::CueKind,
        u64,
    ) {
        (
            c.cue.held_rect,
            c.cue.target_rect,
            c.cue.horizontal,
            c.cue.input,
            c.cue.kind,
            c.phase_bucket,
        )
    }
    #[allow(clippy::too_many_arguments)]
    fn matches(
        &self,
        cue: Option<&CueDraw>,
        cards: &[CardDraw],
        lines: &[BorderLine],
        holes: &[Rect],
        width: f32,
        radius: f32,
        dpi: f32,
    ) -> bool {
        self.width_bits == width.to_bits()
            && self.radius_bits == radius.to_bits()
            && self.dpi_bits == dpi.to_bits()
            && self.cue == cue.map(Self::cue_key)
            && self.cards.len() == cards.len()
            && self.lines.len() == lines.len()
            && self.holes.as_slice() == holes
            && self
                .cards
                .iter()
                .zip(cards)
                .all(|(&(r1, a1, ang1, c1, u1), c2)| {
                    r1 == c2.rect
                        && a1 == c2.spinner_alpha.to_bits()
                        && ang1 == c2.spinner_angle_rad.to_bits()
                        && c1 == c2.clip
                        && u1 == c2.underneath
                })
            && self.lines.as_slice() == lines
    }
    #[allow(clippy::too_many_arguments)]
    fn set_from(
        &mut self,
        cue: Option<&CueDraw>,
        cards: &[CardDraw],
        lines: &[BorderLine],
        holes: &[Rect],
        width: f32,
        radius: f32,
        dpi: f32,
    ) {
        self.cue = cue.map(Self::cue_key);
        self.cards.clear();
        self.cards.extend(cards.iter().map(|c| {
            (
                c.rect,
                c.spinner_alpha.to_bits(),
                c.spinner_angle_rad.to_bits(),
                c.clip,
                c.underneath,
            )
        }));
        self.lines.clear();
        self.lines.extend_from_slice(lines);
        self.holes.clear();
        self.holes.extend_from_slice(holes);
        self.width_bits = width.to_bits();
        self.radius_bits = radius.to_bits();
        self.dpi_bits = dpi.to_bits();
    }
    fn clear(&mut self) {
        self.cue = None;
        self.cards.clear();
        self.lines.clear();
        self.holes.clear();
        self.width_bits = 0;
        self.radius_bits = 0;
        self.dpi_bits = 0;
    }
    fn is_empty(&self) -> bool {
        self.cue.is_none() && self.cards.is_empty() && self.lines.is_empty()
    }
}
/// Set by the daemon while Planor draws window animations itself: visible tiles then keep a snapshot ready (the
/// capture's GPU texture), so an open, close, minimize or full-screen switch never finds the picture missing and
/// falls back to appearing at once.
pub(crate) static WARM_SNAPSHOTS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// One animated window snapshot, drawn by Direct2D from the GPU texture the capture left (no readback): `dst` is
/// the fractional host-local rectangle for this frame, `src` the part of the snapshot to show, `opacity` 0..1.
#[derive(Clone)]
struct SpriteDraw {
    dst: planor::anim::RectF,
    src: Rect,
    opacity: f32,
    bitmap: ID2D1Bitmap1,
    /// Optional host-local clip rect when sliding out from / back underneath a neighbour tile.
    clip: Option<Rect>,
    /// True when this sprite draws below `pictures` (non-empty open/close).
    underneath: bool,
    /// Optional host-local matte backdrop painted behind a growing 1:1 fullscreen/maximize sprite.
    backdrop: Option<(Rect, u32)>,
}
struct DrawFrame<'a> {
    backdrops: &'a [(Rect, u32)],
    pictures: &'a [(Rect, Rect, ID2D1Bitmap1, f32)],
    sprites: &'a [SpriteDraw],
    /// Host-local rects of stationary live (non-proxy) tiles cleared over the underneath pass so real
    /// windows behind the overlay stay visually on top of underneath sprites/cards/borders.
    live_occluders: &'a [Rect],
    cue: Option<&'a CueDraw>,
    slot_bar: Option<&'a SlotBarDraw>,
    shadows: &'a [ShadowDraw],
    cards: &'a [CardDraw],
    lines: &'a [BorderLine],
    holes: &'a [Rect],
    world_holes: &'a [Rect],
    host_origin: (i32, i32),
    dragged_hole: Option<usize>,
    width: f32,
    radius: f32,
    dpi: f32,
    noise_ms: u64,
    reduced_motion: bool,
}
/// Host-local white insertion bar draw data (#208).
#[derive(Clone)]
struct SlotBarDraw {
    rect: Rect,
    horizontal: bool,
}
/// Host-local live shadow copy in the hold preview (#206).
#[derive(Clone)]
struct ShadowDraw {
    rect: Rect,
    opacity: f32,
    bitmap: Option<ID2D1Bitmap1>,
    focused: bool,
}
struct Surface {
    device_gen: u64,
    gpu: ID3D11Device,
    dev: IDCompositionDevice,
    _target: IDCompositionTarget,
    surface: IDCompositionSurface,
    context: ID2D1DeviceContext,
    brushes: HashMap<u32, ID2D1SolidColorBrush>,
    clear_brush: Option<ID2D1SolidColorBrush>,
    timer: crate::gpu::GpuTimer,
    /// Cached `theme::system_is_dark()`, `theme::accent_color()` and the placeholder card palette
    /// (registry/DWM/system-colour reads): refreshed at most once a second while a draw happens, so
    /// a theme switch reaches the next card or gesture cue (#102, #112).
    dark: bool,
    accent: u32,
    cover_palette: crate::theme::CoverPalette,
    dark_at: Instant,
}
impl Surface {
    unsafe fn brush_for<'a>(
        brushes: &'a mut HashMap<u32, ID2D1SolidColorBrush>,
        rt: &ID2D1RenderTarget,
        c: u32,
    ) -> Result<&'a ID2D1SolidColorBrush> {
        Ok(match brushes.entry(c) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let created = unsafe {
                    rt.CreateSolidColorBrush(
                        &D2D1_COLOR_F {
                            r: ((c >> 16) & 255) as f32 / 255.,
                            g: ((c >> 8) & 255) as f32 / 255.,
                            b: (c & 255) as f32 / 255.,
                            a: 1.,
                        },
                        None,
                    )?
                };
                e.insert(created)
            }
        })
    }
    fn new(h: HWND, b: Rect) -> Result<Self> {
        unsafe {
            let (device_gen, gpu, dev, d2d) = shared_devices()?;
            let target = dev.CreateTargetForHwnd(F::HWND(h), true)?;
            let visual = dev.CreateVisual()?;
            let surface = dev.CreateSurface(
                b.w as _,
                b.h as _,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_ALPHA_MODE_PREMULTIPLIED,
            )?;
            visual.SetContent(&surface)?;
            target.SetRoot(&visual)?;
            dev.Commit()?;
            let context = d2d.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            Ok(Self {
                device_gen,
                dev,
                _target: target,
                gpu,
                surface,
                context,
                brushes: HashMap::new(),
                clear_brush: None,
                timer: Default::default(),
                dark: crate::theme::system_is_dark(),
                accent: crate::theme::accent_color(),
                cover_palette: crate::theme::system_cover_palette(),
                dark_at: Instant::now(),
            })
        }
    }
    fn draw(&mut self, frame: &DrawFrame<'_>) -> Result<()> {
        let DrawFrame {
            backdrops,
            pictures,
            sprites,
            live_occluders,
            cue,
            slot_bar,
            shadows,
            cards,
            lines,
            holes,
            world_holes,
            host_origin,
            dragged_hole,
            width,
            radius,
            dpi,
            noise_ms,
            reduced_motion,
        } = frame;
        let (width, radius, dpi) = (*width, *radius, *dpi);
        unsafe {
            let mut off = F::POINT::default();
            let mark = self.timer.begin(&self.gpu);
            let dx: IDXGISurface = self.surface.BeginDraw(None, &mut off)?;
            let result = (|| -> Result<()> {
                let props = D2D1_BITMAP_PROPERTIES1 {
                    pixelFormat: D2D1_PIXEL_FORMAT {
                        format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                    },
                    dpiX: 96.,
                    dpiY: 96.,
                    bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                    ..Default::default()
                };
                let target = self
                    .context
                    .CreateBitmapFromDxgiSurface(&dx, Some(&props))?;
                self.context.SetTarget(&target);
                let rt: &ID2D1RenderTarget = &self.context;
                rt.BeginDraw();
                rt.Clear(Some(&D2D1_COLOR_F::default()));

                // The Windows theme (light, dark, high contrast) and accent colour are registry,
                // DWM and system-colour reads: cached on the surface and refreshed at most once a
                // second, so a placeholder card and a gesture cue always match the current theme.
                if self.dark_at.elapsed() >= Duration::from_secs(1) {
                    self.dark = crate::theme::system_is_dark();
                    self.accent = crate::theme::accent_color();
                    self.cover_palette = crate::theme::system_cover_palette();
                    self.dark_at = Instant::now();
                }
                let cover_palette = self.cover_palette;
                let draw_shadow = |brushes: &mut HashMap<u32, ID2D1SolidColorBrush>,
                                   sh: &ShadowDraw|
                 -> Result<()> {
                    let x = (sh.rect.x + off.x) as f32;
                    let y = (sh.rect.y + off.y) as f32;
                    let w = sh.rect.w as f32;
                    let h = sh.rect.h as f32;
                    let rr = D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: x,
                            top: y,
                            right: x + w,
                            bottom: y + h,
                        },
                        radiusX: radius,
                        radiusY: radius,
                    };
                    // Soft dark backing makes the shadow layout readable over any wallpaper.
                    let bg = Self::brush_for(brushes, rt, 0x0B1220)?;
                    bg.SetOpacity((sh.opacity * 0.42).clamp(0., 0.45));
                    rt.FillRoundedRectangle(&rr, bg);
                    if let Some(bitmap) = &sh.bitmap {
                        rt.DrawBitmap(
                            bitmap,
                            Some(&D2D_RECT_F {
                                left: x,
                                top: y,
                                right: x + w,
                                bottom: y + h,
                            }),
                            sh.opacity.clamp(0., 1.),
                            D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                            None,
                        );
                    }
                    let rim =
                        Self::brush_for(brushes, rt, if sh.focused { 0xFFFFFF } else { 0xD8E3F5 })?;
                    rim.SetOpacity(if sh.focused { 0.92 } else { 0.58 });
                    rt.DrawRoundedRectangle(&rr, rim, (1.5 * dpi).max(1.0), None);
                    Ok(())
                };
                let draw_slot_bar = |brushes: &mut HashMap<u32, ID2D1SolidColorBrush>,
                                     b: &SlotBarDraw|
                 -> Result<()> {
                    let x = (b.rect.x + off.x) as f32;
                    let y = (b.rect.y + off.y) as f32;
                    let w = b.rect.w.max(1) as f32;
                    let h = b.rect.h.max(1) as f32;
                    let t = crate::cue::SLOT_BAR_PX as f32 * dpi;
                    let rad = (t * 0.5).max(1.0);
                    let glow_pad = 5.0 * dpi;
                    let glow_brush = Self::brush_for(brushes, rt, 0xFFFFFF)?;
                    glow_brush.SetOpacity(if *reduced_motion { 0.14 } else { 0.20 });
                    rt.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: x - glow_pad,
                                top: y - glow_pad,
                                right: x + w + glow_pad,
                                bottom: y + h + glow_pad,
                            },
                            radiusX: rad + glow_pad,
                            radiusY: rad + glow_pad,
                        },
                        glow_brush,
                    );
                    let core = Self::brush_for(brushes, rt, 0xFFFFFF)?;
                    core.SetOpacity(0.96);
                    rt.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: x,
                                top: y,
                                right: x + w,
                                bottom: y + h,
                            },
                            radiusX: rad,
                            radiusY: rad,
                        },
                        core,
                    );
                    if !*reduced_motion {
                        // A soft highlight glides smoothly along the bar.
                        let phase = (*noise_ms % 1400) as f32 / 1400.0;
                        let span = if b.horizontal { w } else { h };
                        let seg = (span * 0.28).max(12.0);
                        let travel = (span - seg).max(0.0);
                        let pos = travel * (0.5 - 0.5 * (phase * std::f32::consts::TAU).cos());
                        let hi = Self::brush_for(brushes, rt, 0xFFFFFF)?;
                        hi.SetOpacity(0.55);
                        let (hx, hy, hw, hh) = if b.horizontal {
                            (x + pos, y + h * 0.25, seg, (h * 0.5).max(1.0))
                        } else {
                            (x + w * 0.25, y + pos, (w * 0.5).max(1.0), seg)
                        };
                        rt.FillRoundedRectangle(
                            &D2D1_ROUNDED_RECT {
                                rect: D2D_RECT_F {
                                    left: hx,
                                    top: hy,
                                    right: hx + hw,
                                    bottom: hy + hh,
                                },
                                radiusX: 1.0,
                                radiusY: 1.0,
                            },
                            hi,
                        );
                    }
                    Ok(())
                };
                let draw_sprite = |brushes: &mut HashMap<u32, ID2D1SolidColorBrush>,
                                   sp: &SpriteDraw|
                 -> Result<()> {
                    if let Some(clip) = sp.clip {
                        rt.PushAxisAlignedClip(
                            &D2D_RECT_F {
                                left: (clip.x + off.x) as f32,
                                top: (clip.y + off.y) as f32,
                                right: (clip.x + clip.w + off.x) as f32,
                                bottom: (clip.y + clip.h + off.y) as f32,
                            },
                            D2D1_ANTIALIAS_MODE_ALIASED,
                        );
                    }
                    if let Some((bg, color)) = sp.backdrop {
                        let brush = Self::brush_for(brushes, rt, color)?;
                        brush.SetOpacity(sp.opacity.clamp(0., 1.));
                        let bx = (bg.x + off.x) as f32;
                        let by = (bg.y + off.y) as f32;
                        rt.FillRoundedRectangle(
                            &D2D1_ROUNDED_RECT {
                                rect: D2D_RECT_F {
                                    left: bx,
                                    top: by,
                                    right: bx + bg.w as f32,
                                    bottom: by + bg.h as f32,
                                },
                                radiusX: radius,
                                radiusY: radius,
                            },
                            brush,
                        );
                    }
                    let (x, y) = (sp.dst.x + off.x as f32, sp.dst.y + off.y as f32);
                    rt.DrawBitmap(
                        &sp.bitmap,
                        Some(&D2D_RECT_F {
                            left: x,
                            top: y,
                            right: x + sp.dst.w,
                            bottom: y + sp.dst.h,
                        }),
                        sp.opacity.clamp(0., 1.),
                        D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                        Some(&D2D_RECT_F {
                            left: sp.src.x as f32,
                            top: sp.src.y as f32,
                            right: (sp.src.x + sp.src.w) as f32,
                            bottom: (sp.src.y + sp.src.h) as f32,
                        }),
                    );
                    if sp.clip.is_some() {
                        rt.PopAxisAlignedClip();
                    }
                    Ok(())
                };

                let draw_border = |brushes: &mut HashMap<u32, ID2D1SolidColorBrush>,
                                   &BorderLine {
                                       rect: r,
                                       color: c,
                                       clip,
                                       ..
                                   }: &BorderLine|
                 -> Result<()> {
                    rt.PushAxisAlignedClip(
                        &D2D_RECT_F {
                            left: (clip.x + off.x) as f32,
                            top: (clip.y + off.y) as f32,
                            right: (clip.x + clip.w + off.x) as f32,
                            bottom: (clip.y + clip.h + off.y) as f32,
                        },
                        D2D1_ANTIALIAS_MODE_ALIASED,
                    );
                    let brush = Self::brush_for(brushes, rt, c)?;
                    let x = (r.x + off.x) as f32;
                    let y = (r.y + off.y) as f32;
                    brush.SetOpacity(1.0);
                    let d = width / 2.;
                    rt.DrawRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: x + d,
                                top: y + d,
                                right: x + r.w as f32 - d,
                                bottom: y + r.h as f32 - d,
                            },
                            radiusX: radius,
                            radiusY: radius,
                        },
                        brush,
                        width,
                        None,
                    );
                    rt.PopAxisAlignedClip();
                    Ok(())
                };

                let draw_card = |brushes: &mut HashMap<u32, ID2D1SolidColorBrush>,
                                 card: &CardDraw|
                 -> Result<()> {
                    if let Some(clip) = card.clip {
                        rt.PushAxisAlignedClip(
                            &D2D_RECT_F {
                                left: (clip.x + off.x) as f32,
                                top: (clip.y + off.y) as f32,
                                right: (clip.x + clip.w + off.x) as f32,
                                bottom: (clip.y + clip.h + off.y) as f32,
                            },
                            D2D1_ANTIALIAS_MODE_ALIASED,
                        );
                    }
                    let x = (card.rect.x + off.x) as f32;
                    let y = (card.rect.y + off.y) as f32;
                    let w = card.rect.w as f32;
                    let h = card.rect.h as f32;
                    let base = Self::brush_for(brushes, rt, cover_palette.base)?;
                    base.SetOpacity(1.0);
                    rt.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: x,
                                top: y,
                                right: x + w,
                                bottom: y + h,
                            },
                            radiusX: radius,
                            radiusY: radius,
                        },
                        base,
                    );
                    let rim_w = 1.0 * dpi;
                    let rim_d = rim_w * 0.5;
                    let rim_r = (radius - rim_d).max(0.0);
                    let rim = Self::brush_for(brushes, rt, cover_palette.rim)?;
                    rim.SetOpacity(0.85);
                    rt.DrawRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: x + rim_d,
                                top: y + rim_d,
                                right: x + w - rim_d,
                                bottom: y + h - rim_d,
                            },
                            radiusX: rim_r,
                            radiusY: rim_r,
                        },
                        rim,
                        rim_w,
                        None,
                    );
                    if card.spinner_alpha > 0.001 && w.min(h) >= 80.0 * dpi {
                        let cx = x + w * 0.5;
                        let cy = y + h * 0.5;
                        let ring_r = 14.0 * dpi;
                        let mut track = D2D1_ELLIPSE {
                            radiusX: ring_r,
                            radiusY: ring_r,
                            ..Default::default()
                        };
                        track.point.X = cx;
                        track.point.Y = cy;
                        let track_brush = Self::brush_for(brushes, rt, cover_palette.track)?;
                        track_brush.SetOpacity(0.35 * card.spinner_alpha);
                        rt.DrawEllipse(&track, track_brush, 2.2 * dpi, None);
                        for i in 0..12 {
                            let frac = i as f32 / 11.0;
                            let theta = card.spinner_angle_rad
                                - (1.0 - frac) * (std::f32::consts::TAU * 2.0 / 3.0);
                            let dot_r = (1.0 + 1.3 * frac) * dpi;
                            let mut dot = D2D1_ELLIPSE {
                                radiusX: dot_r,
                                radiusY: dot_r,
                                ..Default::default()
                            };
                            dot.point.X = cx + ring_r * theta.cos();
                            dot.point.Y = cy + ring_r * theta.sin();
                            let dot_brush = Self::brush_for(brushes, rt, cover_palette.dot)?;
                            dot_brush.SetOpacity((0.12 + 0.88 * frac * frac) * card.spinner_alpha);
                            rt.FillEllipse(&dot, dot_brush);
                        }
                    }
                    if card.clip.is_some() {
                        rt.PopAxisAlignedClip();
                    }
                    Ok(())
                };

                // Underneath pass: non-empty open/close sprites, cover cards and their borders paint
                // below moving strip pictures and are cleared under stationary live windows so they
                // slide cleanly out from / back underneath neighbouring tiles.
                let mut drew_underneath = false;
                for sp in sprites.iter().filter(|sp| sp.underneath) {
                    draw_sprite(&mut self.brushes, sp)?;
                    drew_underneath = true;
                }
                for card in cards.iter().filter(|c| c.underneath) {
                    draw_card(&mut self.brushes, card)?;
                    drew_underneath = true;
                }
                for line in lines.iter().filter(|l| l.underneath) {
                    draw_border(&mut self.brushes, line)?;
                    drew_underneath = true;
                }
                if drew_underneath && !live_occluders.is_empty() {
                    let clear = match self.clear_brush.as_ref() {
                        Some(b) => b,
                        None => {
                            let b = rt.CreateSolidColorBrush(&D2D1_COLOR_F::default(), None)?;
                            self.clear_brush.insert(b)
                        }
                    };
                    self.context.SetPrimitiveBlend(D2D1_PRIMITIVE_BLEND_COPY);
                    for occ in *live_occluders {
                        let x = (occ.x + off.x) as f32;
                        let y = (occ.y + off.y) as f32;
                        rt.FillRectangle(
                            &D2D_RECT_F {
                                left: x,
                                top: y,
                                right: x + occ.w as f32,
                                bottom: y + occ.h as f32,
                            },
                            clear,
                        );
                    }
                    self.context
                        .SetPrimitiveBlend(D2D1_PRIMITIVE_BLEND_SOURCE_OVER);
                }

                for &(rect, color) in *backdrops {
                    let brush = Self::brush_for(&mut self.brushes, rt, color)?;
                    brush.SetOpacity(1.0);
                    let x = (rect.x + off.x) as f32;
                    let y = (rect.y + off.y) as f32;
                    rt.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: x,
                                top: y,
                                right: x + rect.w as f32,
                                bottom: y + rect.h as f32,
                            },
                            radiusX: radius,
                            radiusY: radius,
                        },
                        brush,
                    );
                }
                for (dst, src, bitmap, opacity) in *pictures {
                    let x = (dst.x + off.x) as f32;
                    let y = (dst.y + off.y) as f32;
                    rt.DrawBitmap(
                        bitmap,
                        Some(&D2D_RECT_F {
                            left: x,
                            top: y,
                            right: x + dst.w as f32,
                            bottom: y + dst.h as f32,
                        }),
                        opacity.clamp(0., 1.),
                        if src.w == 1 || src.h == 1 {
                            D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR
                        } else {
                            D2D1_BITMAP_INTERPOLATION_MODE_LINEAR
                        },
                        Some(&D2D_RECT_F {
                            left: src.x as f32,
                            top: src.y as f32,
                            right: (src.x + src.w) as f32,
                            bottom: (src.y + src.h) as f32,
                        }),
                    )
                }
                // Strip-tile borders paint below top sprites so a closing, minimizing or opening sprite cleanly
                // occludes a moving/focused neighbour's border instead of having the border slice through it.
                for line in lines.iter().filter(|l| !l.above_sprites && !l.underneath) {
                    draw_border(&mut self.brushes, line)?;
                }
                // Top-layer animated window snapshots (empty-screen open/close, minimize/restore, fullscreen).
                for sp in sprites.iter().filter(|sp| !sp.underneath) {
                    draw_sprite(&mut self.brushes, sp)?;
                }
                for card in cards.iter().filter(|c| !c.underneath) {
                    draw_card(&mut self.brushes, card)?;
                }
                // #36: never paint a border outside its strip's work area (over the taskbar).
                for line in lines.iter().filter(|l| l.above_sprites && !l.underneath) {
                    draw_border(&mut self.brushes, line)?;
                }
                if !holes.is_empty() {
                    // Punch holes for unmanaged windows / system flyouts directly in Direct2D
                    // (pure transparent COPY) instead of mutating SetWindowRgn on the fullscreen
                    // overlay window, which caused DWM black flashes while moving Task Manager.
                    let clear = match self.clear_brush.as_ref() {
                        Some(b) => b,
                        None => {
                            let b = rt.CreateSolidColorBrush(&D2D1_COLOR_F::default(), None)?;
                            self.clear_brush.insert(b)
                        }
                    };
                    self.context.SetPrimitiveBlend(D2D1_PRIMITIVE_BLEND_COPY);
                    for h in *holes {
                        let x = (h.x + off.x) as f32;
                        let y = (h.y + off.y) as f32;
                        rt.FillRectangle(
                            &D2D_RECT_F {
                                left: x,
                                top: y,
                                right: x + h.w as f32,
                                bottom: y + h.h as f32,
                            },
                            clear,
                        );
                    }
                    self.context
                        .SetPrimitiveBlend(D2D1_PRIMITIVE_BLEND_SOURCE_OVER);
                }
                // The cue is drawn AFTER the holes so it shows over the dragged window (whose own hole would erase it);
                // unmanaged windows, flyouts and PiP are re-punched on top again, so they always stay above it.
                if let Some(cd) = *cue {
                    let palette = crate::cue::CuePalette::from_system(self.dark, self.accent);
                    let svg = crate::cue::evaluate_cue(
                        &cd.cue,
                        cd.phase_ms,
                        palette,
                        &cd.world_holes,
                        dpi,
                    );
                    let ox = (svg.rect.x - cd.host_origin.0 + off.x) as f32;
                    let oy = (svg.rect.y - cd.host_origin.1 + off.y) as f32;
                    let pt = |px: f32, py: f32| {
                        let mut p = D2D1_ELLIPSE::default().point;
                        p.X = ox + px;
                        p.Y = oy + py;
                        p
                    };
                    for elem in &svg.elements {
                        match elem {
                            crate::cue::SvgElem::RoundedRect {
                                x,
                                y,
                                w,
                                h,
                                rx,
                                fill,
                                stroke,
                            } => {
                                let rr = D2D1_ROUNDED_RECT {
                                    rect: D2D_RECT_F {
                                        left: ox + *x,
                                        top: oy + *y,
                                        right: ox + *x + *w,
                                        bottom: oy + *y + *h,
                                    },
                                    radiusX: *rx,
                                    radiusY: *rx,
                                };
                                if let Some((c, alpha)) = *fill {
                                    let b = Self::brush_for(&mut self.brushes, rt, c)?;
                                    b.SetOpacity(alpha);
                                    rt.FillRoundedRectangle(&rr, b);
                                }
                                if let Some((c, alpha, sw)) = *stroke {
                                    let b = Self::brush_for(&mut self.brushes, rt, c)?;
                                    b.SetOpacity(alpha);
                                    rt.DrawRoundedRectangle(&rr, b, sw, None);
                                }
                            }
                            crate::cue::SvgElem::Line {
                                x1,
                                y1,
                                x2,
                                y2,
                                color,
                                alpha,
                                width: sw,
                            } => {
                                let b = Self::brush_for(&mut self.brushes, rt, *color)?;
                                b.SetOpacity(*alpha);
                                rt.DrawLine(pt(*x1, *y1), pt(*x2, *y2), b, *sw, None);
                            }
                            crate::cue::SvgElem::Polyline {
                                points,
                                color,
                                alpha,
                                width: sw,
                            } => {
                                if points.len() >= 2 {
                                    let b = Self::brush_for(&mut self.brushes, rt, *color)?;
                                    b.SetOpacity(*alpha);
                                    for seg in points.windows(2) {
                                        rt.DrawLine(
                                            pt(seg[0].0, seg[0].1),
                                            pt(seg[1].0, seg[1].1),
                                            b,
                                            *sw,
                                            None,
                                        );
                                    }
                                }
                            }
                        }
                    }
                    for (dst, src, bitmap) in &cd.pictures {
                        let x = (dst.x + off.x) as f32;
                        let y = (dst.y + off.y) as f32;
                        rt.DrawBitmap(
                            bitmap,
                            Some(&D2D_RECT_F {
                                left: x,
                                top: y,
                                right: x + dst.w as f32,
                                bottom: y + dst.h as f32,
                            }),
                            1.,
                            D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                            Some(&D2D_RECT_F {
                                left: src.x as f32,
                                top: src.y as f32,
                                right: (src.x + src.w) as f32,
                                bottom: (src.y + src.h) as f32,
                            }),
                        )
                    }
                    // Unmanaged windows, system flyouts and PiP always stay above the zone: punch their holes again
                    // after it. The dragged window's own hole is the one that matches the cue's held rect best; it is
                    // skipped so the zone shows over the window being dragged.
                    let dragged = dragged_hole_index(cd.cue.held_rect, &cd.world_holes);
                    if cd.world_holes.len() > usize::from(dragged.is_some()) {
                        let clear = match self.clear_brush.as_ref() {
                            Some(b) => b,
                            None => {
                                let b = rt.CreateSolidColorBrush(&D2D1_COLOR_F::default(), None)?;
                                self.clear_brush.insert(b)
                            }
                        };
                        self.context.SetPrimitiveBlend(D2D1_PRIMITIVE_BLEND_COPY);
                        for (i, h) in cd.world_holes.iter().enumerate() {
                            if Some(i) == dragged {
                                continue;
                            }
                            let x = (h.x - cd.host_origin.0 + off.x) as f32;
                            let y = (h.y - cd.host_origin.1 + off.y) as f32;
                            rt.FillRectangle(
                                &D2D_RECT_F {
                                    left: x,
                                    top: y,
                                    right: x + h.w as f32,
                                    bottom: y + h.h as f32,
                                },
                                clear,
                            );
                        }
                        self.context
                            .SetPrimitiveBlend(D2D1_PRIMITIVE_BLEND_SOURCE_OVER);
                    }
                }
                // #208: the white insertion bar and #206: live stack shadow copies paint over the
                // holes (so they show over the dragged window and its neighbours), then unmanaged
                // windows are re-punched above them.
                if let Some(b) = *slot_bar {
                    draw_slot_bar(&mut self.brushes, b)?;
                }
                for sh in *shadows {
                    draw_shadow(&mut self.brushes, sh)?;
                }
                if (cue.is_some() || slot_bar.is_some() || !shadows.is_empty())
                    && !world_holes.is_empty()
                {
                    let clear = match self.clear_brush.as_ref() {
                        Some(b) => b,
                        None => {
                            let b = rt.CreateSolidColorBrush(&D2D1_COLOR_F::default(), None)?;
                            self.clear_brush.insert(b)
                        }
                    };
                    self.context.SetPrimitiveBlend(D2D1_PRIMITIVE_BLEND_COPY);
                    for (i, h) in world_holes.iter().enumerate() {
                        if Some(i) == *dragged_hole {
                            continue;
                        }
                        let x = (h.x - host_origin.0 + off.x) as f32;
                        let y = (h.y - host_origin.1 + off.y) as f32;
                        rt.FillRectangle(
                            &D2D_RECT_F {
                                left: x,
                                top: y,
                                right: x + h.w as f32,
                                bottom: y + h.h as f32,
                            },
                            clear,
                        );
                    }
                    self.context
                        .SetPrimitiveBlend(D2D1_PRIMITIVE_BLEND_SOURCE_OVER);
                }
                let end = rt.EndDraw(None, None);
                self.context.SetTarget(None);
                end?;
                Ok(())
            })();
            self.surface.EndDraw()?;
            self.timer.end(&self.gpu, mark);
            result?;
            self.dev.Commit()?;
            Ok(())
        }
    }
}
struct ThumbState {
    handle: isize,
    tile: Rect,
    clip: Rect,
    source_size: (i32, i32),
    opacity: u8,
    visible: bool,
    /// The last (source, host-local destination) the thumbnail was set to (obs frame records).
    blit: Option<(Rect, Rect)>,
}
struct Host {
    generation: u64,
    h: HWND,
    b: Rect,
    surface: Option<Surface>,
    thumbs: HashMap<isize, ThumbState>,
    recovery: SurfaceRecovery,
    pictures: HashMap<(isize, usize), Source>,
    failed_sources: HashMap<(isize, usize), Instant>,
    pending_sources: HashSet<(isize, usize)>,
    applied_holes: Option<Vec<Rect>>,
    desired_rgn_holes: Vec<Rect>,
    visible: bool,
    want_visible: bool,
    last_draw: DrawSig,
    last_draw_valid: bool,
}
impl Drop for Host {
    fn drop(&mut self) {
        unsafe {
            for (_, t) in self.thumbs.drain() {
                DwmUnregisterThumbnail(t.handle);
            }
            DestroyWindow(self.h);
        }
    }
}
impl Host {
    fn new(generation: u64, b: Rect) -> Result<Self> {
        unsafe {
            let class = wide("Planor.Composition");
            let inst = GetModuleHandleW(null());
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(proc),
                hbrBackground: null_mut(),
                lpszClassName: class.as_ptr(),
                hInstance: inst,
                ..Default::default()
            });
            let h = CreateWindowExW(
                WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOOLWINDOW
                    | WS_EX_TOPMOST
                    | WS_EX_NOACTIVATE,
                class.as_ptr(),
                class.as_ptr(),
                WS_POPUP,
                b.x,
                b.y,
                b.w,
                b.h,
                null_mut(),
                null_mut(),
                inst,
                null(),
            );
            if h.is_null() {
                return Err(io::Error::last_os_error().into());
            }
            SetLayeredWindowAttributes(h, 0, 255, LWA_COLORKEY | LWA_ALPHA);
            DwmExtendFrameIntoClientArea(
                h,
                &windows_sys::Win32::UI::Controls::MARGINS {
                    cxLeftWidth: -1,
                    cxRightWidth: -1,
                    cyTopHeight: -1,
                    cyBottomHeight: -1,
                },
            );
            let mut surface = None;
            for attempt in 1..=3 {
                match Surface::new(h, b) {
                    Ok(s) => {
                        surface = Some(s);
                        break;
                    }
                    Err(e) if attempt == 3 => {
                        eprintln!("composition surface: {e} at {}:{}", file!(), line!())
                    }
                    _ => (),
                }
            }
            let mut recovery = SurfaceRecovery::default();
            if surface.is_none() {
                recovery.record_failure(Instant::now());
            }
            Ok(Self {
                generation,
                h,
                b,
                surface,
                recovery,
                thumbs: Default::default(),
                pictures: HashMap::new(),
                failed_sources: HashMap::new(),
                pending_sources: HashSet::new(),
                applied_holes: None,
                desired_rgn_holes: Vec::new(),
                visible: false,
                want_visible: false,
                last_draw: DrawSig::default(),
                last_draw_valid: false,
            })
        }
    }
    fn invalidate_gpu(&mut self, next_host_gen: &mut u64) {
        bump_host_generation(&mut self.generation, next_host_gen);
        self.surface = None;
        self.pictures.clear();
        self.pending_sources.clear();
        self.failed_sources.clear();
        self.last_draw_valid = false;
    }
    unsafe fn apply_rgn_holes(&mut self, rgn_holes: &[Rect]) {
        if self.applied_holes.as_deref() == Some(rgn_holes) {
            return;
        }
        let _rgn_span = crate::perf::SpanGuard::new(crate::perf::SpanKind::RenderRgnHoles);
        unsafe {
            if rgn_holes.is_empty() {
                windows_sys::Win32::Graphics::Gdi::SetWindowRgn(self.h, null_mut(), 0);
            } else {
                let whole =
                    windows_sys::Win32::Graphics::Gdi::CreateRectRgn(0, 0, self.b.w, self.b.h);
                for h in rgn_holes {
                    let cut = windows_sys::Win32::Graphics::Gdi::CreateRectRgn(
                        h.x - self.b.x,
                        h.y - self.b.y,
                        h.x - self.b.x + h.w,
                        h.y - self.b.y + h.h,
                    );
                    windows_sys::Win32::Graphics::Gdi::CombineRgn(
                        whole,
                        whole,
                        cut,
                        windows_sys::Win32::Graphics::Gdi::RGN_DIFF,
                    );
                    windows_sys::Win32::Graphics::Gdi::DeleteObject(cut as _);
                }
                windows_sys::Win32::Graphics::Gdi::SetWindowRgn(self.h, whole, 0);
            }
        }
        let slot = self.applied_holes.get_or_insert_with(Vec::new);
        slot.clear();
        slot.extend_from_slice(rgn_holes);
    }
    /// Register (once) and position the DWM thumbnail of window `id`; true when it can be shown. `show` false
    /// positions it HIDDEN (#110): during motion the stand-in usually draws the captured picture instead and hides
    /// the thumbnail again, and a thumbnail made visible in between was composed for a frame over everything,
    /// before the overlay's region holes are applied, covering topmost windows such as a PiP player. A thumbnail
    /// that is already visible stays visible (hiding it until the deferred show would blank the stand-in).
    fn thumbnail(&mut self, id: isize, r: Rect, clip: Rect, show: bool, opacity: u8) -> bool {
        unsafe {
            let state = self.thumbs.entry(id).or_insert_with(|| {
                let mut t = 0;
                let hr = DwmRegisterThumbnail(self.h, id as _, &mut t);
                if hr < 0 {
                    eprintln!("DwmRegisterThumbnail: {hr:#x} at {}:{}", file!(), line!());
                }
                ThumbState {
                    handle: t,
                    tile: r,
                    clip,
                    source_size: (0, 0),
                    opacity,
                    visible: false,
                    blit: None,
                }
            });
            let t = state.handle;
            if t == 0 {
                return false;
            }
            let mut size = SIZE::default();
            if DwmQueryThumbnailSourceSize(t, &mut size) < 0 {
                return false;
            }
            // One source pixel per screen pixel, never scaled: the thumbnail source is the whole window
            // (with its invisible resize borders), and a parked group member is often not exactly the tile
            // size yet. Scaling `clip` by source/tile size stretched peeks (title bars drawn elongated).
            // When the source is smaller than the clip, the destination shrinks with it instead.
            let dwm_insets = win32::insets(id).unwrap_or(((size.cx - r.w).max(0) / 2, 0));
            let (src_size, insets) = thumbnail_source_and_insets(
                (size.cx, size.cy),
                win32::outer_size(id),
                (r.w, r.h),
                dwm_insets,
            );
            let Some((src, dst)) =
                proxy_blit_rects(r, clip, src_size, insets, (self.b.x, self.b.y))
            else {
                return false;
            };
            crate::diag::trace(format!(
                "THUMB id={id} tile={},{},{},{} clip={},{},{},{} source={}x{} insets={},{} src={},{},{},{} dst={},{},{},{}",
                r.x,
                r.y,
                r.w,
                r.h,
                clip.x,
                clip.y,
                clip.w,
                clip.h,
                size.cx,
                size.cy,
                insets.0,
                insets.1,
                src.x,
                src.y,
                src.w,
                src.h,
                dst.x,
                dst.y,
                dst.w,
                dst.h
            ));
            let props = DWM_THUMBNAIL_PROPERTIES {
                dwFlags: DWM_TNP_RECTDESTINATION
                    | DWM_TNP_RECTSOURCE
                    | DWM_TNP_VISIBLE
                    | DWM_TNP_OPACITY,
                rcDestination: RECT {
                    left: dst.x,
                    top: dst.y,
                    right: dst.x + dst.w,
                    bottom: dst.y + dst.h,
                },
                rcSource: RECT {
                    left: src.x,
                    top: src.y,
                    right: src.x + src.w,
                    bottom: src.y + src.h,
                },
                opacity,
                fVisible: (show || state.visible).into(),
                fSourceClientAreaOnly: 0,
            };
            let hr = DwmUpdateThumbnailProperties(t, &props);
            if hr < 0 {
                eprintln!(
                    "DwmUpdateThumbnailProperties: {hr:#x} at {}:{}",
                    file!(),
                    line!()
                );
                return false;
            }
            state.tile = r;
            state.clip = clip;
            state.source_size = src_size;
            state.opacity = opacity;
            state.blit = Some((src, dst));
            state.visible |= show;
            true
        }
    }
    fn hide_thumbnail(&mut self, id: isize) {
        if let Some(state) = self.thumbs.get_mut(&id) {
            state.visible = false;
            let p = DWM_THUMBNAIL_PROPERTIES {
                dwFlags: DWM_TNP_VISIBLE,
                fVisible: 0,
                ..Default::default()
            };
            unsafe {
                DwmUpdateThumbnailProperties(state.handle, &p);
            }
        }
    }
    /// Show a thumbnail positioned hidden by `thumbnail(.., false)`, once the region holes are applied.
    fn show_thumbnail(&mut self, id: isize) {
        if let Some(state) = self.thumbs.get_mut(&id)
            && !state.visible
            && state.handle != 0
        {
            let p = DWM_THUMBNAIL_PROPERTIES {
                dwFlags: DWM_TNP_VISIBLE,
                fVisible: 1,
                ..Default::default()
            };
            let hr = unsafe { DwmUpdateThumbnailProperties(state.handle, &p) };
            if hr >= 0 {
                state.visible = true;
            } else {
                diag::trace(format!("thumbnail show failed: hwnd={id:#x} hr={hr:#x}"));
            }
        }
    }
    fn refresh_resized_thumbnails(&mut self) {
        let host_origin = (self.b.x, self.b.y);
        for (&id, state) in &mut self.thumbs {
            if !state.visible || state.handle == 0 {
                continue;
            }
            let mut size = SIZE::default();
            if unsafe { DwmQueryThumbnailSourceSize(state.handle, &mut size) } < 0 {
                continue;
            }
            let dwm_insets = win32::insets(id).unwrap_or(((size.cx - state.tile.w).max(0) / 2, 0));
            let (new_size, insets) = thumbnail_source_and_insets(
                (size.cx, size.cy),
                win32::outer_size(id),
                (state.tile.w, state.tile.h),
                dwm_insets,
            );
            if let Some((src, dst)) = refresh_thumb_props_if_resized(
                state.tile,
                state.clip,
                state.source_size,
                new_size,
                insets,
                host_origin,
            ) {
                let props = DWM_THUMBNAIL_PROPERTIES {
                    dwFlags: DWM_TNP_RECTDESTINATION
                        | DWM_TNP_RECTSOURCE
                        | DWM_TNP_VISIBLE
                        | DWM_TNP_OPACITY,
                    rcDestination: RECT {
                        left: dst.x,
                        top: dst.y,
                        right: dst.x + dst.w,
                        bottom: dst.y + dst.h,
                    },
                    rcSource: RECT {
                        left: src.x,
                        top: src.y,
                        right: src.x + src.w,
                        bottom: src.y + src.h,
                    },
                    opacity: state.opacity,
                    fVisible: 1,
                    fSourceClientAreaOnly: 0,
                };
                if unsafe { DwmUpdateThumbnailProperties(state.handle, &props) } >= 0 {
                    state.source_size = new_size;
                }
            }
        }
    }
}
/// Compute strictly 1:1 (unscaled) `(source_rect, dest_rect)` for blitting a proxy window
/// (either a DWM thumbnail or a WGC backing bitmap) clipped to `clip` in monitor-local coords.
/// Never stretches a stale/smaller capture across a widened tile.
pub(crate) fn proxy_blit_rects(
    tile: Rect,
    clip: Rect,
    source_size: (i32, i32),
    insets: (i32, i32),
    host_origin: (i32, i32),
) -> Option<(Rect, Rect)> {
    let (src_w, src_h) = source_size;
    let (ox, oy) = insets;
    let sx = ox + clip.x - tile.x;
    let sy = oy + clip.y - tile.y;
    if sx >= src_w || sy >= src_h {
        return None;
    }
    let (sx, dx_pad) = if sx < 0 { (0, -sx) } else { (sx, 0) };
    let (sy, dy_pad) = if sy < 0 { (0, -sy) } else { (sy, 0) };
    // The source is the whole window with its invisible resize borders; only [inset, inset + tile) is the
    // visible frame. Never show the invisible right / bottom border (it drew peeks ~6 px past the focus border).
    let sw = (clip.w - dx_pad)
        .min(src_w - sx)
        .min(ox + tile.w - sx)
        .max(0);
    let sh = (clip.h - dy_pad)
        .min(src_h - sy)
        .min(oy + tile.h - sy)
        .max(0);
    if sw == 0 || sh == 0 {
        return None;
    }
    Some((
        Rect {
            x: sx,
            y: sy,
            w: sw,
            h: sh,
        },
        Rect {
            x: clip.x + dx_pad - host_origin.0,
            y: clip.y + dy_pad - host_origin.1,
            w: sw,
            h: sh,
        },
    ))
}

/// Only paint a WGC backing bitmap on top of the host when actively gliding/scrolling/handing off,
/// or as a fallback if the live DWM thumbnail is unavailable. Settled grouped/side peeks show the
/// live 1:1 DWM thumbnail instead of a frozen pre-resize WGC frame.
pub(crate) fn should_draw_backing(
    moving: bool,
    live_proxy: bool,
    open_handoff: bool,
    thumb_ok: bool,
) -> bool {
    moving || live_proxy || open_handoff || !thumb_ok
}
/// Whether a stand-in's DWM thumbnail may be shown for a clip: never when the clip overlaps an unmanaged-window
/// hole. DWM composes thumbnails above the overlay and does not clip them to a partial overlay window region
/// (GitHub #169: a parked tile's thumbnail painted over the Settings window listed as a hole); the captured picture
/// is drawn instead, which Direct2D masks with the other holes.
pub(crate) fn thumbnail_clear_of_holes(clip: Rect, holes: &[Rect]) -> bool {
    !holes.iter().any(|h| intersect(*h, clip).is_some())
}
/// Whether a stand-in's DWM thumbnail is positioned hidden and shown only after the overlay's region holes are
/// applied (#110). True exactly when `should_draw_backing` would replace it by the captured picture even with a
/// working thumbnail: making it visible first composed it for a frame over topmost windows (a PiP player).
pub(crate) fn defer_thumbnail_show(moving: bool, live_proxy: bool, open_handoff: bool) -> bool {
    should_draw_backing(moving, live_proxy, open_handoff, true)
}

/// WGC window captures normally start at the visible frame (`(0, 0)`), whereas DWM thumbnails
/// capture the full `GetWindowRect` (requiring `win32::insets`). Only apply `dwm_insets` to a
/// WGC capture when the capture actually matches the larger `window_rect` rather than `frame_rect`.
pub(crate) fn wgc_capture_insets(
    capture_size: (i32, i32),
    frame_rect: Rect,
    window_rect: Option<Rect>,
    dwm_insets: (i32, i32),
) -> (i32, i32) {
    if let Some(wr) = window_rect
        && (wr.w > frame_rect.w + 2 || wr.h > frame_rect.h + 2)
        && (capture_size.0 - wr.w).abs() <= 2
        && (capture_size.1 - wr.h).abs() <= 2
    {
        dwm_insets
    } else {
        (0, 0)
    }
}

/// Decide whether to draw a WGC backing bitmap for a proxy tile and compute its 1:1 `(src, dst)`.
/// When `thumb_ok` is true, WGC backing is only used if it covers the entire `clip` rectangle;
/// partial coverage keeps the live DWM thumbnail visible instead of leaving blank regions.
/// When `thumb_ok` is false, partial backing is allowed as a fallback.
#[allow(clippy::too_many_arguments)]
pub(crate) fn choose_proxy_backing(
    tile: Rect,
    clip: Rect,
    source_size: (i32, i32),
    insets: (i32, i32),
    host_origin: (i32, i32),
    moving: bool,
    live_proxy: bool,
    open_handoff: bool,
    thumb_ok: bool,
) -> Option<(Rect, Rect)> {
    if !should_draw_backing(moving, live_proxy, open_handoff, thumb_ok) {
        return None;
    }
    let (src_r, dst_r) = proxy_blit_rects(tile, clip, source_size, insets, host_origin)?;
    let covers_clip = dst_r.w == clip.w && dst_r.h == clip.h;
    if thumb_ok && !covers_clip {
        return None;
    }
    Some((src_r, dst_r))
}

/// What a live stand-in does with a newly captured frame (see `Source::update_live`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LiveFrame {
    /// Same content size as the pool and the picture: copy it into the picture in place.
    Copy,
    /// The window's content changed size: resize the pool and keep the current picture.
    Resize,
    /// Nothing usable (an empty content size, or a frame that does not match the picture yet).
    Skip,
}
/// Decide from sizes alone, so the resize-mid-motion case is unit tested without a GPU: `content` is the
/// frame's `ContentSize`, `pool` the size the frame pool was created with, `frame_tex` and `picture`
/// the frame texture and the stand-in picture's texture.
pub(crate) fn live_frame_action(
    content: (i32, i32),
    pool: (i32, i32),
    frame_tex: (u32, u32),
    picture: (u32, u32),
    same_format: bool,
) -> LiveFrame {
    if content != pool {
        return if content.0 > 0 && content.1 > 0 {
            LiveFrame::Resize
        } else {
            LiveFrame::Skip
        };
    }
    if frame_tex == picture && same_format {
        LiveFrame::Copy
    } else {
        LiveFrame::Skip
    }
}
/// True when a cached WGC capture bitmap should be dropped as stale.
/// While `in_motion` (`moving || open_handoff`), the stand-in `rs` keeps the window's original
/// size while the real OS window may already have been resized at `park`: judge the capture
/// against `drawn_size` (`rs`) so a shrinking window keeps its full-coverage origin-size bitmap
/// during the animation instead of dropping it and leaving part of the tile blank.
/// When settled (`!in_motion`), judge against the OS frame (`os_frame`) so resized windows refresh.
pub(crate) fn is_capture_stale(
    capture_size: (i32, i32),
    drawn_size: (i32, i32),
    os_frame: Option<Rect>,
    in_motion: bool,
) -> bool {
    let target = if in_motion {
        drawn_size
    } else if let Some(fr) = os_frame {
        (fr.w, fr.h)
    } else {
        drawn_size
    };
    (capture_size.0 - target.0).abs() > 24 || (capture_size.1 - target.1).abs() > 24
}

/// Axis length of the grid sampled from a capture to tell an unpainted (pure black) surface
/// from real window content.
pub(crate) const BLANK_PROBE_AXIS: usize = 4;
/// Sample points of the blank-capture probe on a `w` x `h` capture: a 4x4 grid at the centres of
/// eighths, clamped inside the picture.
pub(crate) fn blank_probe_points(w: i32, h: i32) -> Vec<(i32, i32)> {
    let axis = BLANK_PROBE_AXIS as i32;
    let mut pts = Vec::with_capacity(BLANK_PROBE_AXIS * BLANK_PROBE_AXIS);
    for gy in 0..axis {
        for gx in 0..axis {
            let x = (w * (2 * gx + 1) / (2 * axis)).clamp(0, w.max(1) - 1);
            let y = (h * (2 * gy + 1) / (2 * axis)).clamp(0, h.max(1) - 1);
            pts.push((x, y));
        }
    }
    pts
}
/// Whether a newborn opening window's captured picture may be drawn as its sprite. A window
/// confirmed painted on screen at full size is always trusted; without that confirmation a
/// capture whose probe pixels are all pure black is the uninitialized surface WGC delivers for a
/// window parked off-screen before it has painted (N-082, incident 366) and must never be shown.
pub(crate) fn open_capture_usable(confirmed_on_screen: bool, capture_blank: bool) -> bool {
    confirmed_on_screen || !capture_blank
}
/// What to do with a freshly captured picture of an appearing window. The checks run in order: the
/// blank probe first (only for a frame that would confirm a paint), then the dimension check. A
/// picture that fails the dimension check is never drawn and never confirms a paint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AppearingFrame {
    Draw { confirm_paint: bool },
    Blank,
    WrongSize,
}
/// Validate an appearing window's captured frame before it is drawn. `blank` is the black-frame
/// probe result and `wrong_size` the dimension check against the window's visible size. Paint is
/// confirmed only when both checks pass: a nonblack wrong-size capture must not mark the window
/// painted, or the next full-size black frame would bypass the blank probe.
pub(crate) fn validate_appearing_frame(
    confirm_painted: bool,
    blank: bool,
    wrong_size: bool,
) -> AppearingFrame {
    if confirm_painted && !open_capture_usable(false, blank) {
        AppearingFrame::Blank
    } else if wrong_size {
        AppearingFrame::WrongSize
    } else {
        AppearingFrame::Draw {
            confirm_paint: confirm_painted,
        }
    }
}

/// Compute the off-screen parked placement rectangle for a proxy window.
/// While `in_live_motion` (`s.live || moving`), anchor `y` to `bound.y` so rolling a group
/// Anchor parked tiles at `(park, bound.y)` during both live motion and settle so rolling a group
/// vertically never triggers per-frame `DeferWindowPos` / `EVENT_OBJECT_LOCATIONCHANGE` storms
/// (#46) and never emits an extra settle-time move that could drift `y` into another monitor's DPI
/// band in mixed-DPI layouts.
pub(crate) fn rect_dist_sq(a: Rect, b: Rect) -> i128 {
    let dx = if a.x + a.w <= b.x {
        (b.x - (a.x + a.w)) as i128
    } else if b.x + b.w <= a.x {
        (a.x - (b.x + b.w)) as i128
    } else {
        0
    };
    let dy = if a.y + a.h <= b.y {
        (b.y - (a.y + a.h)) as i128
    } else if b.y + b.h <= a.y {
        (a.y - (b.y + b.h)) as i128
    } else {
        0
    };
    dx * dx + dy * dy
}

fn point_rect_dist_sq(px: i64, py: i64, b: Rect) -> i128 {
    let dx = if px < b.x as i64 {
        (b.x as i64 - px) as i128
    } else if px > (b.x + b.w) as i64 {
        (px - (b.x + b.w) as i64) as i128
    } else {
        0
    };
    let dy = if py < b.y as i64 {
        (b.y as i64 - py) as i128
    } else if py > (b.y + b.h) as i64 {
        (py - (b.y + b.h) as i64) as i128
    } else {
        0
    };
    dx * dx + dy * dy
}

fn is_strictly_nearest_monitor(park_rect: Rect, monitor: Rect, all_monitors: &[Rect]) -> bool {
    let cx = park_rect.x as i64 + park_rect.w as i64 / 2;
    let cy = park_rect.y as i64 + park_rect.h as i64 / 2;
    let my_r = rect_dist_sq(park_rect, monitor);
    let my_c = point_rect_dist_sq(cx, cy, monitor);
    all_monitors
        .iter()
        .filter(|&&other| other != monitor)
        .all(|&other| {
            rect_dist_sq(park_rect, other) > my_r && point_rect_dist_sq(cx, cy, other) > my_c
        })
}

/// Park coordinates stay well inside i32 (top-level windows take 32-bit positions, and real layouts need
/// about -37k), so extreme layouts never saturate or overflow `SetWindowPos`/`MonitorFromRect` math.
pub(crate) const WIN32_COORD_LIMIT: i32 = 1_000_000;

/// `park_y_unclamped` kept inside Win32 coordinate limits for extreme monitor layouts (#80): a
/// candidate that would leave the window beyond the limit is replaced by `bound.y`.
pub(crate) fn park_y_for_monitor(
    park_x: i32,
    monitor: Rect,
    bound: Rect,
    all_monitors: &[Rect],
) -> i32 {
    let y = park_y_unclamped(park_x, monitor, bound, all_monitors);
    // Windows clamps top-level window y to the 16-bit range; a target beyond it is never reached, so the
    // window looked misplaced every tick and was re-placed forever (flicker, 22:05 bundle).
    let y = y.max(-32768);
    let lim = WIN32_COORD_LIMIT;
    if y.saturating_add(monitor.h.max(1)) > lim || y < -lim {
        return bound.y.clamp(-lim, (lim - monitor.h.max(1)).max(-lim));
    }
    y
}

/// Choose a constant off-screen `y` at `x = park_x` for `monitor` so `MonitorFromRect` /
/// `MONITOR_DEFAULTTONEAREST` resolves to `monitor` instead of a neighboring different-DPI monitor
/// (e.g. a wider monitor stacked above a narrower laptop screen), preventing `WM_DPICHANGED` storms
/// on park/unpark (#75, #77, #78).
fn park_y_unclamped(park_x: i32, monitor: Rect, bound: Rect, all_monitors: &[Rect]) -> i32 {
    if all_monitors.len() <= 1 {
        return bound.y;
    }
    let ok = |y: i32| {
        let small = Rect {
            x: park_x,
            y,
            w: 1,
            h: 1,
        };
        let full = Rect {
            x: park_x,
            y,
            w: monitor.w.max(1),
            h: monitor.h.max(1),
        };
        is_strictly_nearest_monitor(small, monitor, all_monitors)
            && is_strictly_nearest_monitor(full, monitor, all_monitors)
    };
    if ok(bound.y) {
        return bound.y;
    }
    for d in [512, 1024, 2048, 4096, 8192, 16384, 32768] {
        let below = monitor.y.saturating_add(monitor.h).saturating_add(d);
        if ok(below) {
            return below;
        }
        let above = monitor.y.saturating_sub(monitor.h).saturating_sub(d);
        if ok(above) {
            return above;
        }
    }
    bound.y
}

#[cfg(test)]
pub(crate) fn parked_target_rect(
    park: i32,
    tile_rect: Rect,
    bound: Rect,
    _in_live_motion: bool,
) -> Rect {
    Rect {
        x: park,
        y: bound.y,
        ..tile_rect
    }
}

pub(crate) fn parked_target_rect_for_monitor(
    park: i32,
    tile_rect: Rect,
    monitor: Rect,
    bound: Rect,
    all_monitors: &[Rect],
) -> Rect {
    let y = park_y_for_monitor(park, monitor, bound, all_monitors);
    Rect {
        x: park,
        y,
        ..tile_rect
    }
}
/// Hidden-behind-overlay staging state for a brand-new `Effect::Open` window.
///
/// Windows 11 DWM clips `BeginPaint`'s `rcPaint` to empty for off-screen windows (at `park_x` or
/// tucked below the taskbar), leaving a resized newborn window unpainted until it actually occupies
/// on-screen pixels. While the `HWND_TOPMOST` overlay holds `t = 0` opaque stand-ins over the
/// existing tiles, we stage the opening window behind those stand-ins at full target size long
/// enough for `WM_PAINT` + WGC to capture a crisp full-size frame, then park it and start the slide.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OpenStage {
    /// Frame 0: overlay commits `t = 0` stand-ins while the opening window parks off-screen.
    ParkingFirst { rect: Rect },
    /// Frame 1+: overlay is opaque on screen; opening window moves behind it to `rect`.
    StagingOnScreen { rect: Rect },
    /// Opening window arrived at `rect`; `RedrawWindow` sent, waiting for WGC full-size frame.
    Capturing { rect: Rect, since_frame: u32 },
    /// Full-size painted capture acquired (or staging unavailable/timed out); slide may proceed.
    Ready,
}

/// Find an on-screen staging rectangle of size `(tile_rect.w, tile_rect.h)` that is 100% occluded
/// by the `t = 0` opaque stand-ins of moving neighbour tiles on `tile_monitor` and touches no
/// overlay hole. Prefers `tile_rect` itself, falling back to aligning inside any covering stand-in
/// so layouts with inter-tile gaps still hide the staged window completely.
// Per-frame renderer helper with 10 call sites (9 of them tests): a plain signature stays clearer than a struct.
#[allow(clippy::too_many_arguments)]
pub(crate) fn open_staging_rect(
    tile_id: isize,
    tile_rect: Rect,
    tile_monitor: &str,
    bound: Rect,
    tiles: &[Tile],
    origins: &HashMap<isize, Rect>,
    sprites: &[planor::anim::Sprite],
    holes: &[Rect],
) -> Option<Rect> {
    if tile_rect.w <= 0 || tile_rect.h <= 0 {
        return None;
    }
    let mut covers: Vec<Rect> = Vec::new();
    for other in tiles {
        if other.id == tile_id || other.pinned || other.hidden || other.monitor != tile_monitor {
            continue;
        }
        if sprites
            .iter()
            .any(|sp| sp.id == other.id && sp.effect.appears())
        {
            continue;
        }
        let o = origins.get(&other.id).copied().unwrap_or(other.rect);
        // Only moving tiles are guaranteed to have an opaque overlay stand-in rendered on frame 0.
        if o == other.rect {
            continue;
        }
        if let Some(c) = intersect(o, bound) {
            covers.push(c);
        }
    }
    if covers.is_empty() {
        return None;
    }
    let is_covered = |cand: Rect| -> bool {
        if intersect(cand, bound) != Some(cand) {
            return false;
        }
        if holes.iter().any(|&h| intersect(cand, h).is_some()) {
            return false;
        }
        let cand_l = cand.x;
        let cand_r = cand.x + cand.w;
        let cand_t = cand.y;
        let cand_b = cand.y + cand.h;
        let mut spans: Vec<(i32, i32)> = covers
            .iter()
            .filter(|c| c.y <= cand_t && c.y + c.h >= cand_b)
            .filter_map(|c| {
                let l = c.x.max(cand_l);
                let r = (c.x + c.w).min(cand_r);
                (r > l).then_some((l, r))
            })
            .collect();
        if spans.is_empty() {
            return false;
        }
        spans.sort_unstable();
        let mut covered_to = cand_l;
        for (l, r) in spans {
            if l > covered_to {
                return false;
            }
            covered_to = covered_to.max(r);
            if covered_to >= cand_r {
                return true;
            }
        }
        covered_to >= cand_r
    };
    if is_covered(tile_rect) {
        return Some(tile_rect);
    }
    for c in &covers {
        let left_aligned = Rect {
            x: c.x,
            y: c.y,
            w: tile_rect.w,
            h: tile_rect.h,
        };
        if is_covered(left_aligned) {
            return Some(left_aligned);
        }
        let right_aligned = Rect {
            x: c.x + c.w - tile_rect.w,
            y: c.y,
            w: tile_rect.w,
            h: tile_rect.h,
        };
        if is_covered(right_aligned) {
            return Some(right_aligned);
        }
    }
    None
}

/// Preserve a fullscreen window's OS dimensions when they are within 2 px of `tile_rect`
/// (e.g. Chromium borderless fullscreen at `h - 1`) so parking/unparking does not force a
/// swapchain resize (#77, #78).
pub(crate) fn fullscreen_preserved_rect(
    tile_rect: Rect,
    cur_frame: Option<Rect>,
    fullscreen: bool,
) -> Rect {
    if fullscreen
        && let Some(f) = cur_frame
        && (f.w - tile_rect.w).abs() <= 2
        && (f.h - tile_rect.h).abs() <= 2
    {
        return Rect {
            w: f.w,
            h: f.h,
            ..tile_rect
        };
    }
    tile_rect
}

/// What the settle check compares a window's current frame `got` with. A fullscreen window within 2 px of its nominal
/// rect keeps its own size (Chromium's borderless fullscreen at `h - 1`): the check runs ~250 ms after the scene
/// settled and the app may have resized itself since the scene was built, so the frame sampled then (`want`) is stale
/// and forcing it back makes the app resize its swapchain (#77, #78). Any other window is judged by `want`.
pub(crate) fn verify_want(want: Rect, fullscreen_nominal: Option<Rect>, got: Rect) -> Rect {
    match fullscreen_nominal {
        Some(nominal) => fullscreen_preserved_rect(nominal, Some(got), true),
        None => want,
    }
}

/// Only register settled parked proxies (thumbnails or WGC-backed peeks) for mouse-hook click
/// interception: live-scrolling and open-handoff windows must not swallow clicks (#75), while
/// settled WGC-backed peeks must remain clickable even if DWM thumbnail registration failed.
pub(crate) fn should_register_peek_hit(
    moving: bool,
    live: bool,
    open_handoff: bool,
    park_window: bool,
    thumb_ok: bool,
    drew_backing: bool,
) -> bool {
    !moving && !live && !open_handoff && park_window && (thumb_ok || drew_backing)
}

/// Partition on-screen landing placements into `(sync_landing, async_landing)`.
/// Tiles whose cross-monitor/newborn placeholder cover timed out are still busy handling
/// `WM_DPICHANGED` or initial resize; placing them via `SWP_ASYNCWINDOWPOS` avoids blocking the
/// render thread synchronously on a slow app while the delayed `verify` pass handles any drift.
pub(crate) fn partition_landing_placements(
    placements: &[(isize, Rect)],
    park: i32,
    cover_timed_out_ids: &HashSet<isize>,
    parking: &mut Vec<(isize, Rect)>,
    sync_landing: &mut Vec<(isize, Rect)>,
    async_landing: &mut Vec<(isize, Rect)>,
) {
    parking.clear();
    sync_landing.clear();
    async_landing.clear();
    for &(id, rect) in placements {
        if rect.x == park {
            parking.push((id, rect));
        } else if cover_timed_out_ids.contains(&id) {
            async_landing.push((id, rect));
        } else {
            sync_landing.push((id, rect));
        }
    }
}

/// For an `"open_close"` scene at `t >= 1.0`, return the combined on-screen landing placements
/// (`sync_landing` + `async_landing`) that should be placed asynchronously and tracked by
/// `open_landing` until arrival (or the 350 ms handoff timeout). Returns `None` for non-open/close
/// actions, mid-animation frames (`t < 1.0`), or when both landing lists are empty.
/// Actions whose last frame hands stand-ins over to the landed windows (kept until they arrive and DWM had time to
/// compose them). Without it a scroll's landing frame dropped the stand-ins before the moved windows were on screen:
/// one composition showed only wallpaper and the borders (#121).
pub(crate) fn handoff_action(action: &str) -> bool {
    match action {
        "open_close" | "fullscreen" | "resize" | "stack_switch" | "minimize" | "drag_reflow" => {
            true
        }
        // Injected fault `drop_handoff` (test mode only) restores the #121 bug.
        "scroll" => !crate::fault::is(crate::fault::Fault::DropHandoff),
        _ => false,
    }
}

/// Whether a window is above an overlay in the current top-level Z order.
unsafe fn window_above_overlay(window: isize, overlay: HWND) -> bool {
    unsafe {
        let mut above = GetWindow(overlay, GW_HWNDPREV);
        for _ in 0..4096 {
            if above.is_null() {
                return false;
            }
            if above == window as HWND {
                return true;
            }
            above = GetWindow(above, GW_HWNDPREV);
        }
        false
    }
}

/// Put a drawn overlay immediately above its fullscreen window, without raising it above unrelated
/// topmost windows or changing focus. A fullscreen window promoted to HWND_TOPMOST can otherwise
/// cover its own stand-in while its resized content is not yet composed.
unsafe fn keep_overlay_above_window(overlay: HWND, window: isize) -> bool {
    unsafe {
        if !window_above_overlay(window, overlay) {
            return true;
        }
        let previous = GetWindow(window as HWND, GW_HWNDPREV);
        if previous == overlay {
            return true;
        }
        let insert_after = if previous.is_null() {
            HWND_TOPMOST
        } else {
            previous
        };
        SetWindowPos(
            overlay,
            insert_after,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        ) != 0
    }
}

/// Carry vanished windows into a newer scene from their last drawn position. The renderer can skip
/// queued scenes, so a sprite in a skipped scene starts at its original position instead.
fn carry_vanishing_sprites(
    previous: &[planor::anim::Sprite],
    next: &mut Vec<planor::anim::Sprite>,
    next_tile_ids: &HashSet<isize>,
    progress: f64,
) {
    if progress >= 0.95 {
        return;
    }
    for sp in previous.iter().filter(|sp| sp.effect.vanishes()) {
        if next.iter().any(|n| n.id == sp.id) || next_tile_ids.contains(&sp.id) {
            continue;
        }
        let f = planor::anim::snap(
            sp.from,
            sp.to,
            planor::anim::sample(sp.effect, sp.from, sp.to, progress).rect,
        );
        // If the neighbour this sprite tucked under has closed too, finish on the top layer
        // instead of clipping against an anchor that is gone (Win+W 2026-12-16 #5).
        let underneath = sp.underneath.filter(|u| next_tile_ids.contains(&u.anchor));
        next.push(planor::anim::Sprite {
            from: Rect {
                x: f.x as i32,
                y: f.y as i32,
                w: f.w as i32,
                h: f.h as i32,
            },
            underneath,
            ..*sp
        });
    }
}

/// Paint order layer for tiles on a monitor during animated transitions (#73):
/// 0 = outgoing/off-screen tile (paints first / underneath),
/// 1 = ordinary unfocused on-screen tile,
/// 2 = focused/active on-screen tile (paints last / on top so outgoing tiles never punch through).
pub(crate) fn tile_paint_priority(tile_rect: Rect, bound: Rect, has_focus_color: bool) -> u8 {
    if intersect(tile_rect, bound).is_none() {
        0
    } else if has_focus_color {
        2
    } else {
        1
    }
}

/// True when an outgoing tile leaving the monitor during `drag_reflow` should stay anchored at its
/// pre-drop `tile_origin` underneath an incoming tile landing over `tile_origin`, instead of
/// sliding away in the opposite direction and ripping open a black/wallpaper gap (#73).
pub(crate) fn drag_reflow_anchor_outgoing(
    action: &str,
    tile_origin: Rect,
    tile_rect: Rect,
    bound: Rect,
    has_overlapping_incoming: bool,
) -> bool {
    action == "drag_reflow"
        && has_overlapping_incoming
        && intersect(tile_origin, bound).is_some()
        && intersect(tile_rect, bound).is_none()
}

/// Trim a lower-priority/outgoing proxy's clipped rect `bg` to exclude an overlapping
/// higher-priority/focused tile's visual rect `fg` along the strip axis (#73).
/// Guarantees ZERO pixel overlap between the two proxies (even when DWM thumbnails `kind=0`
/// are active, which ignore Direct2D draw order) while keeping 100% monitor coverage.
pub(crate) fn trim_rect_excluding_foreground(bg: Rect, fg: Rect, horizontal: bool) -> Option<Rect> {
    if intersect(bg, fg).is_none() {
        return Some(bg);
    }
    if horizontal {
        let left_w = (fg.x - bg.x).max(0);
        let right_x = fg.x + fg.w;
        let right_w = ((bg.x + bg.w) - right_x).max(0);
        if left_w == 0 && right_w == 0 {
            return None;
        }
        if left_w >= right_w {
            Some(Rect { w: left_w, ..bg })
        } else {
            Some(Rect {
                x: right_x,
                w: right_w,
                ..bg
            })
        }
    } else {
        let top_h = (fg.y - bg.y).max(0);
        let bot_y = fg.y + fg.h;
        let bot_h = ((bg.y + bg.h) - bot_y).max(0);
        if top_h == 0 && bot_h == 0 {
            return None;
        }
        if top_h >= bot_h {
            Some(Rect { h: top_h, ..bg })
        } else {
            Some(Rect {
                y: bot_y,
                h: bot_h,
                ..bg
            })
        }
    }
}

pub(crate) fn open_landing_items(
    action: &str,
    t: f64,
    sync_landing: &[Placement],
    async_landing: &[Placement],
) -> Option<Vec<Placement>> {
    if !handoff_action(action) || t < 1. || (sync_landing.is_empty() && async_landing.is_empty()) {
        return None;
    }
    let mut items = Vec::with_capacity(sync_landing.len() + async_landing.len());
    items.extend_from_slice(sync_landing);
    items.extend_from_slice(async_landing);
    Some(items)
}

fn rect_matches(got: Rect, want: Rect) -> bool {
    (got.x - want.x).abs() <= 2
        && (got.y - want.y).abs() <= 2
        && (got.w - want.w).abs() <= 2
        && (got.h - want.h).abs() <= 2
}

/// A freshly moved sprite still needs DWM compositions after its OS frame reaches `want`.
/// Already-arrived windows that did not move in this frame need no additional handoff.
pub(crate) fn needs_open_landing(
    id: isize,
    origin: Rect,
    want: Rect,
    async_landing: &[Placement],
    current_frame: Option<Rect>,
    freshly_placed: bool,
) -> bool {
    if freshly_placed {
        return true;
    }
    if current_frame.is_some_and(|got| rect_matches(got, want)) {
        return false;
    }
    origin != want || async_landing.contains(&(id, want))
}

/// Longest a starting app's still-native window is covered by the theme-coloured placeholder
/// (N-061, owner-approved 2026-12-15). Bounded so a hung app never stays hidden behind it.
pub(crate) const OPEN_NATIVE_PLACEHOLDER_MAX_MS: u64 = 600;

/// The host-clipped rectangle of the theme-coloured placeholder over an opening window's real
/// frame (N-061): `Some` when the window is the `Open` sprite, has no usable picture yet, is still
/// visible on this monitor, is not sitting on its staging rect (that one already hides behind a
/// covering stand-in), and the bounded wait has not expired. The foreign window is never
/// re-cloaked or hidden: a card in the overlay covers its unpainted frame.
pub(crate) fn open_native_placeholder(
    effect: planor::anim::Effect,
    has_picture: bool,
    staged_at: Option<Rect>,
    actual: Option<Rect>,
    host: Rect,
    elapsed_ms: u64,
) -> Option<Rect> {
    if !matches!(effect, planor::anim::Effect::Open)
        || has_picture
        || elapsed_ms >= OPEN_NATIVE_PLACEHOLDER_MAX_MS
    {
        return None;
    }
    let actual = actual?;
    if staged_at.is_some_and(|r| rect_matches(actual, r)) {
        return None;
    }
    intersect(actual, host)
}

/// Recompute 1:1 thumbnail
/// asynchronously after settling. Returns `None` when unchanged.
pub(crate) fn refresh_thumb_props_if_resized(
    tile: Rect,
    clip: Rect,
    prev_source_size: (i32, i32),
    new_source_size: (i32, i32),
    insets: (i32, i32),
    host_origin: (i32, i32),
) -> Option<(Rect, Rect)> {
    if new_source_size == prev_source_size {
        return None;
    }
    proxy_blit_rects(tile, clip, new_source_size, insets, host_origin)
}

/// An off-monitor window cannot show through a moving overlay gap, even when its async park
/// has not reached the logical park column. Check every monitor, not just the window's target.
fn park_blocks_motion(
    want: Rect,
    actual: Option<Rect>,
    park: i32,
    monitors: &[(String, Rect, Rect)],
) -> bool {
    want.x == park
        && actual.is_some_and(|r| {
            monitors
                .iter()
                .any(|(_, _, bounds)| intersect(r, *bounds).is_some())
        })
}

fn intersect(a: Rect, b: Rect) -> Option<Rect> {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let w = (a.x + a.w).min(b.x + b.w) - x;
    let h = (a.y + a.h).min(b.y + b.h) - y;
    (w > 0 && h > 0).then_some(Rect { x, y, w, h })
}
/// Index of the hole that is the dragged window's own live frame: the hole lying (at least 80% of ITS area)
/// inside the cue's held rect, which is that frame; the largest overlap wins. Holes are clipped to the monitor, so
/// the fraction is taken of the hole, not of the held rect (a window straddling a screen edge). `None` when no hole fits.
pub(crate) fn dragged_hole_index(held: Rect, holes: &[Rect]) -> Option<usize> {
    holes
        .iter()
        .enumerate()
        .map(|(i, h)| {
            (
                i,
                h.w as i64 * h.h as i64,
                intersect(*h, held).map_or(0i64, |r| r.w as i64 * r.h as i64),
            )
        })
        .filter(|(_, area, a)| *area > 0 && *a * 5 >= *area * 4)
        .max_by_key(|(_, _, a)| *a)
        .map(|(i, _, _)| i)
}
/// Filter `holes` to only those that intersect at least one active DWM thumbnail rect.
/// Direct2D borders/zones/cards are masked inside `Surface::draw`, so `SetWindowRgn` is only
/// needed when a DWM thumbnail overlaps an unmanaged window.
pub(crate) fn holes_intersecting_rects(holes: &[Rect], rects: &[Rect], out: &mut Vec<Rect>) {
    out.clear();
    if rects.is_empty() || holes.is_empty() {
        return;
    }
    for &h in holes {
        if rects.iter().any(|&r| intersect(h, r).is_some()) {
            out.push(h);
        }
    }
}
/// Region holes to cut BEFORE a DWM thumbnail is made or kept visible at `clip` (#110 review R1/R2): the holes
/// already applied plus every hole of `holes` that `clip` intersects, in `holes` order, or `None` when every such
/// hole is already cut. A visible thumbnail is composed by DWM as soon as its properties change, so moving an
/// already-visible one (scroll start) or showing a settled peek (scroll end) before the frame's region holes are
/// applied covered topmost windows (a PiP player) for a frame. Holes nothing visible overlaps are not cut, so a
/// steady scroll past a PiP costs no `SetWindowRgn`.
pub(crate) fn holes_needed_before_showing(
    applied: &[Rect],
    holes: &[Rect],
    clip: Rect,
) -> Option<Vec<Rect>> {
    if holes
        .iter()
        .all(|&h| applied.contains(&h) || intersect(h, clip).is_none())
    {
        return None;
    }
    let mut out: Vec<Rect> = holes
        .iter()
        .copied()
        .filter(|&h| applied.contains(&h) || intersect(h, clip).is_some())
        .collect();
    for &h in applied {
        if !out.contains(&h) {
            out.push(h);
        }
    }
    Some(out)
}
/// Effective stand-in rect for a tile during motion or open/close async handoff:
/// keeps the window's original size while the stand-in glides so neither the bitmap nor the
/// focus border jumps ahead of the real window resize.
pub(crate) fn stand_in_rect(origin: Rect, current: Rect, t: f64, open_handoff: bool) -> Rect {
    if t < 1. || open_handoff {
        Rect {
            w: origin.w,
            h: origin.h,
            ..current
        }
    } else {
        current
    }
}
/// A free touchpad scroll parks every visible real window and draws live captured pictures. When the gesture
/// ends the settle scene starts with origins already at the final rects, so the old motion checks think nothing
/// moved: without this handoff the stand-ins would be dropped on the first frame and the still-parked real windows
/// would be moved on screen before DWM paints them (the desktop-colour flash in Win+W 2026-12-14 #192/#207).
/// Returns (keep real windows parked this frame, keep drawing the captured stand-in).
pub(crate) fn post_live_scroll_stand_in(
    was_live_proxy: bool,
    t: f64,
    open_handoff: bool,
) -> (bool, bool) {
    let keep = was_live_proxy && (t < 1. || open_handoff);
    (keep && t < 1., keep)
}

/// Separate the drawing stand-in rect (`rs`) and its draw clip from the parking decision, which
/// must be computed from `final_rect` against `bound`. Otherwise, a shrinking tile at `x > 0`
/// during `open_handoff` overflows `bound` at its origin width and gets parked off-screen, while
/// a growing tile whose final rect overflows `bound` would be placed unclipped.
#[allow(clippy::too_many_arguments)]
pub(crate) fn tile_stand_in_and_park(
    origin: Rect,
    current: Rect,
    final_rect: Rect,
    bound: Rect,
    t: f64,
    open_handoff: bool,
    moving: bool,
    live_proxy: bool,
    pinned: bool,
    preview: bool,
    hidden: bool,
) -> (Rect, Option<Rect>, bool, bool) {
    let final_clip = if hidden {
        None
    } else {
        intersect(final_rect, bound)
    };
    let park_window =
        !pinned && (moving || live_proxy || final_clip != Some(final_rect) || preview || hidden);
    let tile_moved = origin != final_rect;
    // When `t >= 1` and the tile is parked (e.g. clipped), draw it at its final size instead of
    // holding the old origin size (otherwise if all moved tiles end parked, the scene finishes on
    // the handoff frame with a stale stand-in size).
    let hold_origin_size = open_handoff && !park_window && tile_moved;
    let rs = stand_in_rect(origin, current, t, hold_origin_size);
    let draw_clip = if hidden { None } else { intersect(rs, bound) };
    let proxy = park_window || (!pinned && open_handoff && tile_moved);
    (rs, draw_clip, park_window, proxy)
}
/// When an underneath open/close sprite is playing on this monitor and a neighbouring tile is
/// shrinking (e.g. 1 -> 2 open), clip that shrinking tile's stand-in to its interpolated rect
/// `current` so its trailing edge pulls back smoothly and reveals the underneath sprite emerging
/// from behind it (and stays clipped during async handoff so it does not flash back over the
/// newly landed window).
pub(crate) fn shrink_clip_for_underneath(
    clip: Rect,
    origin: Rect,
    current: Rect,
    final_rect: Rect,
    has_underneath: bool,
) -> Option<Rect> {
    if has_underneath && (origin.w > final_rect.w || origin.h > final_rect.h) {
        intersect(clip, current)
    } else {
        Some(clip)
    }
}
/// A window that grows into the space a closing or minimizing neighbour leaves must be shown as the
/// real window at its final rect at once. The stand-in resizing path can only paint its old 1:1 bitmap
/// and fills the uncovered growth with a solid matte, which flashed as a dark band beside the closing
/// window (#194). Appearing and vanishing windows have their own sprites; other motions keep the
/// captured stand-in so drags and scrolls stay cheap.
pub(crate) fn snap_growing_tile_for_handoff(
    action: &str,
    has_sprite: bool,
    origin: Rect,
    target: Rect,
    work: Rect,
) -> bool {
    let handoff = matches!(action, "open_close" | "minimize");
    let grows = target.w > origin.w + 2 || target.h > origin.h + 2;
    // A remaining window that grows into the full work area must snap even when its old strip
    // position was scrolled off-monitor (Win+W 2026-12-16 #5 double close): otherwise its
    // resizing stand-in only covers the part it has grown so far and leaves a blank region
    // while closing sprites slide out.
    let fills_work = target.x <= work.x + 2
        && target.y <= work.y + 2
        && target.x + target.w + 2 >= work.x + work.w
        && target.y + target.h + 2 >= work.y + work.h;
    // The origin may be an in-flight animated rect that crosses the monitor edge (for example a
    // newborn window interrupted mid-open, Win+W 2026-12-16 #6): it still overlaps the target,
    // and snapping the real window to the target avoids sliding an origin-sized proxy across the
    // screen with nothing covering the rest of the slot.
    handoff
        && !has_sprite
        && grows
        && origin.w > 0
        && origin.h > 0
        && (intersect(target, origin).is_some() || fills_work)
}
/// Resolve an underneath sprite's clip against its neighbour's visual rect. When the neighbour now
/// covers the whole monitor (a remaining window snapped to the vacated space), clipping against its
/// new rect would drop the closing sprite completely; draw the sprite on top clipped to the
/// monitor instead of to the neighbour's old edge, so it stays visible while it leaves
/// (Win+W 2026-12-16 #5).
pub(crate) fn resolve_underneath_sprite_clip(
    bound: Rect,
    anchor_visual: Rect,
    side: planor::anim::ClipSide,
) -> Option<(Rect, bool)> {
    match planor::anim::clip_rect_for_underneath(bound, anchor_visual, side) {
        Some(clip) => Some((clip, false)),
        None if intersect(anchor_visual, bound) == Some(bound) => Some((bound, true)),
        None => None,
    }
}
/// While a scene is actively animating (`t < 1.`), keep a parked resizing tile at its pre-scene
/// `origin` size instead of sending a `WM_SIZE` off-screen:
/// - avoids mid-animation Chromium/Electron reflows that stall DWM (`dwm_flush` 40-80 ms);
/// - keeps the window's DWM thumbnail / WGC source at its origin size so shrinking stand-ins do not
///   collapse before the underneath sprite emerges;
/// - avoids off-screen Chromium layout throttling so landing on-screen at `t >= 1.` reflows cleanly.
pub(crate) fn parked_motion_rect(origin: Rect, effective: Rect, t: f64, fullscreen: bool) -> Rect {
    if t < 1.
        && !fullscreen
        && (origin.w != effective.w || origin.h != effective.h)
        && origin.w > 0
        && origin.h > 0
    {
        Rect {
            w: origin.w,
            h: origin.h,
            ..effective
        }
    } else {
        effective
    }
}
/// Only apply DWM invisible-border insets to a DWM thumbnail when `DwmQueryThumbnailSourceSize`
/// actually includes those borders (`source_size > tile_size + 2`). Windows 11 often returns the
/// visible frame size directly, where subtracting `win32::insets` shifts the thumbnail left by 7-8 px.
pub(crate) fn thumbnail_insets(
    source_size: (i32, i32),
    tile_size: (i32, i32),
    dwm_insets: (i32, i32),
) -> (i32, i32) {
    (
        if source_size.0 > tile_size.0 + 2 {
            dwm_insets.0
        } else {
            0
        },
        if source_size.1 > tile_size.1 + 2 {
            dwm_insets.1
        } else {
            0
        },
    )
}
/// Resolve the effective DWM thumbnail source bounds and left/top border crop (#79).
/// Windows 11 often returns `DWMWA_EXTENDED_FRAME_BOUNDS` from `DwmQueryThumbnailSourceSize`
/// even though `DwmUpdateThumbnailProperties::rcSource` is indexed in `GetWindowRect` pixels
/// (starting at the invisible 7-8 px resize border). When `GetWindowRect` is wider/taller than
/// `dwm_size` and the window has positive DWM border insets, use `outer_size` so `rcSource`
/// crops the invisible left/top border without clipping the right/bottom edge.
pub(crate) fn thumbnail_source_and_insets(
    dwm_size: (i32, i32),
    outer_size: Option<(i32, i32)>,
    tile_size: (i32, i32),
    dwm_insets: (i32, i32),
) -> ((i32, i32), (i32, i32)) {
    let src_w = match outer_size {
        Some((ow, _)) if dwm_insets.0 > 0 && ow > dwm_size.0 + 2 => ow,
        _ => dwm_size.0,
    };
    let src_h = match outer_size {
        Some((_, oh)) if dwm_insets.1 > 0 && oh > dwm_size.1 + 2 => oh,
        _ => dwm_size.1,
    };
    let src_size = (src_w, src_h);
    let insets = thumbnail_insets(src_size, tile_size, dwm_insets);
    (src_size, insets)
}

/// Deduplicate asynchronous `SetWindowPos` calls within a scene epoch so slow-reflowing apps
/// (Chromium/Electron, WinUI 3) are not flooded with 60 Hz `SWP_ASYNCWINDOWPOS` storms while
/// processing the first resize/park command. Retries only after `retry_after` elapses.
pub(crate) fn filter_unsent_async_placements(
    sent: &mut HashMap<(u64, isize), (Rect, Instant)>,
    epoch: u64,
    items: &[Placement],
    now: Instant,
    retry_after: Duration,
) -> Vec<Placement> {
    let mut out = Vec::with_capacity(items.len());
    for &(id, want) in items {
        let already_in_flight = sent.get(&(epoch, id)).is_some_and(|&(prev_rect, prev_at)| {
            prev_rect == want && now.duration_since(prev_at) < retry_after
        });
        if !already_in_flight {
            sent.insert((epoch, id), (want, now));
            out.push((id, want));
        }
    }
    out
}

/// Compute non-deforming 1:1 GPU `(src, dst)` blit slice for a resizing tile's frozen pre-resize
/// bitmap drawn at its interpolated desktop rectangle `r`, clipped to `clip`.
///
/// Always maintains strict 1:1 pixel ratio (`src.w == dst.w`, `src.h == dst.h`) with ZERO
/// horizontal/vertical stretching and ZERO 1 px edge-column smearing. When growing beyond the
/// captured bitmap dimensions, the caller paints a clean theme-matched matte backdrop behind the
/// 1:1 window content.
/// Compute strict 1:1 non-deforming `(src, dst, needs_backdrop)` for a `FullscreenEnter` or
/// `FullscreenExit` sprite animated at desktop rect `frame_r` from pre-switch capture `src_full`.
/// Compute the visible interior rectangle inside a WGC capture bitmap, stripping both side insets
/// (`insets.0`), the top inset (`insets.1`), and the invisible Windows 11 bottom resize shadow by
/// clamping to `visible_size` (matching `proxy_blit_rects`).
pub(crate) fn capture_visible_src_rect(
    capture_size: (i32, i32),
    visible_size: (i32, i32),
    insets: (i32, i32),
) -> Rect {
    let ox = insets.0.max(0);
    let oy = insets.1.max(0);
    let max_w = (capture_size.0 - 2 * ox).max(1);
    let max_h = (capture_size.1 - oy).max(1);
    Rect {
        x: ox,
        y: oy,
        w: if visible_size.0 > 0 {
            max_w.min(visible_size.0)
        } else {
            max_w
        },
        h: if visible_size.1 > 0 {
            max_h.min(visible_size.1)
        } else {
            max_h
        },
    }
}

/// True when a growing resizing tile still has visible clipped pixels on screen (`r_clip`) that
/// extend past the captured 1:1 bitmap (`src_full`), so it needs a matte backdrop even if the 1:1
/// body itself was scrolled past the monitor edge.
pub(crate) fn resizing_tile_needs_backdrop(r: Rect, r_clip: Rect, src_full: Rect) -> bool {
    r_clip.w > 0 && r_clip.h > 0 && (r.w > src_full.w || r.h > src_full.h)
}

/// True when an `OpenLanding` timeout should synchronously rescue `want` for a tile. Skips
/// destroyed (`got == None`), minimized (`is_iconic` or Windows iconic parking rect), invisible,
/// or already-landed windows so timeout rescue never unminimizes or flags a gone window.
pub(crate) fn open_landing_needs_rescue(
    got: Option<Rect>,
    want: Rect,
    is_iconic: bool,
    is_visible: bool,
) -> bool {
    if is_iconic || !is_visible {
        return false;
    }
    let Some(g) = got else {
        return false;
    };
    if g.x <= -30000 && g.y <= -30000 {
        return false;
    }
    !rect_matches(g, want)
}

const FULLSCREEN_SNAPSHOT_WAIT_MS: u64 = 250;

/// Never stretches or squashes the window or title bar; when `frame_r` exceeds `src_full`, returns
/// `needs_backdrop = true` so the caller paints a clean rounded matte canvas behind the 1:1 window.
pub(crate) fn fullscreen_sprite_blit(
    frame_r: Rect,
    src_full: Rect,
    host_origin: (i32, i32),
) -> Option<(Rect, Rect, bool)> {
    if frame_r.w <= 0 || frame_r.h <= 0 || src_full.w <= 0 || src_full.h <= 0 {
        return None;
    }
    let vis_w = frame_r.w.min(src_full.w);
    let vis_h = frame_r.h.min(src_full.h);
    let src = Rect {
        x: src_full.x,
        y: src_full.y,
        w: vis_w,
        h: vis_h,
    };
    let dst = Rect {
        x: frame_r.x - host_origin.0,
        y: frame_r.y - host_origin.1,
        w: vis_w,
        h: vis_h,
    };
    let needs_backdrop = frame_r.w > src_full.w || frame_r.h > src_full.h;
    Some((src, dst, needs_backdrop))
}

/// A fullscreen sprite needs a capture that covers its source rectangle before the renderer can move the live
/// window off-screen. Larger captures are valid: the blitter crops them to `sp.from` and keeps a strict 1:1 scale.
pub(crate) fn fullscreen_snapshot_ready(
    sp: &planor::anim::Sprite,
    capture_size: (i32, i32),
) -> bool {
    matches!(
        sp.effect,
        planor::anim::Effect::FullscreenEnter | planor::anim::Effect::FullscreenExit
    ) && capture_size.0 > 0
        && capture_size.1 > 0
        && capture_size.0.saturating_add(24) >= sp.from.w
        && capture_size.1.saturating_add(24) >= sp.from.h
}

/// Only newborn appearing sprites (`Open` / `Restore`) park immediately on frame 0 so the newly
/// created OS window never flashes on screen. Already-visible `FullscreenEnter` / `FullscreenExit`
/// windows must defer parking/resizing until frame 1 after frame 0's `DwmFlush` commits the opaque
/// overlay so they never flash raw resizing or wallpaper on frame 0 (#71).
pub(crate) fn should_park_immediately_on_frame_0(
    id: isize,
    sprites: &[planor::anim::Sprite],
) -> bool {
    sprites.iter().any(|sp| sp.id == id && sp.effect.appears())
}

/// Target size for parking a sprite-owned window during `t < 1.`.
/// For `FullscreenEnter` / `FullscreenExit`, keep `sp.from` size while parked so the app does not
/// trigger a mid-animation DXGI/XAML swapchain rebuild at ~90 ms that stalls DWM mid-slide (#72).
/// The actual resize happens once at `t = 1.` behind the opaque `fullscreen` handoff overlay.
pub(crate) fn fullscreen_park_rect(sp: &planor::anim::Sprite, tile_rect: Rect) -> Rect {
    if matches!(
        sp.effect,
        planor::anim::Effect::FullscreenEnter | planor::anim::Effect::FullscreenExit
    ) && sp.from.w > 0
        && sp.from.h > 0
    {
        sp.from
    } else {
        tile_rect
    }
}

pub(crate) fn resizing_blit_slices(
    r: Rect,
    clip: Rect,
    src_full: Rect,
    host_origin: (i32, i32),
) -> Vec<(Rect, Rect)> {
    let mut out = Vec::new();
    if r.w <= 0 || r.h <= 0 || clip.w <= 0 || clip.h <= 0 || src_full.w <= 0 || src_full.h <= 0 {
        return out;
    }
    let vis_w = r.w.min(src_full.w);
    let vis_h = r.h.min(src_full.h);
    let body = Rect {
        x: r.x,
        y: r.y,
        w: vis_w,
        h: vis_h,
    };
    if let Some(bc) = intersect(body, clip) {
        out.push((
            Rect {
                x: src_full.x + (bc.x - r.x),
                y: src_full.y + (bc.y - r.y),
                w: bc.w,
                h: bc.h,
            },
            Rect {
                x: bc.x - host_origin.0,
                y: bc.y - host_origin.1,
                w: bc.w,
                h: bc.h,
            },
        ));
    }
    out
}

/// True when a shrinking tile's real OS window
/// behind its own opaque frozen overlay bitmap while the animation plays:
/// `final_rect ⊆ origin` guarantees `interpolate(origin, final_rect, t)` covers `final_rect`
/// for every `t ∈ [0, 1]`, so the app reflows unthrottled in parallel with the 180 ms slide and is
/// already ready at `t = 1.` (no post-animation secondary resize).
pub(crate) fn can_preresize_on_screen(
    origin: Rect,
    final_rect: Rect,
    bound: Rect,
    has_frozen_bitmap: bool,
    holes_overlap: bool,
) -> bool {
    has_frozen_bitmap
        && !holes_overlap
        && origin != final_rect
        && (origin.w != final_rect.w || origin.h != final_rect.h)
        && intersect(final_rect, bound) == Some(final_rect)
        && intersect(final_rect, origin) == Some(final_rect)
}
/// True if a delayed post-settle verify check should report a real minimum-size constraint via
/// `Event::Rejected`: requires matching scene epoch, a responsive (non-hung) window, a size larger
/// than requested, a stable size across consecutive verify checks, AND confirmation against the
/// app's real `WM_GETMINMAXINFO` minimum (so a slow app that has not yet resized, or a timed-out
/// cover/handoff, never permanently undoes a user's resize).
#[allow(clippy::too_many_arguments)]
pub(crate) fn should_verify_reject(
    verify_epoch: u64,
    current_epoch: u64,
    want: Rect,
    prev: Option<Rect>,
    got: Rect,
    hung: bool,
    min_track: (i32, i32),
) -> bool {
    if verify_epoch != current_epoch || hung {
        return false;
    }
    let w_over = got.w > want.w + 1;
    let h_over = got.h > want.h + 1;
    if !(w_over || h_over) {
        return false;
    }
    if !prev.is_some_and(|p| (p.w - got.w).abs() <= 1 && (p.h - got.h).abs() <= 1) {
        return false;
    }
    (w_over && min_track.0 > want.w + 1 && got.w <= min_track.0 + 2)
        || (h_over && min_track.1 > want.h + 1 && got.h <= min_track.1 + 2)
}
/// True when a responsive window keeps a smaller frame than the one requested on one axis while
/// matching the requested size on the other axis (within 2 px). That is an aspect-ratio-locked or
/// maximum-size-capped app (the Android emulator phone window): it applied the placement and only
/// one dimension is constrained. A slow app that has not resized yet still sits at its old size on
/// both axes and is not reported.
pub(crate) fn should_verify_shrink(want: Rect, got: Rect) -> bool {
    let narrower = got.w < want.w - 1 && (got.h - want.h).abs() <= 2;
    let shorter = got.h < want.h - 1 && (got.w - want.w).abs() <= 2;
    narrower || shorter
}
/// True if an `open_landing` item has arrived: either within 2 px of target position and at least
/// `want - 2` in size, OR positioned within 2 px with a size that has *changed from `origin`* and
/// stayed stable for 3 consecutive polls (handles character-grid terminals without prematurely
/// accepting an in-place grow that is still at its old size).
pub(crate) fn open_landing_item_arrived(
    origin: Rect,
    want: Rect,
    got: Rect,
    stable: &mut Option<(Rect, u8)>,
) -> bool {
    let pos_ok = (got.x - want.x).abs() <= 2 && (got.y - want.y).abs() <= 2;
    if !pos_ok {
        *stable = None;
        return false;
    }
    if got.w >= want.w - 2 && got.h >= want.h - 2 {
        return true;
    }
    let size_changed_from_origin = (got.w - origin.w).abs() > 1 || (got.h - origin.h).abs() > 1;
    if !size_changed_from_origin {
        *stable = None;
        return false;
    }
    let count = match stable {
        Some((prev, n)) if (prev.w - got.w).abs() <= 1 && (prev.h - got.h).abs() <= 1 => {
            *n = n.saturating_add(1);
            *n
        }
        _ => {
            *stable = Some((got, 1));
            1
        }
    };
    count >= 3
}
/// True when an `"idle"` scene with no forced placement or covers already matches every target's
/// real OS frame within 2 px (including parked windows at `park`), so `win32::place` can be skipped.
pub(crate) fn all_targets_already_placed(
    action: &str,
    force_place: bool,
    has_covers: bool,
    placements: &[(isize, Rect)],
    frame_of: impl Fn(isize) -> Option<Rect>,
) -> bool {
    if action != "idle" || force_place || has_covers || placements.is_empty() {
        return false;
    }
    placements.iter().all(|&(id, target)| {
        frame_of(id).is_some_and(|got| {
            (got.x - target.x).abs() <= 2
                && (got.y - target.y).abs() <= 2
                && (got.w - target.w).abs() <= 2
                && (got.h - target.h).abs() <= 2
        })
    })
}
/// True when at least one on-screen target (or cover placement) differs from its real OS frame
/// by more than 2 px. Used to decide whether a settled scene needs a delayed `VerifyState` pass:
/// focus-only hotkeys (e.g. Alt+Left to an already-visible tile) move zero windows and must not
/// schedule a 250 ms verify pass that would snap back a subsequent external `SetWindowPos` resize.
pub(crate) fn any_on_screen_target_moved(
    park: i32,
    has_covers: bool,
    placements: &[(isize, Rect)],
    frame_of: impl Fn(isize) -> Option<Rect>,
) -> bool {
    has_covers
        || placements.iter().any(|&(id, target)| {
            target.x != park
                && frame_of(id).is_none_or(|got| {
                    (got.x - target.x).abs() > 2
                        || (got.y - target.y).abs() > 2
                        || (got.w - target.w).abs() > 2
                        || (got.h - target.h).abs() > 2
                })
        })
}
/// Latch whether any frame of `epoch` moved an on-screen window (or had forced/cover placement).
/// On the final frame of an eased animation the remaining delta can be `<= 2 px`, so deciding
/// per scene epoch ensures `VerifyState` still runs after animated moves while zero-movement
/// focus-only scenes skip it.
pub(crate) fn update_scene_moved(
    scene_moved: &mut (u64, bool),
    epoch: u64,
    frame_moved: bool,
) -> bool {
    if scene_moved.0 == epoch {
        scene_moved.1 |= frame_moved;
    } else {
        *scene_moved = (epoch, frame_moved);
    }
    scene_moved.1
}
fn interpolate(a: Rect, b: Rect, t: f64) -> Rect {
    let f = |a, b| (a as f64 + (b as f64 - a as f64) * t).round() as i32;
    Rect {
        x: f(a.x, b.x),
        y: f(a.y, b.y),
        w: f(a.w, b.w),
        h: f(a.h, b.h),
    }
}
type Placement = (isize, Rect);
/// True when an async landing for this exact scene epoch is already in flight: its scene is re-rendered only to
/// keep the stand-ins visible, and re-issuing synchronous placements would repeat identical `PLACE` calls every
/// frame for a slow app.
pub(crate) fn landing_in_flight_for_epoch(
    open_landing_epoch: Option<u64>,
    scene_epoch: u64,
) -> bool {
    open_landing_epoch == Some(scene_epoch)
}
/// How long the same window+target placement is not sent again while an app has not yet shown it in its frame
/// (slow Chromium/Explorer resizes). A new target, or returning to an earlier target, is always sent at once.
pub(crate) const PLACEMENT_RETRY: Duration = Duration::from_millis(90);
/// Coalesces repeated identical placement attempts for slow apps: overlay-only re-renders, duplicate verify
/// passes and frame-rate re-renders must not flood an app with the same `SetWindowPos` every few milliseconds.
#[derive(Default)]
pub(crate) struct PlacementThrottle {
    last: HashMap<isize, (Rect, Instant)>,
}
impl PlacementThrottle {
    pub(crate) fn filter(
        &mut self,
        items: &[Placement],
        now: Instant,
        retry: Duration,
    ) -> Vec<Placement> {
        self.last
            .retain(|_, (_, at)| now.saturating_duration_since(*at) < Duration::from_secs(2));
        let mut out = Vec::with_capacity(items.len());
        for &(id, rect) in items {
            if let Some(&(prev, at)) = self.last.get(&id)
                && prev == rect
                && now.saturating_duration_since(at) < retry
            {
                continue;
            }
            self.last.insert(id, (rect, now));
            out.push((id, rect));
        }
        out
    }
    pub(crate) fn clear(&mut self) {
        self.last.clear();
    }
}
struct OpenLanding {
    epoch: u64,
    started: Instant,
    items: Vec<(isize, Rect, Rect)>,
    stable: HashMap<isize, (Rect, u8)>,
    /// DWM composition count when every item was first seen arrived: the landed windows are only on screen a
    /// composition or two later, so the stand-ins stay until then (#121).
    arrived_frame: Option<u64>,
    /// Last failed timeout rescue attempt. Keep the stand-in over a parked window and retry at a bounded rate.
    last_rescue: Option<Instant>,
}
struct VerifyState {
    epoch: u64,
    at: Instant,
    /// When the settled scene's verify schedule started.
    started: Instant,
    /// Index into `VERIFY_POLL_MS` of the poll due at `at`.
    poll: usize,
    items: Vec<Placement>,
    /// Fullscreen tiles of the verified scene and their nominal rect: judged against the window's current frame (see
    /// `verify_want`), not the one the scene was built with.
    fullscreen: HashMap<isize, Rect>,
    prev_frames: HashMap<isize, Rect>,
}
/// Delay of each post-settle verify poll after the settled scene was observed, in milliseconds. The first two polls
/// are the original 250/400 ms checks. The later polls catch an app that accepts the requested frame first and only
/// snaps back to its own size a few hundred milliseconds later (the Android emulator does this about 300 ms after a
/// placement): only a frame that stays identical across two polls is adopted, and nothing is re-placed by then.
const VERIFY_POLL_MS: [u64; 5] = [250, 400, 700, 1000, 1300];
type SourceKey = (isize, usize);
type SourceJob = (String, u64, SourceKey, SendDevice);

/// One capture creation result from the capture worker to the render thread. While unclaimed it
/// owns the WGC core through `ReapOnDrop`, so a dropped delivery (receiver disconnected, channel
/// send failed, render state torn down) retires the core through `CAPTURE_REAPER` instead of
/// closing it on the dropping thread.
struct SourceDelivery {
    mon: String,
    generation: u64,
    key: SourceKey,
    ms: u128,
    made: Option<std::result::Result<ReapOnDrop<SourceCore>, String>>,
}
impl SourceDelivery {
    fn new(
        mon: String,
        generation: u64,
        key: SourceKey,
        made: std::result::Result<SourceCore, String>,
        ms: u128,
    ) -> Self {
        let made = match made {
            Ok(core) => Ok(ReapOnDrop::new(core, capture_reaper())),
            Err(e) => Err(e),
        };
        Self {
            mon,
            generation,
            key,
            ms,
            made: Some(made),
        }
    }
    /// Claim the result on the render thread. The wrapper no longer owns a core afterwards.
    fn take_result(&mut self) -> std::result::Result<SourceCore, String> {
        match self.made.take() {
            Some(Ok(mut wrapped)) => wrapped
                .take()
                .ok_or_else(|| "capture core missing after delivery claim".to_string()),
            Some(Err(e)) => Err(e),
            None => Err("capture result already claimed".to_string()),
        }
    }
}
type SourceDone = SourceDelivery;

fn warm_hosts(
    monitors: Vec<(String, Rect)>,
    hosts: &mut BTreeMap<String, Host>,
    next_gen: &mut u64,
) {
    for (n, b) in monitors {
        if hosts.get(&n).is_some_and(|h| h.b != b) {
            hosts.remove(&n);
        }
        if let std::collections::btree_map::Entry::Vacant(e) = hosts.entry(n) {
            let generation = *next_gen;
            *next_gen += 1;
            let started = Instant::now();
            if let Ok(h) = Host::new(generation, b) {
                e.insert(h);
            }
            crate::diag::trace(format!(
                "WARM host {}x{} took {} ms",
                b.w,
                b.h,
                started.elapsed().as_millis()
            ));
        }
    }
}

struct PresentInfo {
    t: f64,
    park: i32,
    any_cover_active: bool,
    open_handoff: bool,
    time: Instant,
    render_start: Instant,
    retries: u32,
    placement_us: u64,
    did_place: bool,
}

/// Underneath sprite awaiting anchor clip resolution: sprite, underneath rule, rect, border, owning tile and rect.
type PendingSprite = (
    SpriteDraw,
    planor::anim::Underneath,
    Rect,
    Option<(Rect, u32)>,
    (isize, Rect),
);
/// Underneath card awaiting anchor clip resolution: card, underneath rule, rect, border.
type PendingCard = (
    CardDraw,
    planor::anim::Underneath,
    Rect,
    Option<(Rect, u32)>,
);
/// Border drawn this frame for obs frame records: desktop rect, desktop clip, RGB color, solid width, radius.
type ObsBorder = (i32, i32, i32, i32, i32, i32, i32, i32, u32, u8, u8);

#[derive(Default)]
struct FrameScratch {
    placements: Vec<Placement>,
    cover_placements: Vec<Placement>,
    unsent_covers: Vec<Placement>,
    settled_tiles: Vec<planor::SettledTile>,
    hits: Vec<(Rect, isize)>,
    next: HashMap<isize, Rect>,
    parking: Vec<Placement>,
    landing: Vec<Placement>,
    async_landing: Vec<Placement>,
    rejected: Vec<Placement>,
    actuals: Vec<Placement>,
    verify_items: Vec<Placement>,
    lines: Vec<BorderLine>,
    backdrops: Vec<(Rect, u32)>,
    backing: Vec<(Rect, Rect, ID2D1Bitmap1, f32)>,
    /// Animated window snapshots drawn this frame (GPU `DrawBitmap` with opacity), host-local.
    sprites: Vec<SpriteDraw>,
    /// Windows whose fullscreen sprites were drawn on the current host.
    fullscreen_sprite_ids: Vec<isize>,
    cards: Vec<CardDraw>,
    /// Host-local rects of stationary live (non-proxy) tiles cleared over underneath sprites/cards/borders.
    live_occluders: Vec<Rect>,
    /// Live visual rects (desktop coords) of tiles on the current monitor, used to clip underneath sprites.
    tile_visual_rects: HashMap<isize, Rect>,
    /// Underneath sprites awaiting anchor clip resolution once all tiles on the monitor are laid out.
    pending_underneath_sprites: Vec<PendingSprite>,
    pending_underneath_cards: Vec<PendingCard>,
    keep: HashSet<isize>,
    /// Resizing tiles moved directly to `final_rect` behind their frozen overlay bitmap during `t < 1.`.
    async_pre_resize: HashSet<isize>,
    host_hits: Vec<(Rect, isize)>,
    cue: Option<CueDraw>,
    slot_bar: Option<SlotBarDraw>,
    shadows: Vec<ShadowDraw>,
    world_holes: Vec<Rect>,
    dragged_hole: Option<usize>,
    mine: Vec<Rect>,
    local_holes: Vec<Rect>,
    thumb_rects: Vec<Rect>,
    region_holes: Vec<Rect>,
    rgn_holes: Vec<Rect>,
    /// Thumbnails positioned hidden during motion that no picture replaced: shown after the region holes (#110).
    deferred_thumbs: Vec<isize>,
    /// Stand-ins drawn this frame (obs frame records): (hwnd, screen dst, source rect, kind 0 = DWM thumbnail, 1 = picture).
    proxies: Vec<(isize, Rect, Rect, u8)>,
    /// Borders drawn this frame (obs frame records): desktop rect, desktop clip, RGB color, solid stroke width, radius.
    obs_borders: Vec<ObsBorder>,
}

struct RenderState {
    hosts: BTreeMap<String, Host>,
    next_host_gen: u64,
    current: HashMap<isize, Rect>,
    origins: HashMap<isize, Rect>,
    live_ids: HashSet<isize>,
    /// Tiles drawn as live captured proxies in the previous live scroll frame; kept as stand-ins across the
    /// settle scene until their real windows are placed and composed (see post_live_scroll_stand_in).
    handoff_ids: HashSet<isize>,
    /// Minimized windows whose capture picture is kept for their unminimize slide (see `anim::KeptSnapshots`).
    kept_snaps: planor::anim::KeptSnapshots,
    last_live_present: Option<Instant>,
    open_landing: Option<OpenLanding>,
    open_landed: Option<u64>,
    open_timed_out: bool,
    anim_done: bool,
    cover_landed: HashMap<(isize, Instant), Instant>,
    cover_done: HashMap<isize, Instant>,
    cover_sent: HashSet<(u64, isize)>,
    async_park_sent: HashMap<(u64, isize), (Rect, Instant)>,
    last_dwm_frame: Option<(u64, u64)>,
    /// Hidden-behind-overlay staging state for newborn `Effect::Open` sprites in the current scene.
    open_stage: HashMap<isize, OpenStage>,
    /// Fullscreen sprites that did not acquire a 1:1 source snapshot before the bounded capture wait expired.
    fullscreen_snapshot_skipped: HashSet<isize>,
    /// Opening windows confirmed to have painted at full size on screen (never trust an off-screen park capture).
    open_painted: HashSet<isize>,
    cover_timed_out_ids: HashSet<isize>,
    live_refresh_us: f64,
    /// QPC µs when the current render frame started (obs frame records).
    obs_frame_start: i64,
    refresh_checked: Instant,
    last_thumb_refresh: Instant,
    device_health_checked: Instant,
    source_tx: crossbeam_channel::Sender<SourceJob>,
    source_done: crossbeam_channel::Receiver<SourceDone>,
    scene: Option<Scene>,
    last_settled_scene: Option<Scene>,
    begin: Instant,
    last: Instant,
    frame_of_scene: u32,
    /// Eased progress of the last frame drawn for `scene`, not elapsed time during a render stall.
    last_presented_t: f64,
    /// When the current scene started, and whether its parked windows have been confirmed off-screen (#123).
    scene_started: Instant,
    park_wait_started: Instant,
    park_clear: bool,
    settled: i64,
    gesture_recorded: bool,
    parked_checked_epoch: u64,
    scene_moved: (u64, bool),
    verify: Option<VerifyState>,
    placement_throttle: PlacementThrottle,
    qpc_hz: i64,
    tag: Vec<u16>,
    last_peeks: Option<Vec<(Rect, isize)>>,
    scratch: FrameScratch,
}

impl RenderState {
    fn new(
        source_tx: crossbeam_channel::Sender<SourceJob>,
        source_done: crossbeam_channel::Receiver<SourceDone>,
    ) -> Self {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn QueryPerformanceFrequency(value: *mut i64) -> i32;
        }
        let mut qpc_hz = 0i64;
        unsafe { QueryPerformanceFrequency(&mut qpc_hz) };
        let begin = Instant::now();
        Self {
            hosts: BTreeMap::new(),
            next_host_gen: 1,
            current: HashMap::new(),
            origins: HashMap::new(),
            live_ids: HashSet::new(),
            handoff_ids: HashSet::new(),
            kept_snaps: Default::default(),
            last_live_present: None,
            open_landing: None,
            open_landed: None,
            open_timed_out: false,
            anim_done: false,
            cover_landed: HashMap::new(),
            cover_done: HashMap::new(),
            cover_sent: HashSet::new(),
            async_park_sent: HashMap::new(),
            last_dwm_frame: None,
            open_stage: HashMap::new(),
            fullscreen_snapshot_skipped: HashSet::new(),
            open_painted: HashSet::new(),
            cover_timed_out_ids: HashSet::new(),
            live_refresh_us: planor::pacing::live_refresh_us(
                win32::dwm_refresh_period_us(),
                win32::max_monitor_refresh_hz(),
            ),
            obs_frame_start: 0,
            refresh_checked: begin,
            last_thumb_refresh: begin,
            device_health_checked: begin,
            source_tx,
            source_done,
            scene: None,
            last_settled_scene: None,
            begin,
            last: begin,
            frame_of_scene: 0,
            last_presented_t: 0.,
            scene_started: begin,
            park_wait_started: begin,
            park_clear: false,
            settled: 0,
            gesture_recorded: false,
            parked_checked_epoch: 0,
            scene_moved: (0, false),
            verify: None,
            placement_throttle: PlacementThrottle::default(),
            qpc_hz,
            tag: wide("Planor.Recovery.Identity"),
            last_peeks: None,
            scratch: FrameScratch::default(),
        }
    }

    fn timestamp(&self) -> i64 {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn QueryPerformanceCounter(value: *mut i64) -> i32;
        }
        let mut now = 0i64;
        unsafe { QueryPerformanceCounter(&mut now) };
        ((now as i128 * 10_000_000) / self.qpc_hz.max(1) as i128) as i64
    }

    fn has_active_sources(&self) -> bool {
        self.hosts.values().any(|h| {
            !h.pictures.is_empty() || !h.pending_sources.is_empty() || !h.thumbs.is_empty()
        })
    }
    fn fullscreen_snapshots_pending(&self, scene: &Scene) -> Vec<isize> {
        scene
            .sprites
            .iter()
            .filter_map(|sp| {
                if !matches!(
                    sp.effect,
                    planor::anim::Effect::FullscreenEnter | planor::anim::Effect::FullscreenExit
                ) {
                    return None;
                }
                let ready = scene
                    .tiles
                    .iter()
                    .find(|tile| tile.id == sp.id)
                    .and_then(|tile| {
                        self.hosts
                            .get(&tile.monitor)?
                            .pictures
                            .get(&(tile.id, tile.cookie))?
                            .bitmap
                            .as_ref()
                            .map(|bm| {
                                let px = unsafe { bm.GetPixelSize() };
                                (px.width as i32, px.height as i32)
                            })
                    })
                    .is_some_and(|size| fullscreen_snapshot_ready(sp, size));
                (!ready).then_some(sp.id)
            })
            .collect()
    }
    /// Copy the newest captured frame into the picture of every window drawn as a live stand-in
    /// (`live_ids`). True when at least one picture changed, so the overlay needs a redraw; windows
    /// that did not change deliver no frame and cost one `TryGetNextFrame` call.
    fn refresh_live_pictures(&mut self) -> bool {
        let mut changed = false;
        let mut dead = None;
        for host in self.hosts.values_mut() {
            let Some(surface) = &host.surface else {
                continue;
            };
            for (&(id, _), source) in &mut host.pictures {
                if !self.live_ids.contains(&id) {
                    continue;
                }
                match source.update_live(surface) {
                    Ok(c) => changed |= c,
                    Err(e) => {
                        if is_device_lost_hr(e.code().0)
                            || unsafe { surface.gpu.GetDeviceRemovedReason() }.is_err()
                        {
                            dead = Some((surface.device_gen, Some(e.code().0 as i64)));
                        }
                    }
                }
            }
        }
        if let Some((dg, code)) = dead {
            self.invalidate_device_generation(dg, code);
            return false;
        }
        changed
    }

    /// While the replacement is on, pull the first captured frame into every capture source that has none yet, so a
    /// snapshot is ready before an animation needs it. Scene draws alone are not enough: a window that does not
    /// change triggers no scene, and its source (created on a worker thread) would never get a frame, so a
    /// full-screen switch found nothing to animate. Within the snapshot memory budget; a window that is not
    /// repainting gets one nudge per call from `Source::update`.
    fn warm_snapshots(&mut self) {
        if !WARM_SNAPSHOTS.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        for host in self.hosts.values_mut() {
            let Some(surface) = host.surface.as_ref() else {
                continue;
            };
            let mut warm_bytes: u64 = host
                .pictures
                .values()
                .filter_map(|src| src.bitmap.as_ref())
                .map(|b| {
                    let p = unsafe { b.GetPixelSize() };
                    planor::anim::snapshot_bytes(p.width as i32, p.height as i32)
                })
                .sum();
            for source in host.pictures.values_mut() {
                if warm_bytes >= planor::anim::SNAPSHOT_CAP_BYTES {
                    break;
                }
                if source.bitmap.is_none()
                    && source.update(surface, 0).is_ok()
                    && let Some(b) = source.bitmap.as_ref()
                {
                    let p = unsafe { b.GetPixelSize() };
                    warm_bytes += planor::anim::snapshot_bytes(p.width as i32, p.height as i32);
                }
            }
        }
    }

    fn needs_surface_recovery(&self) -> bool {
        self.hosts.values().any(|h| h.surface.is_none())
    }

    fn invalidate_device_generation(&mut self, dead_gen: u64, error_code: Option<i64>) {
        let reset = reset_shared_devices_if_generation(dead_gen);
        diag::trace(format!(
            "DEVICE invalidate gen={dead_gen} shared_reset={reset} hosts={}",
            self.hosts.len()
        ));
        crate::db::record_error(
            "d3d_error",
            "render::device",
            error_code,
            None,
            None,
            format!(
                "overlay GPU device generation {dead_gen} lost; its overlay surfaces are dropped until recovery"
            ),
        );
        for host in self.hosts.values_mut() {
            if host
                .surface
                .as_ref()
                .is_some_and(|s| s.device_gen == dead_gen)
            {
                diag::trace(format!(
                    "DEVICE host {:?} surface dropped (gen {dead_gen}); overlay blank until recovery",
                    host.b
                ));
                host.invalidate_gpu(&mut self.next_host_gen);
            }
        }
    }

    /// Throttled idle poll for D3D11 device loss so TDR/driver resets are detected even when no
    /// new scene arrives or when `DrawSig` matches.
    unsafe fn check_device_health(&mut self) {
        if self.device_health_checked.elapsed() < Duration::from_millis(500) {
            return;
        }
        self.device_health_checked = Instant::now();
        let dead = self.hosts.values().find_map(|h| {
            let s = h.surface.as_ref()?;
            unsafe { s.gpu.GetDeviceRemovedReason() }
                .err()
                .map(|e| (s.device_gen, Some(e.code().0 as i64)))
        });
        if let Some((dead_gen, code)) = dead {
            diag::trace("overlay GPU device loss detected while idle; invalidating surfaces");
            self.invalidate_device_generation(dead_gen, code);
        }
    }

    /// Recreate any host surface that was dropped due to GPU device loss/suspension once its
    /// backoff expires, and redraw its last static frame only if the host still wants to be visible.
    unsafe fn try_recover_surfaces(&mut self) {
        let now = Instant::now();
        let mut dead_gen: Option<u64> = None;
        let mut dead_code: Option<i64> = None;
        let mut recovered = false;
        for host in self.hosts.values_mut() {
            if host.surface.is_some() || !host.recovery.can_try(now) {
                continue;
            }
            match Surface::new(host.h, host.b) {
                Ok(mut s) => {
                    host.last_draw_valid = false;
                    if should_draw_on_recovery(host.want_visible, &host.last_draw) {
                        let cards: Vec<CardDraw> = host
                            .last_draw
                            .cards
                            .iter()
                            .map(|&(rect, a, ang, clip, underneath)| CardDraw {
                                rect,
                                spinner_alpha: f32::from_bits(a),
                                spinner_angle_rad: f32::from_bits(ang),
                                clip,
                                underneath,
                            })
                            .collect();
                        let frame = DrawFrame {
                            backdrops: &[],
                            pictures: &[],
                            sprites: &[],
                            live_occluders: &[],
                            cue: None,
                            slot_bar: None,
                            shadows: &[],
                            cards: &cards,
                            lines: &host.last_draw.lines,
                            holes: &host.last_draw.holes,
                            world_holes: &[],
                            host_origin: (host.b.x, host.b.y),
                            dragged_hole: None,
                            width: f32::from_bits(host.last_draw.width_bits),
                            radius: f32::from_bits(host.last_draw.radius_bits),
                            dpi: f32::from_bits(host.last_draw.dpi_bits),
                            noise_ms: 0,
                            reduced_motion: false,
                        };
                        match s.draw(&frame) {
                            Ok(()) => {
                                let was_outage = host.recovery.logged;
                                host.recovery.reset();
                                // Draw/commit and restore desired region holes BEFORE showing so
                                // active thumbnails never paint over Task Manager after recovery.
                                let rgn = host.desired_rgn_holes.clone();
                                unsafe { host.apply_rgn_holes(&rgn) };
                                if !host.visible {
                                    unsafe { ShowWindow(host.h, SW_SHOWNOACTIVATE) };
                                    host.visible = true;
                                }
                                host.last_draw_valid = true;
                                host.surface = Some(s);
                                recovered = true;
                                if was_outage {
                                    diag::trace("overlay GPU surface recovered");
                                }
                            }
                            Err(e) => {
                                let removed = unsafe { s.gpu.GetDeviceRemovedReason() }.is_err();
                                if is_device_lost_error(e.as_ref()) || removed {
                                    dead_gen = Some(s.device_gen);
                                    dead_code = error_code(e.as_ref());
                                }
                                if host.recovery.record_failure(now) {
                                    diag::trace(format!(
                                        "overlay GPU surface recovery draw failed: {e}"
                                    ));
                                }
                            }
                        }
                    } else {
                        // Do not reset backoff until a full normal draw succeeds, and never show
                        // a hidden host (e.g. fullscreen or #48 unfocused) during idle recovery.
                        host.surface = Some(s);
                        recovered = true;
                    }
                }
                Err(e) => {
                    if host.recovery.record_failure(now) {
                        diag::trace(format!("overlay GPU surface recovery pending: {e}"));
                        crate::db::record_error(
                            "d3d_error",
                            "render::recover",
                            error_code(e.as_ref()),
                            None,
                            None,
                            format!("overlay GPU surface recovery failed: {e}"),
                        );
                    }
                }
            }
        }
        if needs_scene_rearm(
            recovered,
            dead_gen,
            self.scene.is_some(),
            self.last_settled_scene.is_some(),
        ) && let Some(settled) = self.last_settled_scene.take()
        {
            // #67: the static frame above is drawn with `pictures: &[]`, so a settled peek stays blank after a
            // device loss until some new scene arrives — an idle desktop may never send one. Re-arm the settled
            // scene so `build_all_hosts` re-requests the capture sources for its tiles.
            diag::trace("overlay recovery: re-arming settled scene to rebuild WGC pictures");
            self.scene = Some(idle_scene_from_settled(settled));
        }
        if let Some(dg) = dead_gen {
            self.invalidate_device_generation(dg, dead_code);
        }
    }

    fn clear_state(&mut self) {
        self.verify = None;
        self.scene_moved = (0, false);
        self.hosts.clear();
        self.scene = None;
        self.last_settled_scene = None;
        self.current.clear();
        self.handoff_ids.clear();
        self.open_landing = None;
        self.open_landed = None;
        self.open_timed_out = false;
        self.placement_throttle.clear();
        self.anim_done = false;
        self.cover_landed.clear();
        self.cover_done.clear();
        self.cover_sent.clear();
        self.async_park_sent.clear();
        self.cover_timed_out_ids.clear();
        win32::set_peeks(Vec::new());
        self.last_peeks = None;
    }

    unsafe fn poll_background_work(&mut self) {
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if let Some(mut v) = self.verify.take() {
                let current_epoch = EPOCH.load(std::sync::atomic::Ordering::Acquire);
                if v.epoch != current_epoch {
                    // Scene was superseded: drop stale verify state without placing or rejecting.
                } else if Instant::now() < v.at {
                    self.verify = Some(v);
                } else {
                    let _vspan = crate::perf::SpanGuard::new(crate::perf::SpanKind::RenderVerify);
                    // The first two polls may re-place a window that has not arrived yet; the later polls only
                    // observe (re-placing would restart a delayed snap-back such as the emulator's).
                    let early = v.poll <= 1;
                    let mut constrained = Vec::new();
                    let mut drifted = false;
                    let mut redo: Vec<Placement> = Vec::with_capacity(v.items.len());
                    for &(id, want) in &v.items {
                        let got = win32::frame(id);
                        let want = match got {
                            Some(g) => verify_want(want, v.fullscreen.get(&id).copied(), g),
                            None => want,
                        };
                        match got {
                            Some(got) if got != want => {
                                drifted = true;
                                // A frame that matches on one axis and is smaller on the other is the
                                // aspect-lock / max-size shape: re-placing it would only restart the
                                // app's snap-back (the emulator accepts the full width for ~300 ms
                                // and then returns to its real width). Observe it instead.
                                let shrink_shape = should_verify_shrink(want, got);
                                if !shrink_shape {
                                    redo.push((id, want));
                                }
                                let prev = v.prev_frames.insert(id, got);
                                let stable = prev.is_some_and(|p| {
                                    (p.w - got.w).abs() <= 1 && (p.h - got.h).abs() <= 1
                                });
                                if v.poll >= 1 && stable && !win32::is_hung(id) {
                                    let grew = got.w > want.w + 1 || got.h > want.h + 1;
                                    if grew {
                                        let min_track =
                                            (win32::minimum(id, true), win32::minimum(id, false));
                                        if should_verify_reject(
                                            v.epoch,
                                            current_epoch,
                                            want,
                                            prev,
                                            got,
                                            false,
                                            min_track,
                                        ) {
                                            constrained.push((id, got));
                                        }
                                    } else if shrink_shape {
                                        // The app stably accepts only a smaller frame (aspect lock or a
                                        // maximum size): report it so the column adopts the real width
                                        // instead of leaving an empty tile.
                                        constrained.push((id, got));
                                    }
                                }
                            }
                            Some(_) => {
                                // The frame matches again: a later drift is not stable by itself.
                                v.prev_frames.remove(&id);
                            }
                            None => {}
                        }
                    }
                    if early && drifted && !redo.is_empty() {
                        place_async_for_epoch(v.epoch, &redo);
                    }
                    if !constrained.is_empty() {
                        // Only report a real, responsive, stable constraint tagged with the verified
                        // scene's own epoch.
                        win32::emit(win32::Event::Rejected(v.epoch, constrained));
                    }
                    if v.poll + 1 < VERIFY_POLL_MS.len() {
                        v.poll += 1;
                        v.at = v.started + Duration::from_millis(VERIFY_POLL_MS[v.poll]);
                        self.verify = Some(v);
                    }
                }
            }
            let async_landed = self.open_landing.as_mut().and_then(|ol| {
                let current = ol.epoch == EPOCH.load(std::sync::atomic::Ordering::Acquire);
                // Position + target size (or stable positioned size that changed from origin) is
                // the handoff signal so size-limited apps do not hit the 350 ms timeout while
                // in-place grows never drop early at their unchanged old size.
                let arrived = ol.items.iter().all(|&(id, origin, want)| {
                    win32::frame(id).is_none_or(|got| {
                        let mut entry = ol.stable.get(&id).copied();
                        let ok = open_landing_item_arrived(origin, want, got, &mut entry);
                        match entry {
                            Some(v) => {
                                ol.stable.insert(id, v);
                            }
                            None => {
                                ol.stable.remove(&id);
                            }
                        }
                        ok
                    })
                });
                let timed_out = ol.started.elapsed() >= Duration::from_millis(350)
                    && rescue_retry_due(ol.last_rescue, Instant::now());
                let composed = arrived && {
                    let now = win32::dwm_frame_counters().map(|c| c.0);
                    let first = *ol.arrived_frame.get_or_insert(now.unwrap_or(0));
                    now.is_none_or(|n| n >= first + LANDING_COMPOSITIONS)
                };
                (current && (composed || timed_out)).then_some((ol.epoch, !arrived))
            });
            if let Some((epoch, timed_out)) = async_landed {
                if timed_out && let Some(ol) = self.open_landing.as_ref() {
                    let mut stuck: Vec<Placement> = Vec::new();
                    for &(id, _, want) in &ol.items {
                        let got = win32::frame(id);
                        let is_iconic = IsIconic(id as _) != 0;
                        let is_visible =
                            windows_sys::Win32::UI::WindowsAndMessaging::IsWindowVisible(id as _)
                                != 0;
                        if open_landing_needs_rescue(got, want, is_iconic, is_visible) {
                            stuck.push((id, want));
                            let edge_stuck = got.is_some_and(|g| {
                                self.hosts
                                    .values()
                                    .any(|h| crate::flagger::is_edge_parked_on_monitor(g, h.b))
                            });
                            crate::flagger::emit_runtime_flag(
                                if edge_stuck {
                                    "edge_park_stuck_on_settle"
                                } else {
                                    "async_place_storm"
                                },
                                "error",
                                "animation",
                                epoch as i64,
                                Some(id),
                                Some(want),
                                got,
                                format!(
                                    "OpenLanding timed out after 350ms for hwnd {id}: actual={got:?} expected={want:?} (rescuing synchronously)"
                                ),
                            );
                        }
                    }
                    let rescue_failed = if stuck.is_empty() {
                        false
                    } else {
                        if let Some(ol) = self.open_landing.as_mut() {
                            ol.last_rescue = Some(Instant::now());
                        }
                        match win32::place(&stuck) {
                            Ok(()) => false,
                            Err(e) => {
                                win32::record_place_error(
                                    stuck.first().map(|p| p.0),
                                    e.as_ref(),
                                    "OpenLanding timeout rescue placement failed",
                                );
                                true
                            }
                        }
                    };
                    if rescue_failed {
                        // Keep the opaque stand-in in place. A failed synchronous rescue must not expose
                        // the still-parked real window; retry after a short backoff.
                    } else {
                        self.open_landed = Some(epoch);
                        self.open_timed_out = timed_out;
                        self.open_landing = None;
                    }
                } else {
                    self.open_landed = Some(epoch);
                    self.open_timed_out = timed_out;
                    self.open_landing = None;
                }
            }
            while let Ok(mut delivery) = self.source_done.try_recv() {
                let delivered = self
                    .hosts
                    .get_mut(&delivery.mon)
                    .filter(|h| accept_source_delivery(h.generation, delivery.generation));
                let Some(host) = delivered else {
                    // Host gone (monitor removed or resized): do not claim the core. Dropping the
                    // unclaimed delivery hands it to CAPTURE_REAPER via ReapOnDrop; it must never
                    // be closed on the render thread.
                    continue;
                };
                host.pending_sources.remove(&delivery.key);
                if delivery.ms >= 100 {
                    diag::trace(format!(
                        "capture source for {} took {} ms (worker thread, render not blocked)",
                        delivery.key.0, delivery.ms
                    ));
                }
                match delivery.take_result() {
                    Ok(core) => {
                        host.failed_sources.remove(&delivery.key);
                        host.pictures.insert(delivery.key, Source::from_core(core));
                    }
                    Err(e) => {
                        if host
                            .failed_sources
                            .insert(delivery.key, Instant::now())
                            .is_none()
                        {
                            diag::trace(format!(
                                "WGC source creation failed for {}: {e}",
                                delivery.key.0
                            ));
                        }
                    }
                }
            }
            self.warm_snapshots();
        }
    }

    fn prepare_scene(&mut self, mut s: Scene) {
        let _scene_span =
            crate::perf::SpanGuard::with_arg(crate::perf::SpanKind::RenderScene, s.epoch);
        self.gesture_recorded = false;
        crate::perf::record_instant(
            "SCENE",
            "render",
            format!("seq={} tiles={}", s.epoch, s.tiles.len()),
        );
        let handle_start = Instant::now();
        self.verify = None;
        // Carry still-in-flight close/minimize sprites across back-to-back scenes so a rapid second move
        // does not pop a closing/minimizing window out of existence mid-slide.
        if s.duration > 0
            && !s.live
            && let Some(prev) = self.scene.as_ref()
            && prev.duration > 0
        {
            let next_tile_ids = s.tiles.iter().map(|tile| tile.id).collect();
            carry_vanishing_sprites(
                &prev.sprites,
                &mut s.sprites,
                &next_tile_ids,
                self.last_presented_t,
            );
        }
        self.origins.clear();
        for (&k, &v) in &self.current {
            self.origins.insert(k, v);
        }
        let sprite_ids: std::collections::HashSet<isize> =
            s.sprites.iter().map(|sp| sp.id).collect();
        for t in &s.tiles {
            let o = *self
                .origins
                .entry(t.id)
                .or_insert_with(|| win32::frame(t.id).unwrap_or(t.rect));
            // A window already within 2px of its target is settled; animating
            // (and parking) it for a rounding discrepancy is pure noise.
            if (o.x - t.rect.x).abs() <= 2
                && (o.y - t.rect.y).abs() <= 2
                && (o.w - t.rect.w).abs() <= 2
                && (o.h - t.rect.h).abs() <= 2
            {
                self.origins.insert(t.id, t.rect);
            } else if snap_growing_tile_for_handoff(
                s.action,
                sprite_ids.contains(&t.id),
                o,
                t.rect,
                t.bound,
            ) {
                self.origins.insert(t.id, t.rect);
            }
        }
        // For appearing sprites (open / restore), seed the origin with `sp.from` (full target size at the
        // off-screen entry edge) rather than the newborn/minimized OS frame: at `t >= 1.` the async
        // `open_handoff` stand-in then keeps the full slot size instead of shrinking back to the initial size.
        for sp in &s.sprites {
            if sp.effect.appears() {
                self.origins.insert(sp.id, sp.from);
            }
        }
        {
            let _hspan = crate::perf::SpanGuard::new(crate::perf::SpanKind::RenderHosts);
            // Capture sources belong to the host/D3D device for a given monitor geometry; dropping a
            // removed/resized Host automatically releases its frame pools, textures, and cooldowns.
            self.hosts
                .retain(|k, h| s.monitors.iter().any(|(n, _, b)| n == k && b == &h.b));
            let tile_ids: Vec<isize> = s.tiles.iter().map(|t| t.id).collect();
            self.kept_snaps.observe(&s.sprites, &tile_ids);
            let kept = &self.kept_snaps;
            for (name, host) in &mut self.hosts {
                let shadow_here = |id: isize, c: usize| {
                    s.shadow_preview.iter().any(|sh| {
                        sh.id == id
                            && sh.cookie == c
                            && s.monitors.iter().any(|(n, _, b)| {
                                n == name
                                    && sh.rect.x + sh.rect.w / 2 >= b.x
                                    && sh.rect.x + sh.rect.w / 2 < b.x + b.w
                                    && sh.rect.y + sh.rect.h / 2 >= b.y
                                    && sh.rect.y + sh.rect.h / 2 < b.y + b.h
                            })
                    })
                };
                host.pictures.retain(|&(id, c), _| {
                    s.sprites.iter().any(|sp| sp.id == id)
                        || kept.contains(id)
                        || shadow_here(id, c)
                        || s.tiles
                            .iter()
                            .any(|t| t.id == id && t.cookie == c && &t.monitor == name)
                });
                host.failed_sources.retain(|&(id, c), _| {
                    shadow_here(id, c)
                        || s.tiles
                            .iter()
                            .any(|t| t.id == id && t.cookie == c && &t.monitor == name)
                });
            }
            for (n, _, b) in s.monitors.iter() {
                if !self.hosts.contains_key(n) {
                    let generation = self.next_host_gen;
                    self.next_host_gen += 1;
                    if let Ok(h) = Host::new(generation, *b) {
                        self.hosts.insert(n.clone(), h);
                    }
                }
            }
        }
        let hosts_ms = handle_start.elapsed().as_millis();
        {
            let _sspan = crate::perf::SpanGuard::new(crate::perf::SpanKind::RenderSources);
            const WGC_RETRY_COOLDOWN: Duration = Duration::from_secs(5);
            for tile in &s.tiles {
                if tile.pinned {
                    continue;
                }
                let Some(host) = self.hosts.get_mut(&tile.monitor) else {
                    continue;
                };
                let key = (tile.id, tile.cookie);
                if host.pictures.contains_key(&key)
                    || host
                        .failed_sources
                        .get(&key)
                        .is_some_and(|at| at.elapsed() < WGC_RETRY_COOLDOWN)
                {
                    continue;
                }
                // Capture sources take 100-150 ms to create (6 render freezes in the first feel
                // run): a worker makes them; until one is ready the DWM thumbnail stands in.
                if !host.pending_sources.contains(&key)
                    && let Some(surface) = host.surface.as_ref()
                {
                    host.pending_sources.insert(key);
                    let _ = self.source_tx.send((
                        tile.monitor.clone(),
                        host.generation,
                        key,
                        SendDevice(surface.gpu.clone()),
                    ));
                }
            }
            // #206: the hold preview also needs capture sources for the dragged window (it has no
            // tile during the drag) so its shadow copy is live instead of a fallback panel.
            for sh in &s.shadow_preview {
                let (cx, cy) = (sh.rect.x + sh.rect.w / 2, sh.rect.y + sh.rect.h / 2);
                let Some(mon) = s
                    .monitors
                    .iter()
                    .find(|(_, _, b)| cx >= b.x && cx < b.x + b.w && cy >= b.y && cy < b.y + b.h)
                    .map(|(n, _, _)| n.clone())
                else {
                    continue;
                };
                let Some(host) = self.hosts.get_mut(&mon) else {
                    continue;
                };
                let key = (sh.id, sh.cookie);
                if host.pictures.contains_key(&key)
                    || host
                        .failed_sources
                        .get(&key)
                        .is_some_and(|at| at.elapsed() < WGC_RETRY_COOLDOWN)
                {
                    continue;
                }
                if !host.pending_sources.contains(&key)
                    && let Some(surface) = host.surface.as_ref()
                {
                    host.pending_sources.insert(key);
                    let _ = self.source_tx.send((
                        mon,
                        host.generation,
                        key,
                        SendDevice(surface.gpu.clone()),
                    ));
                }
            }
        }
        let sources_ms = handle_start.elapsed().as_millis();
        {
            let _fspan = crate::perf::SpanGuard::new(crate::perf::SpanKind::RenderFrames);
            let mut dead: Option<(u64, Option<i64>)> = None;
            for host in self.hosts.values_mut() {
                let Some(surface) = &host.surface else {
                    continue;
                };
                for (&(id, _), source) in &mut host.pictures {
                    if source.bitmap.is_none()
                        && win32::frame(id)
                            .and_then(|r| intersect(r, host.b))
                            .is_some()
                    {
                        // One attempt, no waiting (it used to sleep up to 70 ms per source for a
                        // first frame); without a bitmap the DWM thumbnail stands in.
                        if let Err(e) = source.update(surface, 0)
                            && (is_device_lost_hr(e.code().0)
                                || unsafe { surface.gpu.GetDeviceRemovedReason() }.is_err())
                        {
                            dead = Some((surface.device_gen, Some(e.code().0 as i64)));
                            break;
                        }
                    }
                }
            }
            if let Some((dg, code)) = dead {
                self.invalidate_device_generation(dg, code);
            }
        }
        if handle_start.elapsed().as_millis() >= 30 {
            diag::trace(format!(
                "SLOW render scene handling: hosts {hosts_ms} ms, sources {} ms, frames {} ms",
                sources_ms - hosts_ms,
                handle_start.elapsed().as_millis() - sources_ms
            ))
        }
        if s.live {
            self.handoff_ids.clear();
        } else if !self.live_ids.is_empty() {
            // The next non-live scene after live touchpad scrolling owns a handoff for every tile that was drawn
            // as a live captured proxy: keep its stand-in until the real window arrives and DWM composes it.
            let mut ids = std::mem::take(&mut self.live_ids);
            ids.retain(|id| s.tiles.iter().any(|t| t.id == *id));
            self.handoff_ids = ids;
        } else {
            self.handoff_ids.clear();
        }
        if !s.live {
            self.live_ids.clear();
            self.last_live_present = None;
        }
        self.open_landing = None;
        self.open_landed = None;
        self.open_timed_out = false;
        self.anim_done = false;
        self.cover_sent.clear();
        self.open_stage.clear();
        self.fullscreen_snapshot_skipped.clear();
        self.open_painted
            .retain(|id| s.tiles.iter().any(|t| t.id == *id));
        self.cover_timed_out_ids.clear();
        self.cover_landed
            .retain(|(id, _), _| s.tiles.iter().any(|t| t.id == *id));
        self.cover_done
            .retain(|id, _| s.tiles.iter().any(|t| t.id == *id));
        self.live_refresh_us = planor::pacing::live_refresh_us(
            win32::dwm_refresh_period_us(),
            win32::max_monitor_refresh_hz(),
        );
        self.refresh_checked = Instant::now();
        self.begin = Instant::now();
        self.last = self.begin;
        self.frame_of_scene = 0;
        self.last_presented_t = 0.;
        self.scene_started = self.begin;
        self.park_wait_started = self.begin;
        self.park_clear = false;
        self.scene = Some(s);
    }

    fn update_idle_sources(&mut self) {
        let refresh_thumbs = self.last_thumb_refresh.elapsed() >= Duration::from_millis(100);
        if refresh_thumbs {
            self.last_thumb_refresh = Instant::now();
        }
        let mut dead: Option<(u64, Option<i64>)> = None;
        for host in self.hosts.values_mut() {
            if refresh_thumbs {
                host.refresh_resized_thumbnails();
            }
            let Some(surface) = &host.surface else {
                continue;
            };
            for (&(id, _), source) in &mut host.pictures {
                // Minimized windows keep their pre-minimize snapshot in `kept_snaps` for the unminimize slide:
                // their iconic OS frame (-32000, 160x28) would look stale and wipe the kept picture.
                if self.kept_snaps.contains(id) || unsafe { IsIconic(id as _) != 0 } {
                    continue;
                }
                if let Some(r) = win32::frame(id) {
                    let stale = source.bitmap.as_ref().is_some_and(|bm| {
                        let px = unsafe { bm.GetPixelSize() };
                        is_capture_stale(
                            (px.width as i32, px.height as i32),
                            (r.w, r.h),
                            Some(r),
                            false,
                        )
                    });
                    if stale {
                        source.bitmap = None;
                    }
                    // A source with no picture yet also takes its first frame while the window is parked off
                    // screen (a drag hover parks the target before a static window ever delivered one).
                    let no_bitmap = source.bitmap.is_none();
                    if (intersect(r, host.b) == Some(r) || no_bitmap)
                        && let Err(e) = source.update(
                            surface,
                            // No picture yet: take any frame. A static window delivers no newer one, so a first frame
                            // older than `settled` must not be thrown away (the stand-in would stay empty).
                            if stale || no_bitmap { 0 } else { self.settled },
                        )
                        && (is_device_lost_hr(e.code().0)
                            || unsafe { surface.gpu.GetDeviceRemovedReason() }.is_err())
                    {
                        dead = Some((surface.device_gen, Some(e.code().0 as i64)));
                        break;
                    }
                }
            }
        }
        if let Some((dg, code)) = dead {
            self.invalidate_device_generation(dg, code);
        }
    }

    /// One sprite frame: the pure model (`anim::sample`) gives the rectangle and opacity at eased progress `t`; the
    /// picture is the window's capture texture, refreshed in place while the window lives (one GPU copy). `None`
    /// until a capture exists. `visible` is where the window is (or was) at full size, to find the picture's insets.
    unsafe fn sprite_draw(
        host: &mut Host,
        sp: &planor::anim::Sprite,
        key: (isize, usize),
        visible: Rect,
        t: f64,
        moving_opacity: f32,
        confirm_painted: bool,
        painted_now: &mut bool,
    ) -> Option<SpriteDraw> {
        unsafe {
            let origin = (host.b.x, host.b.y);
            let surface = host.surface.as_ref()?;
            let source = host.pictures.get_mut(&key)?;
            let fullscreen = matches!(
                sp.effect,
                planor::anim::Effect::FullscreenEnter | planor::anim::Effect::FullscreenExit
            );
            // A window that appears keeps feeding its picture while it waits parked (its content arrives then). A
            // full-screen switch freezes the picture taken before the switch: the window resizes itself at that
            // moment, and the frames captured mid-resize are blank (the sprite flashed empty on about a third of
            // live runs).
            if fullscreen
                && source.bitmap.as_ref().is_some_and(|bm| {
                    let px = bm.GetPixelSize();
                    !fullscreen_snapshot_ready(sp, (px.width as i32, px.height as i32))
                })
            {
                // A native-size or otherwise undersized frame cannot represent the source-size snapshot. Drop it
                // and capture again while the live window remains at `sp.from`.
                source.bitmap = None;
            }
            if fullscreen && source.bitmap.is_none() {
                let _ = source.update(surface, 0);
            }
            let mut blank_capture = false;
            if matches!(sp.effect, planor::anim::Effect::Open) {
                // Drop a pre-resize newborn capture (e.g. 340x200) before updating so `update` allocates
                // the full-size texture rather than `update_live` freezing on the small frame and stretching
                // the title bar across the whole slot.
                let stale = source.bitmap.as_ref().is_some_and(|bm| {
                    let px = bm.GetPixelSize();
                    is_capture_stale(
                        (px.width as i32, px.height as i32),
                        (visible.w, visible.h),
                        None,
                        true,
                    )
                });
                if stale {
                    source.bitmap = None;
                }
                let live = if source.bitmap.is_some() {
                    source.update_live(surface).map(|_| ())
                } else {
                    source.update(surface, 0)
                };
                if let Err(e) = live {
                    eprintln!("sprite frame: {e}");
                }
                if confirm_painted && source.bitmap.is_some() {
                    // A newborn window that was never confirmed painted on screen (no covering
                    // stand-in to stage it behind, e.g. the first window on an empty monitor)
                    // can get a pure-black uninitialized surface from WGC while it waits parked
                    // (N-082, incident 366). Never draw that picture: drop it and ask the window
                    // for a paint, so a later painted frame is shown (or the window simply lands
                    // at its slot when the animation ends).
                    blank_capture = source
                        .copy
                        .as_ref()
                        .is_none_or(|copy| Source::picture_is_blank_black(&surface.gpu, copy));
                }
            } else if matches!(sp.effect, planor::anim::Effect::Restore) {
                // Keep a crisp pre-minimize snapshot intact for the restore slide; only capture if missing/stale.
                let need = source.bitmap.as_ref().is_none_or(|bm| {
                    let px = bm.GetPixelSize();
                    is_capture_stale(
                        (px.width as i32, px.height as i32),
                        (visible.w, visible.h),
                        None,
                        true,
                    )
                });
                if need {
                    source.bitmap = None;
                    if let Err(e) = source.update(surface, 0) {
                        eprintln!("sprite frame: {e}");
                    }
                }
            }
            let bitmap = source.bitmap.clone()?;
            let px = bitmap.GetPixelSize();
            let size = (px.width as i32, px.height as i32);
            let wrong_size = !fullscreen
                && sp.effect.appears()
                && is_capture_stale(size, (visible.w, visible.h), None, true);
            match validate_appearing_frame(confirm_painted, blank_capture, wrong_size) {
                AppearingFrame::Blank => {
                    source.bitmap = None;
                    source.copy = None;
                    windows_sys::Win32::Graphics::Gdi::RedrawWindow(
                        sp.id as _,
                        std::ptr::null(),
                        std::ptr::null_mut(),
                        windows_sys::Win32::Graphics::Gdi::RDW_INVALIDATE
                            | windows_sys::Win32::Graphics::Gdi::RDW_ALLCHILDREN,
                    );
                    return None;
                }
                // Never stretch a wrong-size (pre-resize or iconic) capture onto a full-size slide.
                AppearingFrame::WrongSize => return None,
                AppearingFrame::Draw { confirm_paint } => {
                    if confirm_paint {
                        *painted_now = true;
                    }
                }
            }
            let mut wr = RECT::default();
            let window_rect = (GetWindowRect(sp.id as _, &mut wr) != 0).then(|| win32::rect(wr));
            let capture_ref = if fullscreen { sp.from } else { visible };
            let insets = wgc_capture_insets(
                size,
                capture_ref,
                window_rect,
                win32::insets(sp.id).unwrap_or((0, 0)),
            );
            let frame =
                planor::anim::sample_with_opacity(sp.effect, sp.from, sp.to, t, moving_opacity);
            // Whole pixels only: a fractional offset made Direct2D resample the picture and smear the title bar.
            let frame = planor::anim::Frame {
                rect: planor::anim::snap(sp.from, sp.to, frame.rect),
                ..frame
            };
            let src_full = capture_visible_src_rect(size, (capture_ref.w, capture_ref.h), insets);
            let frame_r = Rect {
                x: frame.rect.x as i32,
                y: frame.rect.y as i32,
                w: frame.rect.w as i32,
                h: frame.rect.h as i32,
            };
            let (src, d_rect, needs_bg) = fullscreen_sprite_blit(frame_r, src_full, origin)?;
            let backdrop = needs_bg.then(|| {
                let matte = if crate::theme::system_is_dark() {
                    0x191919
                } else {
                    0xF3F3F3
                };
                (
                    Rect {
                        x: frame_r.x - origin.0,
                        y: frame_r.y - origin.1,
                        w: frame_r.w,
                        h: frame_r.h,
                    },
                    matte,
                )
            });
            let dst = planor::anim::RectF {
                x: d_rect.x as f32,
                y: d_rect.y as f32,
                w: d_rect.w as f32,
                h: d_rect.h as f32,
            };
            Some(SpriteDraw {
                dst,
                src,
                opacity: frame.opacity,
                bitmap,
                clip: None,
                underneath: sp.underneath.is_some(),
                backdrop,
            })
        }
    }
    unsafe fn build_all_hosts(&mut self, s: &Scene, t: f64, park: i32, open_handoff: bool) -> bool {
        unsafe {
            let scratch = &mut self.scratch;
            scratch.placements.clear();
            scratch.cover_placements.clear();
            scratch.proxies.clear();
            scratch.obs_borders.clear();
            scratch.settled_tiles.clear();
            scratch.hits.clear();
            scratch.next.clear();
            scratch.async_pre_resize.clear();
            let mut any_cover_active = false;
            let mut invalidated_device_gen: Option<u64> = None;
            let all_monitors: Vec<Rect> = self.hosts.values().map(|h| h.b).collect();
            for (name, host) in &mut self.hosts {
                if let Some(dead_gen) = invalidated_device_gen
                    && host
                        .surface
                        .as_ref()
                        .is_some_and(|s| s.device_gen == dead_gen)
                {
                    host.invalidate_gpu(&mut self.next_host_gen);
                }
                scratch.lines.clear();
                scratch.slot_bar = None;
                scratch.shadows.clear();
                scratch.world_holes.clear();
                scratch.dragged_hole = None;
                scratch.backdrops.clear();
                scratch.backing.clear();
                scratch.sprites.clear();
                scratch.fullscreen_sprite_ids.clear();
                scratch.cards.clear();
                scratch.live_occluders.clear();
                scratch.tile_visual_rects.clear();
                scratch.pending_underneath_sprites.clear();
                scratch.pending_underneath_cards.clear();
                scratch.keep.clear();
                scratch.host_hits.clear();
                scratch.thumb_rects.clear();
                scratch.deferred_thumbs.clear();
                // The frame's holes are known before any tile so a thumbnail that is visible while it is positioned
                // can have the holes it overlaps cut first (#110 review R1/R2).
                scratch.mine.clear();
                scratch.local_holes.clear();
                for h in s.holes.iter() {
                    if let Some(r) = intersect(*h, host.b) {
                        scratch.mine.push(r);
                        scratch.local_holes.push(Rect {
                            x: r.x - host.b.x,
                            y: r.y - host.b.y,
                            ..r
                        });
                    }
                }
                // The zone is drawn over the dragged window, so that window's own hole must not cut the overlay's
                // window region (a region cut removes the overlay there and hides the zone). Unmanaged windows and
                // PiP keep theirs: the cue block re-punches them above the zone.
                let dragged_rect = s
                    .cue
                    .as_ref()
                    .filter(|c| &c.monitor == name)
                    .map(|c| c.held_rect)
                    .or_else(|| s.drag_border.map(|(r, _)| r));
                let skip = dragged_rect.and_then(|h| dragged_hole_index(h, &scratch.mine));
                scratch.region_holes.clear();
                for (i, h) in scratch.mine.iter().enumerate() {
                    if Some(i) != skip {
                        scratch.region_holes.push(*h);
                    }
                }
                let mut full = false;
                let mut source_device_lost: Option<u64> = None;
                let cue_on_monitor = s.cue.as_ref().is_some_and(|c| &c.monitor == name);
                let monitor_has_underneath = s.sprites.iter().any(|sp| {
                    sp.underneath.is_some()
                        && (s
                            .tiles
                            .iter()
                            .any(|tile| tile.id == sp.id && &tile.monitor == name)
                            || {
                                let (cx, cy) =
                                    (sp.from.x + sp.from.w / 2, sp.from.y + sp.from.h / 2);
                                cx >= host.b.x
                                    && cx < host.b.x + host.b.w
                                    && cy >= host.b.y
                                    && cy < host.b.y + host.b.h
                            })
                });
                // Paint outgoing/off-screen tiles FIRST (layer 0), ordinary on-screen tiles MIDDLE (1),
                // and the focused/dropped tile LAST (layer 2) so an outgoing neighbour can never punch
                // through the focused tile during an animated drag drop (#73).
                let mut mon_tiles: Vec<&Tile> = s
                    .tiles
                    .iter()
                    .filter(|tile| &tile.monitor == name)
                    .collect();
                mon_tiles.sort_by_key(|tile| {
                    let b = intersect(tile.bound, host.b).unwrap_or(host.b);
                    tile_paint_priority(tile.rect, b, tile.color.is_some())
                });
                for tile in mon_tiles {
                    if GetPropW(tile.id as _, self.tag.as_ptr()) as usize != tile.cookie
                        || IsIconic(tile.id as _) != 0
                    {
                        continue;
                    }
                    let bound = intersect(tile.bound, host.b).unwrap_or(host.b);
                    let has_active_sprite =
                        t < 1. && !tile.pinned && s.sprites.iter().any(|sp| sp.id == tile.id);
                    let can_cover = !tile.pinned
                        && !tile.hidden
                        && !tile.preview
                        && !tile.fullscreen
                        && !s.live
                        && !has_active_sprite
                        && intersect(tile.rect, bound) == Some(tile.rect);
                    let mut covered_visual = false;
                    let mut skip_cover_motion = false;
                    if can_cover && let Some(started) = tile.cover {
                        if self.cover_done.get(&tile.id) == Some(&started) {
                            skip_cover_motion = true;
                        } else {
                            let frame_ready = win32::frame(tile.id).is_some_and(|got| {
                                (got.x - tile.rect.x).abs() <= 2
                                    && (got.y - tile.rect.y).abs() <= 2
                                    && got.w >= tile.rect.w - 2
                                    && got.h >= tile.rect.h - 2
                            });
                            let landed_for_ms = if frame_ready {
                                let at = *self
                                    .cover_landed
                                    .entry((tile.id, started))
                                    .or_insert_with(Instant::now);
                                Some(at.elapsed().as_millis() as u64)
                            } else {
                                None
                            };
                            let source_size_matches = host
                                .pictures
                                .get(&(tile.id, tile.cookie))
                                .is_some_and(|src| {
                                    src.bitmap.is_some()
                                        && (src.size.Width - tile.rect.w).abs() <= 24
                                        && (src.size.Height - tile.rect.h).abs() <= 24
                                });
                            let vis = planor::cover::eval_cover(
                                planor::cover::CoverConfig::for_refresh_us(self.live_refresh_us),
                                started.elapsed().as_millis() as u64,
                                landed_for_ms,
                                source_size_matches,
                            );
                            if vis.active {
                                covered_visual = true;
                                any_cover_active = true;
                                scratch.next.insert(tile.id, tile.rect);
                                // While the window's own slide plays, the card slides with it (and so does its border): at the
                                // final slot it hid the neighbour that was still moving out from under it (the flash seen right
                                // after an open starts) and drew the focus border ahead of the window.
                                let cover_sp = s
                                    .sprites
                                    .iter()
                                    .find(|sp| sp.id == tile.id)
                                    .filter(|_| t < 1.);
                                let shown = cover_sp
                                    .map(|sp| {
                                        let f = planor::anim::snap(
                                            sp.from,
                                            sp.to,
                                            planor::anim::sample(sp.effect, sp.from, sp.to, t).rect,
                                        );
                                        Rect {
                                            x: f.x as i32,
                                            y: f.y as i32,
                                            w: f.w as i32,
                                            h: f.h as i32,
                                        }
                                    })
                                    .unwrap_or(tile.rect);
                                let card = CardDraw {
                                    rect: Rect {
                                        x: shown.x - host.b.x,
                                        y: shown.y - host.b.y,
                                        ..shown
                                    },
                                    spinner_alpha: vis.spinner_alpha,
                                    spinner_angle_rad: vis.spinner_angle_rad,
                                    clip: None,
                                    underneath: false,
                                };
                                if let Some(u) = cover_sp.and_then(|sp| sp.underneath) {
                                    scratch.pending_underneath_cards.push((
                                        card,
                                        u,
                                        bound,
                                        tile.color.map(|color| (shown, color)),
                                    ));
                                } else {
                                    scratch.cards.push(card);
                                    if let Some(color) = tile.color {
                                        scratch
                                            .lines
                                            .push(border_line_above(shown, color, bound, host.b));
                                    }
                                }
                                scratch.cover_placements.push((tile.id, tile.rect));
                                if t >= 1. && !s.live {
                                    scratch.settled_tiles.push(planor::SettledTile {
                                        id: tile.id,
                                        rect: tile.rect,
                                        bound,
                                        expect_on_screen: false,
                                        focused: false,
                                    });
                                }
                            } else {
                                if s.diagnostics {
                                    // How long the card really showed, and why it went: the numbers to tune its waits by.
                                    diag::trace(format!(
                                        "COVER_END {} elapsed_ms={} landed_ms={} size_match={} timed_out={} refresh_us={:.0}",
                                        tile.id,
                                        started.elapsed().as_millis(),
                                        landed_for_ms.map_or("none".into(), |l| l.to_string()),
                                        source_size_matches,
                                        vis.timed_out,
                                        self.live_refresh_us,
                                    ));
                                }
                                self.cover_done.insert(tile.id, started);
                                self.cover_landed.remove(&(tile.id, started));
                                skip_cover_motion = true;
                                if vis.timed_out {
                                    self.cover_timed_out_ids.insert(tile.id);
                                }
                            }
                        }
                    }
                    if covered_visual {
                        continue;
                    }
                    // Keep a snapshot ready for every visible tile while the replacement is on (a static window never
                    // gets a capture frame otherwise), within the snapshot memory budget.
                    if WARM_SNAPSHOTS.load(std::sync::atomic::Ordering::Relaxed)
                        && !tile.pinned
                        && !tile.hidden
                        && host
                            .pictures
                            .get(&(tile.id, tile.cookie))
                            .is_some_and(|src| src.bitmap.is_none())
                    {
                        let warm_bytes: u64 = host
                            .pictures
                            .values()
                            .filter_map(|src| src.bitmap.as_ref())
                            .map(|b| {
                                let p = b.GetPixelSize();
                                planor::anim::snapshot_bytes(p.width as i32, p.height as i32)
                            })
                            .sum();
                        if warm_bytes < planor::anim::SNAPSHOT_CAP_BYTES
                            && let (Some(src), Some(surface)) = (
                                host.pictures.get_mut(&(tile.id, tile.cookie)),
                                host.surface.as_ref(),
                            )
                        {
                            let _ = src.update(surface, 0);
                        }
                    }
                    // A window Planor animates itself (open, restore, full screen): while the sprite plays, the real
                    // window waits parked and its snapshot (the capture's GPU texture) is scaled, moved and faded
                    // by Direct2D. Without a snapshot yet the window still waits parked and nothing is drawn for it: the
                    // normal path would show the real window at full size for a frame before the sprite starts (the
                    // flicker the live smoothness check caught). The sprite joins as soon as its snapshot exists.
                    if (t < 1. || open_handoff)
                        && !tile.pinned
                        && !self.fullscreen_snapshot_skipped.contains(&tile.id)
                        && let Some(sp) = s.sprites.iter().find(|sp| sp.id == tile.id)
                    {
                        let key = if host
                            .pictures
                            .get(&(tile.id, tile.cookie))
                            .is_some_and(|src| src.bitmap.is_some())
                        {
                            (tile.id, tile.cookie)
                        } else if sp.effect.appears() {
                            host.pictures
                                .iter()
                                .find(|((id, _), src)| *id == tile.id && src.bitmap.is_some())
                                .map(|(&k, _)| k)
                                .unwrap_or((tile.id, tile.cookie))
                        } else {
                            (tile.id, tile.cookie)
                        };
                        let open_stage = if t < 1.
                            && matches!(sp.effect, planor::anim::Effect::Open)
                        {
                            let has_ready_bitmap = |h: &Host| {
                                h.pictures
                                    .get(&key)
                                    .and_then(|s| s.bitmap.as_ref())
                                    .is_some_and(|bm| {
                                        let px = bm.GetPixelSize();
                                        !is_capture_stale(
                                            (px.width as i32, px.height as i32),
                                            (tile.rect.w, tile.rect.h),
                                            None,
                                            true,
                                        )
                                    })
                            };
                            let mut stage = match self.open_stage.get(&tile.id).copied() {
                                Some(st) => st,
                                None => {
                                    if (self.open_painted.contains(&tile.id)
                                        || key.1 != tile.cookie)
                                        && has_ready_bitmap(host)
                                    {
                                        self.open_painted.insert(tile.id);
                                        OpenStage::Ready
                                    } else if let Some(rect) = open_staging_rect(
                                        tile.id,
                                        tile.rect,
                                        &tile.monitor,
                                        bound,
                                        &s.tiles,
                                        &self.origins,
                                        &s.sprites,
                                        &scratch.mine,
                                    ) {
                                        if self.frame_of_scene == 0 {
                                            OpenStage::ParkingFirst { rect }
                                        } else {
                                            OpenStage::StagingOnScreen { rect }
                                        }
                                    } else {
                                        OpenStage::Ready
                                    }
                                }
                            };
                            match stage {
                                OpenStage::ParkingFirst { rect } => {
                                    if self.frame_of_scene > 0 {
                                        stage = OpenStage::StagingOnScreen { rect };
                                    }
                                }
                                OpenStage::StagingOnScreen { rect } => {
                                    if win32::frame(tile.id).is_some_and(|got| {
                                        (got.x - rect.x).abs() <= 24
                                            && (got.y - rect.y).abs() <= 24
                                            && (got.w - rect.w).abs() <= 24
                                            && (got.h - rect.h).abs() <= 24
                                    }) {
                                        if let Some(src) = host.pictures.get_mut(&key) {
                                            if let Some(surface) = host.surface.as_ref() {
                                                let _ = src.update(surface, 0);
                                            }
                                            src.bitmap = None;
                                        }
                                        windows_sys::Win32::Graphics::Gdi::RedrawWindow(
                                            tile.id as _,
                                            std::ptr::null(),
                                            std::ptr::null_mut(),
                                            windows_sys::Win32::Graphics::Gdi::RDW_INVALIDATE
                                                | windows_sys::Win32::Graphics::Gdi::RDW_ERASE
                                                | windows_sys::Win32::Graphics::Gdi::RDW_FRAME
                                                | windows_sys::Win32::Graphics::Gdi::RDW_ALLCHILDREN,
                                        );
                                        stage = OpenStage::Capturing {
                                            rect,
                                            since_frame: self.frame_of_scene,
                                        };
                                    }
                                }
                                OpenStage::Capturing { since_frame, .. } => {
                                    if self.frame_of_scene > since_frame
                                        && let (Some(src), Some(surface)) =
                                            (host.pictures.get_mut(&key), host.surface.as_ref())
                                    {
                                        if src.bitmap.as_ref().is_some_and(|bm| {
                                            let px = bm.GetPixelSize();
                                            is_capture_stale(
                                                (px.width as i32, px.height as i32),
                                                (tile.rect.w, tile.rect.h),
                                                None,
                                                true,
                                            )
                                        }) {
                                            src.bitmap = None;
                                        }
                                        let _ = src.update(surface, 0);
                                        if has_ready_bitmap(host) {
                                            self.open_painted.insert(tile.id);
                                            stage = OpenStage::Ready;
                                        }
                                    }
                                }
                                OpenStage::Ready => {}
                            }
                            if !matches!(stage, OpenStage::Ready)
                                && self.scene_started.elapsed() >= Duration::from_millis(250)
                            {
                                stage = OpenStage::Ready;
                            }
                            self.open_stage.insert(tile.id, stage);
                            Some(stage)
                        } else {
                            None
                        };
                        let draw = if matches!(
                            open_stage,
                            Some(
                                OpenStage::ParkingFirst { .. }
                                    | OpenStage::StagingOnScreen { .. }
                                    | OpenStage::Capturing { .. }
                            )
                        ) {
                            None
                        } else {
                            // An opening window's picture is trusted only after an on-screen paint
                            // confirmation (staging) or a previous capture of the same window.
                            let confirm_painted = matches!(sp.effect, planor::anim::Effect::Open)
                                && !self.open_painted.contains(&tile.id)
                                && key.1 == tile.cookie;
                            let mut painted_now = false;
                            let draw = Self::sprite_draw(
                                host,
                                sp,
                                key,
                                tile.rect,
                                t.min(1.),
                                drawn_window_opacity(
                                    sp.id,
                                    s.dragged_id,
                                    s.drag_opacity,
                                    s.action,
                                    true,
                                ),
                                confirm_painted,
                                &mut painted_now,
                            );
                            if painted_now {
                                self.open_painted.insert(tile.id);
                            }
                            draw
                        };
                        let fullscreen_effect = matches!(
                            sp.effect,
                            planor::anim::Effect::FullscreenEnter
                                | planor::anim::Effect::FullscreenExit
                        );
                        let fullscreen_waiting = fullscreen_effect && draw.is_none() && t < 1.;
                        // N-061: a starting app that does not pump its message loop keeps its own
                        // window on screen (still unpainted) until the queued park reaches it. Cover
                        // that real frame with the theme-coloured placeholder; the card is clipped
                        // to the monitor, stays below unmanaged-window holes, and ends as soon as
                        // the window parks or the bounded wait expires.
                        if !s.live && !tile.hidden && !tile.preview {
                            let staged_at = match open_stage {
                                Some(
                                    OpenStage::ParkingFirst { rect }
                                    | OpenStage::StagingOnScreen { rect }
                                    | OpenStage::Capturing { rect, .. },
                                ) => Some(rect),
                                _ => None,
                            };
                            if let Some(r) = open_native_placeholder(
                                sp.effect,
                                draw.is_some(),
                                staged_at,
                                win32::frame(tile.id),
                                host.b,
                                self.scene_started.elapsed().as_millis() as u64,
                            ) {
                                scratch.cards.push(CardDraw {
                                    rect: Rect {
                                        x: r.x - host.b.x,
                                        y: r.y - host.b.y,
                                        w: r.w,
                                        h: r.h,
                                    },
                                    spinner_alpha: 0.0,
                                    spinner_angle_rad: 0.0,
                                    clip: None,
                                    underneath: false,
                                });
                            }
                        }
                        // A missing or undersized fullscreen capture must not fall through to ordinary live resizing:
                        // hold the real window at its source rect while capture retries, then use the normal resize
                        // fallback only if the bounded wait expires. Appearing windows keep their existing wait behavior.
                        if draw.is_some() || (t < 1. && (sp.effect.appears() || fullscreen_effect))
                        {
                            let waiting = if t >= 1. {
                                fullscreen_preserved_rect(tile.rect, tile.os_frame, tile.fullscreen)
                            } else if fullscreen_waiting {
                                sp.from
                            } else {
                                match open_stage {
                                    Some(
                                        OpenStage::StagingOnScreen { rect }
                                        | OpenStage::Capturing { rect, .. },
                                    ) => rect,
                                    _ => {
                                        let park_size = fullscreen_park_rect(sp, tile.rect);
                                        parked_target_rect_for_monitor(
                                            park,
                                            park_size,
                                            host.b,
                                            bound,
                                            &all_monitors,
                                        )
                                    }
                                }
                            };
                            let f = planor::anim::snap(
                                sp.from,
                                sp.to,
                                planor::anim::sample(sp.effect, sp.from, sp.to, t.min(1.)).rect,
                            );
                            let at = Rect {
                                x: f.x as i32,
                                y: f.y as i32,
                                w: f.w as i32,
                                h: f.h as i32,
                            };
                            if let Some(draw) = draw {
                                let dst_rect = Rect {
                                    x: draw.dst.x as i32,
                                    y: draw.dst.y as i32,
                                    w: draw.dst.w as i32,
                                    h: draw.dst.h as i32,
                                };
                                if s.diagnostics
                                    && let Some(msg) =
                                        crate::flagger::check_proxy_aspect(draw.src, dst_rect)
                                {
                                    crate::flagger::emit_runtime_flag(
                                        "proxy_stretch_or_smear",
                                        "error",
                                        "animation",
                                        s.epoch as i64,
                                        Some(tile.id),
                                        Some(at),
                                        Some(dst_rect),
                                        format!("sprite hwnd {}: {msg}", tile.id),
                                    );
                                }
                                let mut draw = draw;
                                if sp.underneath.is_none()
                                    && matches!(
                                        sp.effect,
                                        planor::anim::Effect::FullscreenEnter
                                            | planor::anim::Effect::FullscreenExit
                                    )
                                {
                                    draw.clip = Some(Rect {
                                        x: bound.x - host.b.x,
                                        y: bound.y - host.b.y,
                                        w: bound.w,
                                        h: bound.h,
                                    });
                                }
                                if fullscreen_effect && sp.underneath.is_none() {
                                    scratch.fullscreen_sprite_ids.push(tile.id);
                                }
                                if let Some(u) = sp.underneath {
                                    scratch.pending_underneath_sprites.push((
                                        draw,
                                        u,
                                        bound,
                                        tile.color.map(|color| (at, color)),
                                        (tile.id, at),
                                    ));
                                } else {
                                    if crate::obs::frames_active() {
                                        scratch.proxies.push((tile.id, at, draw.src, 1));
                                    }
                                    scratch.sprites.push(draw);
                                    // Draw the border only when the sprite itself is drawn (no empty hollow border
                                    // floating while waiting for a fresh capture) and above sprites.
                                    if let Some(color) = tile.color {
                                        scratch
                                            .lines
                                            .push(border_line_above(at, color, bound, host.b));
                                    }
                                }
                            }
                            // Record the sprite's visual rect (not `waiting` at park_x) so an interrupting
                            // move continues smoothly from here instead of flying in from off-screen right.
                            scratch.tile_visual_rects.insert(tile.id, at);
                            scratch.next.insert(tile.id, at);
                            scratch.keep.insert(tile.id);
                            scratch.placements.push((tile.id, waiting));
                            continue;
                        }
                    }
                    let (o, r) = if skip_cover_motion {
                        (tile.rect, tile.rect)
                    } else {
                        let orig = self.origins[&tile.id];
                        let has_overlapping_incoming = s.action == "drag_reflow"
                            && s.tiles.iter().any(|other| {
                                other.id != tile.id
                                    && &other.monitor == name
                                    && intersect(other.rect, bound).is_some()
                                    && intersect(other.rect, orig).is_some()
                            });
                        let anchored = t < 1.
                            && drag_reflow_anchor_outgoing(
                                s.action,
                                orig,
                                tile.rect,
                                bound,
                                has_overlapping_incoming,
                            );
                        let cur = if anchored {
                            orig
                        } else {
                            interpolate(orig, tile.rect, t)
                        };
                        (orig, cur)
                    };
                    scratch.next.insert(tile.id, r);
                    let was_live_proxy = self.handoff_ids.contains(&tile.id)
                        && !tile.hidden
                        && !tile.pinned
                        && intersect(tile.rect, bound) == Some(tile.rect);
                    let (post_live_park, post_live_stand_in) =
                        post_live_scroll_stand_in(was_live_proxy, t, open_handoff);
                    let moving = (!skip_cover_motion && t < 1. && o != tile.rect) || post_live_park;
                    let live_proxy = s.live
                        && !tile.pinned
                        && (self.live_ids.contains(&tile.id)
                            || self.origins[&tile.id] != tile.rect);
                    if live_proxy {
                        self.live_ids.insert(tile.id);
                    }
                    // A DWM thumbnail is composed by DWM above everything this overlay draws, so the drop zone
                    // would hide under a neighbour's stand-in. While a cue shows on this monitor, stand-ins are
                    // captured pictures (drawn before the cue) instead of thumbnails.
                    let live_proxy = live_proxy || (cue_on_monitor && !tile.pinned);
                    let tile_opacity = drawn_window_opacity(
                        tile.id,
                        s.dragged_id,
                        s.drag_opacity,
                        s.action,
                        moving || live_proxy,
                    );
                    if !moving && !s.live && tile.fullscreen && tile.rect == host.b {
                        full = true
                    }
                    // Keep the drawing stand-in rect (`rs`) and the parking decision (`tile.rect` vs
                    // `bound`) separate, and restrict `open_handoff` stand-ins to tiles that moved.
                    let (rs, clip, park_window, proxy_motion) = tile_stand_in_and_park(
                        o,
                        r,
                        tile.rect,
                        bound,
                        t,
                        open_handoff,
                        moving,
                        live_proxy,
                        tile.pinned,
                        tile.preview,
                        tile.hidden,
                    );
                    let proxy = proxy_motion || post_live_stand_in;
                    let resizing_motion = !s.live
                        && !tile.pinned
                        && !tile.hidden
                        && !tile.fullscreen
                        && (moving || open_handoff)
                        && (o.w != tile.rect.w || o.h != tile.rect.h)
                        && o.w > 0
                        && o.h > 0;
                    let shrunk_clip =
                        monitor_has_underneath && (o.w > tile.rect.w || o.h > tile.rect.h);
                    let clip = clip.and_then(|c| {
                        shrink_clip_for_underneath(c, o, r, tile.rect, monitor_has_underneath)
                    });
                    // Exclude any higher-priority (focused/on-screen) tile's live rect from a
                    // lower-priority/outgoing proxy's clip so DWM thumbnails (`kind=0`) and Direct2D
                    // pictures (`kind=1`) NEVER overlap or punch through each other (#73).
                    let tile_prio = tile_paint_priority(tile.rect, bound, tile.color.is_some());
                    let clip = if tile_prio < 2 && (moving || open_handoff) {
                        let mut trimmed = clip;
                        for other in s.tiles.iter().filter(|other| {
                            other.id != tile.id
                                && &other.monitor == name
                                && !other.hidden
                                && !other.pinned
                                // A tile with its own sprite (open, close, minimize, fullscreen) paints that sprite
                                // itself: its tile stand-in must not carve a hole in a neighbour that is only moving.
                                && !s.sprites.iter().any(|sp| sp.id == other.id)
                        }) {
                            let ob = intersect(other.bound, host.b).unwrap_or(host.b);
                            let other_prio =
                                tile_paint_priority(other.rect, ob, other.color.is_some());
                            if other_prio <= tile_prio {
                                continue;
                            }
                            let other_o =
                                self.origins.get(&other.id).copied().unwrap_or(other.rect);
                            let other_r = interpolate(other_o, other.rect, t);
                            let other_rs = stand_in_rect(other_o, other_r, t, open_handoff);
                            if let Some(fg_c) = intersect(other_rs, ob) {
                                trimmed = trimmed.and_then(|bg_c| {
                                    trim_rect_excluding_foreground(bg_c, fg_c, host.b.horizontal())
                                });
                            }
                        }
                        trimmed
                    } else {
                        clip
                    };
                    let mut drew_resizing_backing = false;
                    if resizing_motion
                        && let Some(r_clip) = intersect(r, bound)
                        && let (Some(source), Some(surface)) = (
                            host.pictures.get_mut(&(tile.id, tile.cookie)),
                            host.surface.as_ref(),
                        )
                    {
                        // Grab the pre-resize frame once on frame 0 if not yet warmed; freeze it
                        // for the rest of the transition so background reflow never blanks or
                        // collapses the continuously scaling stand-in.
                        if source.bitmap.is_none()
                            && self.frame_of_scene == 0
                            && let Err(e) = source.update(surface, 0)
                        {
                            if is_device_lost_hr(e.code().0)
                                || surface.gpu.GetDeviceRemovedReason().is_err()
                            {
                                source_device_lost = Some(surface.device_gen);
                            } else {
                                eprintln!("source frame: {e}");
                            }
                        }
                        if source_device_lost.is_none()
                            && let Some(bitmap) = &source.bitmap
                        {
                            let px = bitmap.GetPixelSize();
                            let src_size = (px.width as i32, px.height as i32);
                            let insets = if src_size.0 > o.w + 2 || src_size.1 > o.h + 2 {
                                win32::insets(tile.id).unwrap_or((0, 0))
                            } else {
                                (0, 0)
                            };
                            let src_full = capture_visible_src_rect(src_size, (o.w, o.h), insets);
                            let slices =
                                resizing_blit_slices(r, r_clip, src_full, (host.b.x, host.b.y));
                            let needs_bg = resizing_tile_needs_backdrop(r, r_clip, src_full);
                            if !slices.is_empty() || needs_bg {
                                let offset_x = if crate::fault::is(crate::fault::Fault::ProxyOffset)
                                {
                                    3
                                } else {
                                    0
                                };
                                if needs_bg {
                                    let matte = if crate::theme::system_is_dark() {
                                        0x191919
                                    } else {
                                        0xF3F3F3
                                    };
                                    scratch.backdrops.push((
                                        Rect {
                                            x: r_clip.x - host.b.x + offset_x,
                                            y: r_clip.y - host.b.y,
                                            w: r_clip.w,
                                            h: r_clip.h,
                                        },
                                        matte,
                                    ));
                                }
                                if crate::obs::frames_active()
                                    && let Some(&(src0, _)) = slices.first()
                                {
                                    scratch.proxies.push((tile.id, r_clip, src0, 1));
                                }
                                for (src_r, dst_r) in slices {
                                    if s.diagnostics
                                        && let Some(msg) =
                                            crate::flagger::check_proxy_aspect(src_r, dst_r)
                                    {
                                        crate::flagger::emit_runtime_flag(
                                            "proxy_stretch_or_smear",
                                            "error",
                                            "animation",
                                            s.epoch as i64,
                                            Some(tile.id),
                                            Some(r_clip),
                                            Some(dst_r),
                                            format!("hwnd {}: {msg}", tile.id),
                                        );
                                    }
                                    let drawn = Rect {
                                        x: dst_r.x + offset_x,
                                        ..dst_r
                                    };
                                    scratch.backing.push((
                                        drawn,
                                        src_r,
                                        bitmap.clone(),
                                        drawn_window_opacity(
                                            tile.id,
                                            s.dragged_id,
                                            s.drag_opacity,
                                            s.action,
                                            moving,
                                        ),
                                    ));
                                }
                                host.hide_thumbnail(tile.id);
                                scratch.keep.insert(tile.id);
                                if let Some(color) = tile.color {
                                    scratch.lines.push(border_line(r, color, bound, host.b));
                                }
                                scratch.tile_visual_rects.insert(tile.id, r_clip);
                                drew_resizing_backing = true;
                            }
                        }
                    }
                    if !drew_resizing_backing && let Some(c) = clip {
                        // A DWM thumbnail is composed by DWM above the overlay and is not clipped by the overlay's
                        // window region when the hole is partial: a parked tile's thumbnail painted over an unmanaged
                        // window that overlapped it although the scene listed its hole (Win+W 2026-12-14 #1, GitHub
                        // #169). Where a hole overlaps the clip, use the captured picture instead: Direct2D masks the
                        // holes over it, like the other holes.
                        let overlaps_hole = !thumbnail_clear_of_holes(c, &scratch.region_holes);
                        let proxy_thumb = proxy && !overlaps_hole;
                        if overlaps_hole {
                            host.hide_thumbnail(tile.id);
                        }
                        // In motion the captured picture normally replaces the thumbnail, so position it hidden
                        // and show it only if no picture is drawn, after the region holes are applied (#110).
                        let defer_show = defer_thumbnail_show(moving, live_proxy, open_handoff);
                        // A thumbnail shown now (settled peek) or already visible (moved at scroll start) is
                        // composed as soon as it is positioned: cut the holes it overlaps first (#110 review R1/R2).
                        if proxy_thumb
                            && (!defer_show || host.thumbs.get(&tile.id).is_some_and(|t| t.visible))
                            && let Some(cut) = holes_needed_before_showing(
                                host.applied_holes.as_deref().unwrap_or(&[]),
                                &scratch.region_holes,
                                c,
                            )
                        {
                            host.apply_rgn_holes(&cut);
                        }
                        let proxy_opacity = tile_opacity;
                        let thumb_opacity = (proxy_opacity.clamp(0.2, 1.0) * 255.0).round() as u8;
                        let thumb_ok = proxy_thumb
                            && host.thumbnail(tile.id, rs, c, !defer_show, thumb_opacity);
                        let mut drew_backing = false;
                        if proxy
                            && should_draw_backing(moving, live_proxy, open_handoff, thumb_ok)
                            && let (Some(source), Some(surface)) = (
                                host.pictures.get_mut(&(tile.id, tile.cookie)),
                                host.surface.as_ref(),
                            )
                        {
                            let cur_frame = win32::frame(tile.id);
                            let in_motion = moving || open_handoff;
                            if let Some(bm) = &source.bitmap {
                                let px = bm.GetPixelSize();
                                if is_capture_stale(
                                    (px.width as i32, px.height as i32),
                                    (rs.w, rs.h),
                                    cur_frame,
                                    in_motion,
                                ) {
                                    source.bitmap = None;
                                }
                            }
                            // Every drawn stand-in is live: the window's newest captured frame is copied into
                            // its picture (one GPU copy, no allocation), so any window (video, browser,
                            // terminal, a fullscreen app scrolled half off) keeps updating while the strip
                            // scrolls, a group rolls or the fingers rest mid-swipe. WGC only delivers a frame
                            // when the window changed, so a static window costs nothing. The first picture
                            // and any size change still go through `update`.
                            let live_result = if source.bitmap.is_some() {
                                source.update_live(surface).map(|_| ())
                            } else {
                                source.update(surface, 0)
                            };
                            if let Err(e) = live_result {
                                if is_device_lost_hr(e.code().0)
                                    || surface.gpu.GetDeviceRemovedReason().is_err()
                                {
                                    source_device_lost = Some(surface.device_gen);
                                } else {
                                    eprintln!("source frame: {e}");
                                }
                            }
                            if source_device_lost.is_none()
                                && let Some(bitmap) = &source.bitmap
                            {
                                let px = bitmap.GetPixelSize();
                                let src_size = (px.width as i32, px.height as i32);
                                let frame_rect = cur_frame.unwrap_or(rs);
                                let mut wr = RECT::default();
                                let window_rect = (GetWindowRect(tile.id as _, &mut wr) != 0)
                                    .then(|| win32::rect(wr));
                                let dwm_insets = win32::insets(tile.id).unwrap_or((0, 0));
                                let wgc_insets = wgc_capture_insets(
                                    src_size,
                                    frame_rect,
                                    window_rect,
                                    dwm_insets,
                                );
                                if let Some((src_r, dst_r)) = choose_proxy_backing(
                                    rs,
                                    c,
                                    src_size,
                                    wgc_insets,
                                    (host.b.x, host.b.y),
                                    moving,
                                    live_proxy,
                                    open_handoff,
                                    thumb_ok,
                                ) {
                                    // Injected fault `proxy_offset` (test mode only): draw 3 px right of the record.
                                    let drawn =
                                        if crate::fault::is(crate::fault::Fault::ProxyOffset) {
                                            Rect {
                                                x: dst_r.x + 3,
                                                ..dst_r
                                            }
                                        } else {
                                            dst_r
                                        };
                                    scratch.backing.push((
                                        drawn,
                                        src_r,
                                        bitmap.clone(),
                                        proxy_opacity,
                                    ));
                                    if crate::obs::frames_active() {
                                        let d = Rect {
                                            x: dst_r.x + host.b.x,
                                            y: dst_r.y + host.b.y,
                                            ..dst_r
                                        };
                                        scratch.proxies.push((tile.id, d, src_r, 1));
                                    }
                                    drew_backing = true;
                                }
                            }
                        }
                        if thumb_ok {
                            if drew_backing {
                                host.hide_thumbnail(tile.id);
                            } else {
                                scratch.thumb_rects.push(c);
                                if crate::obs::frames_active()
                                    && let Some((src_r, dst_r)) =
                                        host.thumbs.get(&tile.id).and_then(|t| t.blit)
                                {
                                    let d = Rect {
                                        x: dst_r.x + host.b.x,
                                        y: dst_r.y + host.b.y,
                                        ..dst_r
                                    };
                                    scratch.proxies.push((tile.id, d, src_r, 0));
                                }
                                if defer_show {
                                    scratch.deferred_thumbs.push(tile.id);
                                }
                            }
                            scratch.keep.insert(tile.id);
                        }
                        if should_register_peek_hit(
                            moving,
                            s.live,
                            open_handoff,
                            park_window,
                            thumb_ok,
                            drew_backing,
                        ) {
                            scratch.host_hits.push((c, tile.id));
                        }
                        if let Some(color) = tile.color {
                            // The border follows what is drawn: during motion that is the stand-in (`rs`,
                            // the window's real size gliding), not the in-between rectangle, which grew or
                            // shrank ahead of the picture ("border grows faster than the animation").
                            let b = if proxy {
                                if shrunk_clip { c } else { rs }
                            } else {
                                r
                            };
                            scratch.lines.push(border_line(b, color, bound, host.b))
                        }
                        scratch.tile_visual_rects.insert(tile.id, c);
                        if !proxy && !tile.hidden && !tile.pinned {
                            scratch.live_occluders.push(Rect {
                                x: c.x - host.b.x,
                                y: c.y - host.b.y,
                                ..c
                            });
                        }
                    }
                    let effective_rect =
                        fullscreen_preserved_rect(tile.rect, tile.os_frame, tile.fullscreen);
                    let holes_overlap = scratch
                        .mine
                        .iter()
                        .any(|&h| intersect(effective_rect, h).is_some());
                    let target = if park_window {
                        if t < 1.
                            && can_preresize_on_screen(
                                o,
                                effective_rect,
                                bound,
                                drew_resizing_backing,
                                holes_overlap,
                            )
                        {
                            scratch.async_pre_resize.insert(tile.id);
                            effective_rect
                        } else {
                            // When a frozen resizing bitmap owns the visual, pre-resize the parked
                            // window to `effective_rect` in parallel so it is ready at `t = 1.`;
                            // otherwise keep `origin` size so the DWM thumbnail does not collapse.
                            let park_rect = if drew_resizing_backing
                                || intersect(effective_rect, bound).is_none()
                            {
                                effective_rect
                            } else {
                                parked_motion_rect(o, effective_rect, t, tile.fullscreen)
                            };
                            parked_target_rect_for_monitor(
                                park,
                                park_rect,
                                host.b,
                                bound,
                                &all_monitors,
                            )
                        }
                    } else {
                        effective_rect
                    };
                    if !tile.pinned {
                        scratch.placements.push((tile.id, target));
                        if t >= 1. && !s.live {
                            scratch.settled_tiles.push(planor::SettledTile {
                                id: tile.id,
                                rect: tile.rect,
                                bound,
                                expect_on_screen: !proxy,
                                focused: !proxy && tile.color.is_some(),
                            });
                        }
                    }
                }
                let work = s
                    .monitors
                    .iter()
                    .find(|m| &m.0 == name)
                    .map(|m| m.1)
                    .unwrap_or(host.b);
                if t < 1. {
                    for sp in s.sprites.iter().filter(|sp| sp.effect.vanishes()) {
                        let (cx, cy) = (sp.from.x + sp.from.w / 2, sp.from.y + sp.from.h / 2);
                        if cx < host.b.x
                            || cx >= host.b.x + host.b.w
                            || cy < host.b.y
                            || cy >= host.b.y + host.b.h
                        {
                            continue;
                        }
                        let key = host.pictures.keys().find(|k| k.0 == sp.id).copied();
                        let mut painted_now = false;
                        if let Some(key) = key
                            && let Some(draw) = Self::sprite_draw(
                                host,
                                sp,
                                key,
                                sp.from,
                                t,
                                drawn_window_opacity(
                                    sp.id,
                                    s.dragged_id,
                                    s.drag_opacity,
                                    s.action,
                                    true,
                                ),
                                false,
                                &mut painted_now,
                            )
                        {
                            let dst_rect = Rect {
                                x: draw.dst.x as i32,
                                y: draw.dst.y as i32,
                                w: draw.dst.w as i32,
                                h: draw.dst.h as i32,
                            };
                            if s.diagnostics
                                && let Some(msg) =
                                    crate::flagger::check_proxy_aspect(draw.src, dst_rect)
                            {
                                crate::flagger::emit_runtime_flag(
                                    "proxy_stretch_or_smear",
                                    "error",
                                    "animation",
                                    s.epoch as i64,
                                    Some(sp.id),
                                    Some(sp.from),
                                    Some(dst_rect),
                                    format!("vanishing sprite hwnd {}: {msg}", sp.id),
                                );
                            }
                            let world_at = Rect {
                                x: dst_rect.x + host.b.x,
                                y: dst_rect.y + host.b.y,
                                ..dst_rect
                            };
                            if let Some(u) = sp.underneath {
                                scratch.pending_underneath_sprites.push((
                                    draw,
                                    u,
                                    work,
                                    None,
                                    (sp.id, world_at),
                                ));
                            } else {
                                if crate::obs::frames_active() {
                                    scratch.proxies.push((sp.id, world_at, draw.src, 1));
                                }
                                scratch.sprites.push(draw);
                            }
                        }
                    }
                }
                // Resolve clip rects for underneath sprites and cover cards now that all tiles on this
                // monitor have recorded their live visual rectangles.
                for (mut draw, u, clip_bound, border, (tile_id, at)) in
                    scratch.pending_underneath_sprites.drain(..)
                {
                    let anchor_vis = scratch
                        .tile_visual_rects
                        .get(&u.anchor)
                        .copied()
                        .unwrap_or(u.anchor_rect);
                    let Some((clip_world, on_top)) =
                        resolve_underneath_sprite_clip(clip_bound, anchor_vis, u.clip)
                    else {
                        continue;
                    };
                    draw.clip = Some(Rect {
                        x: clip_world.x - host.b.x,
                        y: clip_world.y - host.b.y,
                        ..clip_world
                    });
                    draw.underneath = !on_top;
                    if crate::obs::frames_active()
                        && let Some(vis) = intersect(at, clip_world)
                    {
                        scratch.proxies.push((tile_id, vis, draw.src, 1));
                    }
                    scratch.sprites.push(draw);
                    if let Some((at, color)) = border {
                        scratch
                            .lines
                            .push(border_line_underneath(at, color, clip_world, host.b));
                    }
                }
                for (mut card, u, clip_bound, border) in scratch.pending_underneath_cards.drain(..)
                {
                    let anchor_vis = scratch
                        .tile_visual_rects
                        .get(&u.anchor)
                        .copied()
                        .unwrap_or(u.anchor_rect);
                    let Some(clip_world) =
                        planor::anim::clip_rect_for_underneath(clip_bound, anchor_vis, u.clip)
                    else {
                        continue;
                    };
                    card.clip = Some(Rect {
                        x: clip_world.x - host.b.x,
                        y: clip_world.y - host.b.y,
                        ..clip_world
                    });
                    card.underneath = true;
                    scratch.cards.push(card);
                    if let Some((shown, color)) = border {
                        scratch
                            .lines
                            .push(border_line_underneath(shown, color, clip_world, host.b));
                    }
                }
                if let Some((r, c)) = s
                    .drag_border
                    .filter(|(r, _)| drag_border_belongs_here(*r, host.b))
                {
                    let o = (s.width.ceil() as i32).max(1);
                    let out = Rect {
                        x: r.x - o,
                        y: r.y - o,
                        w: r.w + 2 * o,
                        h: r.h + 2 * o,
                    };
                    // Never over the taskbar: clip to this monitor's work area.
                    let work = s
                        .monitors
                        .iter()
                        .find(|m| &m.0 == name)
                        .map(|m| m.1)
                        .unwrap_or(host.b);
                    if out.intersect(work).is_some() {
                        scratch.lines.push(border_line_above(out, c, work, host.b));
                    }
                }
                host.thumbs.retain(|id, t| {
                    if scratch.keep.contains(id) {
                        true
                    } else {
                        DwmUnregisterThumbnail(t.handle);
                        false
                    }
                });
                if !full {
                    if scratch.mine.is_empty() {
                        scratch.hits.append(&mut scratch.host_hits);
                    } else {
                        for (hit_rect, id) in scratch.host_hits.drain(..) {
                            for piece in crate::daemon::subtract_rects(hit_rect, &scratch.mine) {
                                scratch.hits.push((piece, id));
                            }
                        }
                    }
                }
                scratch.cue = s.cue.as_ref().filter(|c| &c.monitor == name).map(|c| {
                    let phase_ms = c.started_at.elapsed().as_millis() as u64;
                    CueDraw {
                        pictures: Vec::new(),
                        cue: c.clone(),
                        host_origin: (host.b.x, host.b.y),
                        world_holes: scratch.mine.clone(),
                        phase_ms,
                        // One bucket per millisecond: every refresh-cadence poll draws a new frame (a 33 ms bucket capped
                        // the animation at ~30 fps, which looked choppy).
                        phase_bucket: phase_ms,
                    }
                });
                scratch.slot_bar = s.slot_bar.and_then(|b| {
                    let local = b.rect.intersect(host.b)?;
                    Some(SlotBarDraw {
                        rect: Rect {
                            x: local.x - host.b.x,
                            y: local.y - host.b.y,
                            ..local
                        },
                        horizontal: b.horizontal,
                    })
                });
                scratch.shadows.clear();
                for st in &s.shadow_preview {
                    let Some(local) = st.rect.intersect(host.b) else {
                        continue;
                    };
                    // Keep the shadow copy live: pull the newest capture while the preview is shown.
                    let bitmap = {
                        let (pics, surface) = (&mut host.pictures, host.surface.as_ref());
                        if let (Some((_, src)), Some(surface)) = (
                            pics.iter_mut()
                                .find(|(k, _)| k.0 == st.id && k.1 == st.cookie),
                            surface,
                        ) {
                            if src.bitmap.is_some() {
                                let _ = src.update_live(surface);
                            } else {
                                let _ = src.update(surface, 0);
                            }
                        }
                        pics.iter()
                            .find(|(k, _)| k.0 == st.id && k.1 == st.cookie)
                            .and_then(|(_, src)| src.bitmap.clone())
                    };
                    scratch.shadows.push(ShadowDraw {
                        rect: Rect {
                            x: local.x - host.b.x,
                            y: local.y - host.b.y,
                            ..local
                        },
                        opacity: st.opacity,
                        bitmap,
                        focused: st.dragged,
                    });
                }
                scratch.world_holes = scratch.mine.clone();
                scratch.dragged_hole =
                    dragged_rect.and_then(|h| dragged_hole_index(h, &scratch.world_holes));
                if let Some(dead_gen) = source_device_lost {
                    reset_shared_devices_if_generation(dead_gen);
                    invalidated_device_gen = Some(dead_gen);
                    host.invalidate_gpu(&mut self.next_host_gen);
                    scratch.backing.clear();
                    scratch.sprites.clear();
                }
                let dpi = GetDpiForWindow(host.h) as f32 / 96.;
                let width = s.width * dpi;
                let radius = s.radius * dpi;
                let has_d2d = !scratch.lines.is_empty()
                    || scratch.cue.is_some()
                    || scratch.slot_bar.is_some()
                    || !scratch.shadows.is_empty()
                    || !scratch.cards.is_empty()
                    || !scratch.sprites.is_empty()
                    || !scratch.backing.is_empty();
                let want_visible = !full && (!scratch.keep.is_empty() || has_d2d);
                let mut sprite_frame_committed = false;
                if !want_visible {
                    clear_hidden_frame_state(
                        &mut host.last_draw,
                        &mut host.want_visible,
                        &mut host.last_draw_valid,
                        &mut host.desired_rgn_holes,
                    );
                    if host.visible {
                        ShowWindow(host.h, SW_HIDE);
                        host.visible = false;
                    }
                } else {
                    host.want_visible = true;
                    if crate::obs::frames_active() {
                        let solid_w = (width.floor() as i32).clamp(1, 16) as u8;
                        let rad_px = (radius.ceil() as i32).clamp(0, 64) as u8;
                        for l in &scratch.lines {
                            scratch.obs_borders.push((
                                l.rect.x + host.b.x,
                                l.rect.y + host.b.y,
                                l.rect.w,
                                l.rect.h,
                                l.clip.x + host.b.x,
                                l.clip.y + host.b.y,
                                l.clip.w,
                                l.clip.h,
                                l.color,
                                solid_w,
                                rad_px,
                            ));
                        }
                    }
                    if crate::fault::is(crate::fault::Fault::WrongBorder) {
                        for l in &mut scratch.lines {
                            l.color = 0xFF2020;
                        }
                    }
                    // Try recreating a lost GPU surface before drawing (do NOT reset recovery
                    // backoff until a full normal draw succeeds).
                    let now = Instant::now();
                    if host.surface.is_none()
                        && invalidated_device_gen.is_none()
                        && host.recovery.can_try(now)
                    {
                        match Surface::new(host.h, host.b) {
                            Ok(s) => {
                                host.surface = Some(s);
                                host.last_draw_valid = false;
                            }
                            Err(e) => {
                                if host.recovery.record_failure(now) {
                                    diag::trace(format!("overlay GPU surface create failed: {e}"));
                                }
                            }
                        }
                    }
                    // Always record the desired frame (even when `surface` is None or `backing`
                    // pictures are drawn) so idle recovery restores the latest borders/holes.
                    if host.surface.is_none() {
                        record_visible_frame_state(
                            &mut host.last_draw,
                            &mut host.want_visible,
                            &mut host.last_draw_valid,
                            scratch.cue.as_ref(),
                            &scratch.cards,
                            &scratch.lines,
                            &scratch.local_holes,
                            width,
                            radius,
                            dpi,
                            !scratch.backing.is_empty()
                                || !scratch.sprites.is_empty()
                                || !scratch.shadows.is_empty()
                                || scratch.slot_bar.is_some(),
                            false,
                        );
                    }
                    // 1. Draw and commit BEFORE updating region or showing the overlay window.
                    if let Some(surface) = host.surface.as_mut() {
                        let sig_matches = scratch.backing.is_empty()
                            && scratch.sprites.is_empty()
                            && scratch.shadows.is_empty()
                            && scratch.slot_bar.is_none()
                            && host.last_draw_valid
                            && host.last_draw.matches(
                                scratch.cue.as_ref(),
                                &scratch.cards,
                                &scratch.lines,
                                &scratch.local_holes,
                                width,
                                radius,
                                dpi,
                            );
                        let removed_before_skip =
                            sig_matches && surface.gpu.GetDeviceRemovedReason().is_err();
                        if !sig_matches || removed_before_skip {
                            let frame = DrawFrame {
                                backdrops: &scratch.backdrops,
                                pictures: &scratch.backing,
                                sprites: &scratch.sprites,
                                live_occluders: &scratch.live_occluders,
                                cue: scratch.cue.as_ref(),
                                slot_bar: scratch.slot_bar.as_ref(),
                                shadows: &scratch.shadows,
                                cards: &scratch.cards,
                                lines: &scratch.lines,
                                holes: &scratch.local_holes,
                                world_holes: &scratch.world_holes,
                                host_origin: (host.b.x, host.b.y),
                                dragged_hole: scratch.dragged_hole,
                                width,
                                radius,
                                dpi,
                                noise_ms: self.scene_started.elapsed().as_millis() as u64,
                                reduced_motion: s.reduced_motion,
                            };
                            let draw_start = Instant::now();
                            let drawn = if removed_before_skip {
                                Err(surface.gpu.GetDeviceRemovedReason().unwrap_err().into())
                            } else {
                                let _dspan =
                                    crate::perf::SpanGuard::new(crate::perf::SpanKind::RenderDraw);
                                surface.draw(&frame)
                            };
                            if draw_start.elapsed().as_millis() >= 100 {
                                diag::trace(format!(
                                    "SLOW render draw: {} ms",
                                    draw_start.elapsed().as_millis()
                                ))
                            }
                            if let Err(e) = drawn {
                                let removed_reason = surface.gpu.GetDeviceRemovedReason();
                                let device_lost =
                                    is_device_lost_error(e.as_ref()) || removed_reason.is_err();
                                let dead_gen = surface.device_gen;
                                let picture_only = !device_lost
                                    && (!scratch.backing.is_empty() || !scratch.sprites.is_empty());
                                if device_lost {
                                    diag::trace(format!(
                                        "DEVICE draw failed gen={dead_gen} err={e} removed={removed_reason:?}"
                                    ));
                                    reset_shared_devices_if_generation(dead_gen);
                                    invalidated_device_gen = Some(dead_gen);
                                    host.invalidate_gpu(&mut self.next_host_gen);
                                } else if picture_only {
                                    // Picture-only failure: drop capture sources and bump host
                                    // generation, then fall back to border-only with backoff.
                                    bump_host_generation(
                                        &mut host.generation,
                                        &mut self.next_host_gen,
                                    );
                                    let now = Instant::now();
                                    for &key in
                                        host.pictures.keys().chain(host.pending_sources.iter())
                                    {
                                        host.failed_sources.insert(key, now);
                                    }
                                    host.pictures.clear();
                                    host.pending_sources.clear();
                                    host.last_draw_valid = false;
                                } else {
                                    host.invalidate_gpu(&mut self.next_host_gen);
                                }
                                let retry_frame = DrawFrame {
                                    backdrops: &scratch.backdrops,
                                    pictures: &[],
                                    sprites: &[],
                                    live_occluders: &[],
                                    cue: scratch.cue.as_ref(),
                                    slot_bar: scratch.slot_bar.as_ref(),
                                    shadows: &scratch.shadows,
                                    cards: &scratch.cards,
                                    lines: &scratch.lines,
                                    holes: &scratch.local_holes,
                                    world_holes: &scratch.world_holes,
                                    host_origin: (host.b.x, host.b.y),
                                    dragged_hole: scratch.dragged_hole,
                                    width,
                                    radius,
                                    dpi,
                                    noise_ms: self.scene_started.elapsed().as_millis() as u64,
                                    reduced_motion: s.reduced_motion,
                                };
                                // Always retry borders on a surviving surface. Recreate a lost
                                // surface immediately only on the first failure. A degraded draw must
                                // still record a failure so it backs off instead of recreating
                                // every frame.
                                let immediate_ok = if picture_only || host.recovery.attempts == 0 {
                                    if let Some(existing) = host.surface.as_mut() {
                                        existing.draw(&retry_frame).is_ok()
                                    } else {
                                        match Surface::new(host.h, host.b) {
                                            Ok(mut fresh) => {
                                                if fresh.draw(&retry_frame).is_ok() {
                                                    host.surface = Some(fresh);
                                                    true
                                                } else {
                                                    if device_lost {
                                                        reset_shared_devices_if_generation(
                                                            fresh.device_gen,
                                                        );
                                                    }
                                                    false
                                                }
                                            }
                                            Err(_) => false,
                                        }
                                    }
                                } else {
                                    false
                                };
                                record_visible_frame_state(
                                    &mut host.last_draw,
                                    &mut host.want_visible,
                                    &mut host.last_draw_valid,
                                    scratch.cue.as_ref(),
                                    &scratch.cards,
                                    &scratch.lines,
                                    &scratch.local_holes,
                                    width,
                                    radius,
                                    dpi,
                                    !scratch.backing.is_empty()
                                        || !scratch.sprites.is_empty()
                                        || !scratch.shadows.is_empty()
                                        || scratch.slot_bar.is_some(),
                                    immediate_ok,
                                );
                                if immediate_ok && scratch.backing.is_empty() {
                                    host.recovery.reset();
                                    diag::trace(format!(
                                        "overlay GPU surface recovered immediately after draw error: {e}"
                                    ));
                                } else {
                                    if host.recovery.record_failure(Instant::now()) {
                                        let reason_str = match removed_reason {
                                            Err(r) => format!(" (reason: {r})"),
                                            Ok(()) => String::new(),
                                        };
                                        diag::trace(format!(
                                            "border draw failed: {e}{reason_str}; scheduling recovery"
                                        ));
                                        eprintln!("border draw: {e}{reason_str}");
                                    }
                                }
                            } else {
                                sprite_frame_committed = !scratch.sprites.is_empty();
                                let was_outage = host.recovery.logged;
                                host.recovery.reset();
                                if was_outage {
                                    diag::trace("overlay GPU surface recovered");
                                }
                                // Always record the desired frame even when `backing` pictures
                                // were drawn (e.g. settled peek/clipped proxies), while keeping
                                // `last_draw_valid = false` when `backing` is non-empty.
                                record_visible_frame_state(
                                    &mut host.last_draw,
                                    &mut host.want_visible,
                                    &mut host.last_draw_valid,
                                    scratch.cue.as_ref(),
                                    &scratch.cards,
                                    &scratch.lines,
                                    &scratch.local_holes,
                                    width,
                                    radius,
                                    dpi,
                                    !scratch.backing.is_empty()
                                        || !scratch.sprites.is_empty()
                                        || !scratch.shadows.is_empty()
                                        || scratch.slot_bar.is_some(),
                                    true,
                                );
                            }
                        }
                    }
                    // 2. Direct2D borders/zones/cards are masked inside `Surface::draw`. Only use
                    // `SetWindowRgn` (with bRedraw = 0 to prevent DWM flashing) when an active
                    // DWM thumbnail actually overlaps a hole. Store `desired_rgn_holes` on the host
                    // so idle GPU recovery restores it without clearing active thumbnail holes.
                    holes_intersecting_rects(
                        &scratch.region_holes,
                        &scratch.thumb_rects,
                        &mut scratch.rgn_holes,
                    );
                    host.desired_rgn_holes.clear();
                    host.desired_rgn_holes.extend_from_slice(&scratch.rgn_holes);
                    if s.diagnostics
                        && !scratch.region_holes.is_empty()
                        && !scratch.thumb_rects.is_empty()
                        && scratch.rgn_holes.is_empty()
                    {
                        // Holes and DWM thumbnails are both on this monitor but no hole overlaps a thumbnail: nothing is
                        // cut out of the overlay's window region. If an unmanaged window then shows a stand-in drawn
                        // over it (2026-12-14 note: Settings window cut by the left tile's thumbnail while render_holes
                        // listed it), this row says the region rule did not see the overlap. At most once a second.
                        thread_local! {
                            static LAST_NO_CUT: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
                        }
                        let due = LAST_NO_CUT.with(|c| {
                            let due = c
                                .get()
                                .is_none_or(|t| t.elapsed() >= Duration::from_secs(1));
                            if due {
                                c.set(Some(Instant::now()));
                            }
                            due
                        });
                        if due {
                            diag::trace(format!(
                                "RGN_NO_CUT holes={:?} thumbs={:?}",
                                scratch.region_holes, scratch.thumb_rects
                            ));
                        }
                    }
                    host.apply_rgn_holes(&scratch.rgn_holes);
                    for &id in &scratch.deferred_thumbs {
                        host.show_thumbnail(id);
                    }
                    // 3. Show the overlay window ONLY after content is drawn/committed and region
                    // is applied, so stale borders or holes are never composed for a frame.
                    let can_show = !scratch.keep.is_empty() || host.surface.is_some();
                    if can_show && !host.visible {
                        ShowWindow(host.h, SW_SHOWNOACTIVATE);
                        host.visible = true;
                    } else if !can_show && host.visible {
                        ShowWindow(host.h, SW_HIDE);
                        host.visible = false;
                    }
                    if host.visible && sprite_frame_committed {
                        for &id in &scratch.fullscreen_sprite_ids {
                            if !keep_overlay_above_window(host.h, id) {
                                diag::trace(format!(
                                    "fullscreen overlay z-order failed for hwnd {id}: {}",
                                    io::Error::last_os_error()
                                ));
                            }
                        }
                    }
                }
            }
            if let Some(dead_gen) = invalidated_device_gen {
                for host in self.hosts.values_mut() {
                    if host
                        .surface
                        .as_ref()
                        .is_some_and(|s| s.device_gen == dead_gen)
                    {
                        host.invalidate_gpu(&mut self.next_host_gen);
                    }
                }
            }
            if self.last_peeks.as_deref() != Some(scratch.hits.as_slice()) {
                win32::set_peeks(scratch.hits.clone());
                let slot = self.last_peeks.get_or_insert_with(Vec::new);
                slot.clear();
                slot.extend_from_slice(&scratch.hits);
            }
            any_cover_active
        }
    }

    unsafe fn apply_placements(
        &mut self,
        s: &Scene,
        t: f64,
        park: i32,
        open_handoff: bool,
        any_cover_active: bool,
    ) -> (u32, u64, bool) {
        unsafe {
            let scratch = &mut self.scratch;
            if !scratch.cover_placements.is_empty() {
                scratch.unsent_covers.clear();
                for &(id, rect) in &scratch.cover_placements {
                    if self.cover_sent.insert((s.epoch, id)) {
                        scratch.unsent_covers.push((id, rect));
                    }
                }
                if !scratch.unsent_covers.is_empty() {
                    place_async_for_epoch(s.epoch, &scratch.unsent_covers);
                }
            }
            partition_landing_placements(
                &scratch.placements,
                park,
                &self.cover_timed_out_ids,
                &mut scratch.parking,
                &mut scratch.landing,
                &mut scratch.async_landing,
            );
            // An edge-parked opening sprite waits with `want.x != park` (top 1 px under the taskbar);
            // route it into `scratch.parking` so it moves asynchronously on frame 0 without blocking.
            if t < 1. && (!s.sprites.is_empty() || !scratch.async_pre_resize.is_empty()) {
                let mut i = 0;
                while i < scratch.landing.len() {
                    let id = scratch.landing[i].0;
                    if s.sprites.iter().any(|sp| sp.id == id)
                        || scratch.async_pre_resize.contains(&id)
                    {
                        let item = scratch.landing.remove(i);
                        scratch.parking.push(item);
                    } else {
                        i += 1;
                    }
                }
            }
            // A window Planor animated with a sprite lands the moment the sprite ends, with a synchronous move: it
            // has no stand-in to hold over an asynchronous landing, and a window just restored from the taskbar did
            // not honour the asynchronous move in time (the landing timed out and it stayed parked).
            let sync_sprite_landings: Vec<Placement> = if t >= 1. && !s.sprites.is_empty() {
                let to_land: Vec<Placement> = scratch
                    .landing
                    .iter()
                    .chain(scratch.async_landing.iter())
                    .copied()
                    .filter(|p| {
                        s.sprites.iter().any(|sp| sp.id == p.0)
                            && !win32::frame(p.0).is_some_and(|got| rect_matches(got, p.1))
                    })
                    .collect();
                if !to_land.is_empty()
                    && s.epoch == EPOCH.load(std::sync::atomic::Ordering::Acquire)
                {
                    if s.diagnostics && s.action == "fullscreen" {
                        for &(id, want) in &to_land {
                            if let Some(host) = s
                                .tiles
                                .iter()
                                .find(|tile| tile.id == id)
                                .and_then(|tile| self.hosts.get(&tile.monitor))
                            {
                                diag::trace(format!(
                                    "FULLSCREEN_LAND seq={} frame={} hwnd={} host={} host_visible={} real_above={} current={:?} target={:?} dwm={:?}",
                                    s.epoch,
                                    self.frame_of_scene,
                                    id,
                                    host.h as isize,
                                    host.visible,
                                    window_above_overlay(id, host.h),
                                    win32::frame(id),
                                    want,
                                    win32::dwm_frame_counters().map(|c| c.0),
                                ));
                            }
                        }
                    }
                    let stamped =
                        self.placement_throttle
                            .filter(&to_land, Instant::now(), PLACEMENT_RETRY);
                    if !stamped.is_empty()
                        && let Err(e) = win32::place(&stamped)
                    {
                        win32::record_place_error(
                            stamped.first().map(|p| p.0),
                            e.as_ref(),
                            "sprite landing placement failed",
                        );
                    }
                }
                to_land
            } else {
                Vec::new()
            };
            let start = Instant::now();
            // Hole-only and focus-only refreshes carry `action == "idle"` and `!force_place`:
            // skip OS window placement only when every target (including parked windows at `park`)
            // already matches its actual `win32::frame` within 2 px.
            if all_targets_already_placed(
                s.action,
                s.force_place,
                !scratch.cover_placements.is_empty(),
                &scratch.placements,
                win32::frame,
            ) {
                if open_handoff && t >= 1. {
                    self.open_landed = Some(s.epoch);
                }
                let scene_moved = update_scene_moved(&mut self.scene_moved, s.epoch, false);
                return (0, 0, scene_moved);
            }
            let frame_moved = s.force_place
                || any_on_screen_target_moved(
                    park,
                    !scratch.cover_placements.is_empty(),
                    &scratch.placements,
                    win32::frame,
                );
            let scene_moved = update_scene_moved(&mut self.scene_moved, s.epoch, frame_moved);
            // An async landing for this epoch is already in flight (open/close, resize, fullscreen, drag reflow).
            // Re-rendering the same scene while waiting (overlay-only updates or the landing wait loop) must not
            // issue synchronous duplicate placements: that repeated identical `PLACE` lines every frame and made
            // slow Explorer window resizes feel laggy. `poll_background_work` handles arrival, composition and
            // the bounded timeout rescue.
            if landing_in_flight_for_epoch(self.open_landing.as_ref().map(|ol| ol.epoch), s.epoch) {
                return (0, 0, scene_moved);
            }
            let mut retries = 0u32;
            let mut place_ok = false;
            scratch.rejected.clear();
            while s.epoch == EPOCH.load(std::sync::atomic::Ordering::Acquire) {
                if s.diagnostics && retries == 0 {
                    for &(id, want) in &scratch.placements {
                        if let Some(got) = win32::frame(id)
                            && got != want
                        {
                            diag::trace(format!(
                                "PLACE {id} {:?} -> {:?}",
                                (got.x, got.y, got.w, got.h),
                                (want.x, want.y, want.w, want.h)
                            ));
                        }
                    }
                }
                let placed_at = Instant::now();
                // Parking never waits for the app. The last on-screen move of an open/close animation is
                // asynchronous too: its thumbnail remains above it until `open_landed` confirms arrival.
                let mut placed_async_landing = false;
                let moved_landing: Vec<(isize, Rect, Rect)> = if handoff_action(s.action) && t >= 1.
                {
                    open_landing_items(s.action, t, &scratch.landing, &scratch.async_landing)
                        .into_iter()
                        .flatten()
                        .filter_map(|(id, rect)| {
                            let origin = self.origins.get(&id).copied().unwrap_or(rect);
                            let post_live = self.handoff_ids.contains(&id);
                            (post_live
                                || needs_open_landing(
                                    id,
                                    origin,
                                    rect,
                                    &scratch.async_landing,
                                    win32::frame(id),
                                    sync_sprite_landings.contains(&(id, rect)),
                                ))
                            .then_some((id, origin, rect))
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                let animated_open_landing = !moved_landing.is_empty();
                if animated_open_landing
                    && self.open_landed != Some(s.epoch)
                    && self
                        .open_landing
                        .as_ref()
                        .is_none_or(|ol| ol.epoch != s.epoch)
                {
                    let to_place: Vec<Placement> = moved_landing
                        .iter()
                        .map(|&(id, _, want)| (id, want))
                        .collect();
                    place_async_for_epoch(s.epoch, &to_place);
                    self.open_landing = Some(OpenLanding {
                        epoch: s.epoch,
                        started: Instant::now(),
                        items: moved_landing,
                        stable: HashMap::new(),
                        arrived_frame: None,
                        last_rescue: None,
                    });
                    placed_async_landing = true;
                } else if open_handoff
                    && t >= 1.
                    && !animated_open_landing
                    && self
                        .open_landing
                        .as_ref()
                        .is_none_or(|ol| ol.epoch != s.epoch)
                {
                    self.open_landed = Some(s.epoch);
                }
                // A keyboard scroll's first frame only draws the stand-ins (over the windows, still in place). The
                // windows are parked from the next frame on, after this frame's DwmFlush: parking in the same frame
                // let DWM compose the moving windows a composition before the overlay commit, with nothing covering
                // them (#129).
                let defer_park = !s.live
                    && s.duration > 0
                    && t < 1.
                    && self.frame_of_scene == 0
                    && !crate::fault::is(crate::fault::Fault::NoParkWait);
                let async_retry = Duration::from_millis(120);
                if retries == 0 && defer_park {
                    // Newborn appearing sprites (open, restore) park immediately on frame 0 so the
                    // real window never flashes on screen; already-settled windows (moving neighbours
                    // and FullscreenEnter/Exit) defer parking/resizing until after frame 0's DwmFlush
                    // so DWM never composes them away before the opaque overlay covers them (#129, #71).
                    let immediate: Vec<Placement> = scratch
                        .parking
                        .iter()
                        .copied()
                        .filter(|&(id, _)| should_park_immediately_on_frame_0(id, &s.sprites))
                        .collect();
                    let to_send = filter_unsent_async_placements(
                        &mut self.async_park_sent,
                        s.epoch,
                        &immediate,
                        placed_at,
                        async_retry,
                    );
                    if !to_send.is_empty() {
                        place_async_for_epoch(s.epoch, &to_send);
                    }
                    if !placed_async_landing && !scratch.async_landing.is_empty() {
                        let to_send = filter_unsent_async_placements(
                            &mut self.async_park_sent,
                            s.epoch,
                            &scratch.async_landing,
                            placed_at,
                            async_retry,
                        );
                        if !to_send.is_empty() {
                            place_async_for_epoch(s.epoch, &to_send);
                        }
                    }
                } else if retries == 0 {
                    if crate::fault::is(crate::fault::Fault::NoParkWait)
                        && !scratch.parking.is_empty()
                    {
                        // Injected fault `no_park_wait` (test mode only): the parked windows leave 40 ms late, so
                        // the scroll's gaps open over them every time (the #123 bug, made deterministic).
                        let late = scratch.parking.clone();
                        let epoch = s.epoch;
                        std::thread::spawn(move || {
                            std::thread::sleep(Duration::from_millis(40));
                            place_async_for_epoch(epoch, &late);
                        });
                    } else if !scratch.parking.is_empty() {
                        let to_send = filter_unsent_async_placements(
                            &mut self.async_park_sent,
                            s.epoch,
                            &scratch.parking,
                            placed_at,
                            async_retry,
                        );
                        if !to_send.is_empty() {
                            place_async_for_epoch(s.epoch, &to_send);
                        }
                    }
                    if !placed_async_landing && !scratch.async_landing.is_empty() {
                        let to_send = filter_unsent_async_placements(
                            &mut self.async_park_sent,
                            s.epoch,
                            &scratch.async_landing,
                            placed_at,
                            async_retry,
                        );
                        if !to_send.is_empty() {
                            place_async_for_epoch(s.epoch, &to_send);
                        }
                    }
                }
                let result =
                    if scratch.landing.is_empty() || (animated_open_landing && retries == 0) {
                        Ok(())
                    } else if retries == 0 {
                        // Constraint/rejection handling remains synchronous, as does final placement for
                        // every non-open/close action. Coalesce identical retries while a slow app has not yet
                        // applied the previous move; a changed target or a later retry is always sent.
                        let to_place = self.placement_throttle.filter(
                            &scratch.landing,
                            Instant::now(),
                            PLACEMENT_RETRY,
                        );
                        if to_place.is_empty() {
                            Ok(())
                        } else {
                            win32::place(&to_place)
                        }
                    } else {
                        win32::place(&scratch.landing)
                    };
                if placed_at.elapsed().as_millis() >= 100 {
                    diag::trace(format!(
                        "SLOW render place: {} ms",
                        placed_at.elapsed().as_millis()
                    ))
                }
                scratch.rejected.clear();
                if t >= 1. && !open_handoff && !self.open_timed_out && result.is_ok() {
                    for &(id, want) in &scratch.placements {
                        if want.x != park
                            && !self.cover_timed_out_ids.contains(&id)
                            && let Some(got) = win32::frame(id)
                            && (got.w > want.w + 1 || got.h > want.h + 1)
                        {
                            scratch.rejected.push((id, got))
                        }
                    }
                }
                if result.is_ok() && scratch.rejected.is_empty() {
                    place_ok = true;
                    break;
                }
                let e = result
                    .as_ref()
                    .err()
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "application constrained placement".into());
                if retries == 2 {
                    eprintln!("DeferWindowPos: {e} at {}:{}", file!(), line!());
                    if let Some(err) = result.as_ref().err() {
                        win32::record_place_error(
                            scratch.landing.first().map(|p| p.0),
                            err.as_ref(),
                            "synchronous placement failed after 3 attempts (DeferWindowPos)",
                        );
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(2 << retries));
                retries += 1
            }
            if !scratch.rejected.is_empty() {
                win32::emit(win32::Event::Rejected(s.epoch, scratch.rejected.clone()));
            }
            if place_ok
                && (!scratch.placements.is_empty()
                    || !scratch.cover_placements.is_empty()
                    || t >= 1.)
            {
                crate::perf::mark_first_place_done();
            }
            if place_ok
                && !self.gesture_recorded
                && let Some(in_qpc) = s.input_qpc_us
            {
                self.gesture_recorded = true;
                crate::perf::record_duration_from(
                    crate::perf::SpanKind::GestureToPlace,
                    in_qpc,
                    s.epoch,
                );
            }
            let waiting_open_landing = self
                .open_landing
                .as_ref()
                .is_some_and(|ol| ol.epoch == s.epoch);
            if place_ok
                && t >= 1.
                && !waiting_open_landing
                && !any_cover_active
                && scratch.rejected.is_empty()
                && self.parked_checked_epoch != s.epoch
                && !scratch.settled_tiles.is_empty()
            {
                self.parked_checked_epoch = s.epoch;
                scratch.actuals.clear();
                for st in &scratch.settled_tiles {
                    if s.tiles.iter().any(|tile| {
                        tile.id == st.id
                            && GetPropW(tile.id as _, self.tag.as_ptr()) as usize == tile.cookie
                            && IsIconic(tile.id as _) == 0
                    }) && let Some(r) = win32::frame(st.id)
                    {
                        scratch.actuals.push((st.id, r));
                    }
                }
                let violations =
                    planor::check_settled_parked(&scratch.settled_tiles, &scratch.actuals, park);
                for v in violations {
                    crate::perf::record_instant("INVARIANT", "invariant", v.trace_line());
                    if s.diagnostics {
                        diag::trace(v.trace_line());
                    }
                    if std::env::var_os("PLANOR_NO_INVARIANT_PANIC").is_none() {
                        debug_assert!(false, "{}", v.trace_line());
                    }
                }
            }
            (retries, start.elapsed().as_micros() as u64, scene_moved)
        }
    }

    unsafe fn post_present(&mut self, s: Scene, info: &PresentInfo) {
        let &PresentInfo {
            t,
            park,
            any_cover_active,
            open_handoff,
            time,
            render_start,
            retries,
            placement_us,
            did_place,
        } = info;
        unsafe {
            std::mem::swap(&mut self.current, &mut self.scratch.next);
            let flush_us = {
                let _fspan = crate::perf::SpanGuard::new(crate::perf::SpanKind::RenderDwmFlush);
                let f = Instant::now();
                DwmFlush();
                f.elapsed().as_micros() as u64
            };
            let (dwm_frame, dwm_refresh, dwm_compose_qpc_us, dwm_missed, dwm_dropped) =
                win32::dwm_frame_counters().unwrap_or_default();
            if s.diagnostics && s.duration > 0 && !s.live && t < 1. && dwm_frame > 0 {
                let interval_us = self.last.elapsed().as_micros() as f64;
                if let Some((prev_epoch, prev_dwm)) = self.last_dwm_frame
                    && prev_epoch == s.epoch
                    && dwm_frame > prev_dwm + 1
                    && interval_us >= self.live_refresh_us * 1.5
                {
                    let skipped = dwm_frame - prev_dwm - 1;
                    crate::flagger::emit_runtime_flag(
                        "dwm_frame_skip",
                        "warning",
                        "animation",
                        s.epoch as i64,
                        None,
                        None,
                        None,
                        format!(
                            "DWM skipped {skipped} composition(s) mid-animation on seq={} frame={} (action={}, dwm {} -> {})",
                            s.epoch, self.frame_of_scene, s.action, prev_dwm, dwm_frame
                        ),
                    );
                }
                self.last_dwm_frame = Some((s.epoch, dwm_frame));
            } else if t >= 1. || s.duration == 0 {
                self.last_dwm_frame = None;
            }
            if crate::obs::frames_active() {
                crate::obs::emit(crate::obs::Record::Frame(crate::obs::FrameRecord {
                    t: crate::perf::qpc_us(),
                    frame: crate::obs::frame_id(),
                    scene_epoch: s.epoch,
                    start: self.obs_frame_start,
                    flushed: crate::perf::qpc_us(),
                    dwm_frame,
                    dwm_refresh,
                    dwm_compose_qpc_us,
                    dwm_missed,
                    dwm_dropped,
                    placed: self
                        .scratch
                        .placements
                        .iter()
                        .chain(self.scratch.cover_placements.iter())
                        .map(|&(id, r)| (id, r.x, r.y, r.w, r.h))
                        .collect(),
                    holes: s.holes.iter().map(|r| (r.x, r.y, r.w, r.h)).collect(),
                    proxies: self
                        .scratch
                        .proxies
                        .iter()
                        .map(|&(id, d, src, kind)| (id, d.x, d.y, d.w, d.h, src.x, src.y, kind))
                        .collect(),
                    holes_age_us: s.holes_age_us,
                    retries,
                    borders: self.scratch.obs_borders.clone(),
                }));
            }
            if s.diagnostics {
                win32::emit(win32::Event::Frame(diag::Frame {
                    input_to_present_us: s.input.map(|v| v.elapsed().as_micros() as u64),
                    interval_us: self.last.elapsed().as_micros() as _,
                    render_us: time.elapsed().as_micros() as _,
                    placement_us,
                    thumbnail_us: render_start.elapsed().as_micros() as _,
                    build_us: render_start.saturating_duration_since(time).as_micros() as _,
                    flush_us,
                    retries,
                }));
            }
            // Animation smoothness: the interval between two presented frames of the same animated scene. A
            // frame later than 1.5 refresh periods is a visible hitch.
            if s.duration > 0 && self.frame_of_scene > 0 && !self.anim_done {
                crate::perf::record_frame_with_refresh(
                    s.action,
                    self.last.elapsed().as_micros() as u64,
                    self.live_refresh_us,
                );
            }
            if t >= 1. {
                self.anim_done = true;
            }
            if s.live && self.frame_of_scene == 0 {
                // Under the fingers every scene is one frame: the gap between their presents is the smoothness.
                let cutoff =
                    Duration::from_millis(planor::pacing::live_gap_cutoff_ms(self.live_refresh_us));
                if let Some(prev) = self.last_live_present.filter(|p| p.elapsed() < cutoff) {
                    crate::perf::record_frame_with_refresh(
                        "live",
                        prev.elapsed().as_micros() as u64,
                        self.live_refresh_us,
                    );
                }
                self.last_live_present = Some(Instant::now());
            }
            self.frame_of_scene += 1;
            self.last_presented_t = t;
            self.last = Instant::now();
            let waiting_open_landing = self
                .open_landing
                .as_ref()
                .is_some_and(|ol| ol.epoch == s.epoch);
            if t >= 1. && !waiting_open_landing && !open_handoff && !any_cover_active {
                self.settled = self.timestamp()
                    + planor::pacing::settled_capture_delay_100ns(self.live_refresh_us);
                let current_epoch = s.epoch == EPOCH.load(std::sync::atomic::Ordering::Acquire);
                if current_epoch && did_place {
                    self.scratch.verify_items.clear();
                    for &(id, rect) in &self.scratch.placements {
                        if rect.x != park {
                            self.scratch.verify_items.push((id, rect));
                        }
                    }
                    self.scratch
                        .verify_items
                        .extend_from_slice(&self.scratch.cover_placements);
                    self.verify = Some(VerifyState {
                        epoch: s.epoch,
                        at: Instant::now() + Duration::from_millis(VERIFY_POLL_MS[0]),
                        started: Instant::now(),
                        poll: 0,
                        items: std::mem::take(&mut self.scratch.verify_items),
                        fullscreen: s
                            .tiles
                            .iter()
                            .filter(|t| t.fullscreen)
                            .map(|t| (t.id, t.rect))
                            .collect(),
                        prev_frames: HashMap::new(),
                    });
                }
                // Keep the settled scene so future `Message::OverlayUpdate` patches can repaint
                // holes and border colours immediately without bumping epoch or placing windows.
                self.last_settled_scene = Some(s);
                self.scene = None;
            } else {
                self.scene = Some(s);
            }
        }
    }
}

impl RenderState {
    /// Patch holes, colours, cue and the carried window's border into the live scene (or the settled one, which
    /// is re-armed to paint it). A stale epoch is ignored.
    #[allow(clippy::too_many_arguments)]
    fn apply_overlay(
        &mut self,
        seq: u64,
        holes: std::sync::Arc<[Rect]>,
        colors: &[(isize, Option<u32>)],
        cue: Option<crate::cue::GestureCue>,
        drag_border: Option<(Rect, u32)>,
        slot_bar: Option<crate::cue::SlotBar>,
        shadow_preview: Vec<ShadowTile>,
    ) {
        if seq != EPOCH.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        if let Some(active) = self.scene.as_mut().filter(|s| s.epoch == seq) {
            active.drag_border = drag_border;
            apply_overlay_update(active, holes, colors, cue, slot_bar, shadow_preview);
        } else if let Some(mut settled) = self.last_settled_scene.take().filter(|s| s.epoch == seq)
        {
            settled.drag_border = drag_border;
            apply_overlay_update(&mut settled, holes, colors, cue, slot_bar, shadow_preview);
            self.scene = Some(overlay_patched_settled_scene(settled));
        }
    }
}
/// Compositions after a landing's windows reached their rects before its stand-ins are dropped (#121).
const LANDING_COMPOSITIONS: u64 = 2;
pub static EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub fn start() -> crossbeam_channel::Sender<Message> {
    let (tx, rx) = crossbeam_channel::unbounded();
    std::thread::spawn(move || unsafe {
        crate::perf::register_thread("render");
        let _ = windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
        );
        // The GPU devices are built once (~200 ms) on this thread; doing it now overlaps with the daemon's
        // first window scan instead of delaying the first overlay host.
        let _ = shared_devices();
        // Start the capture-source reaper before the first scene so a Source drop never spawns threads
        // inside a profiled render span.
        let _ = capture_reaper();
        let (source_tx, source_jobs) = crossbeam_channel::unbounded::<SourceJob>();
        let (source_done_tx, source_done) = crossbeam_channel::unbounded::<SourceDone>();
        std::thread::Builder::new()
            .name("Planor.Capture".into())
            .spawn(move || {
                let _ = windows::Win32::System::Com::CoInitializeEx(
                    None,
                    windows::Win32::System::Com::COINIT_MULTITHREADED,
                );
                for (mon, generation, key, device) in source_jobs {
                    let t = Instant::now();
                    let made = SourceCore::new(key.0, &device.0).map_err(|e| e.to_string());
                    let delivery =
                        SourceDelivery::new(mon, generation, key, made, t.elapsed().as_millis());
                    if let Err(crossbeam_channel::SendError(delivery)) =
                        source_done_tx.send(delivery)
                    {
                        // Receiver gone (render exited): dropping the unclaimed delivery retires
                        // any WGC core through CAPTURE_REAPER, never on this thread.
                        drop(delivery);
                        break;
                    }
                }
            })
            .ok();
        let mut state = RenderState::new(source_tx, source_done);
        let mut hi_res: Option<win32::HighResTimer> = None;
        // When the live stand-ins were last polled: the next poll is one refresh period after it, so the
        // present + DWM flush of a live redraw counts toward the period instead of adding a second one.
        let mut live_polled = Instant::now();
        // A message read ahead while coalescing overlay updates; handled first on the next turn.
        let mut pending: Option<Message> = None;
        loop {
            crate::perf::heartbeat_render();
            state.poll_background_work();
            // 1 ms scheduler resolution while an animated scene is in flight: placement retries sleep
            // 2-8 ms, which the default ~15.6 ms granularity would round up into visible hitches. Held for
            // the whole live gesture too (fingers resting between scenes): every live redraw sets `scene`,
            // so keying it on `scene` alone toggled timeBeginPeriod/timeEndPeriod at the refresh rate and
            // left the sub-period `recv_timeout` below at the coarse default granularity (#108 review M2).
            if state.scene.is_some() || state.last_settled_scene.as_ref().is_some_and(|s| s.live) {
                if hi_res.is_none() {
                    hi_res = Some(win32::HighResTimer::acquire());
                }
            } else {
                hi_res = None;
            }
            let timeout = if state.scene.is_some() {
                Duration::ZERO
            } else if state.last_settled_scene.as_ref().is_some_and(|s| {
                s.live || s.cue.is_some() || s.slot_bar.is_some() || !s.shadow_preview.is_empty()
            }) {
                // Live stand-ins or animated SVG cues at display refresh cadence without driving layout.
                Duration::from_micros(state.live_refresh_us.clamp(4_000., 33_000.) as u64)
                    .saturating_sub(live_polled.elapsed())
            } else if state.has_active_sources() || state.verify.is_some() {
                Duration::from_millis(33)
            } else if state.needs_surface_recovery() {
                Duration::from_millis(250)
            } else {
                Duration::from_millis(50)
            };
            let received = match pending.take() {
                Some(m) => Ok(m),
                None => rx.recv_timeout(timeout),
            };
            match received {
                Ok(Message::Stop(ack)) => {
                    win32::set_peeks(Vec::new());
                    state.last_peeks = None;
                    state.hosts.clear();
                    let _ = ack.send(());
                    break;
                }
                Ok(Message::Warm(monitors)) => {
                    warm_hosts(monitors, &mut state.hosts, &mut state.next_host_gen);
                    continue;
                }
                Ok(Message::Clear(ack)) => {
                    state.clear_state();
                    let _ = ack.send(());
                    continue;
                }
                Ok(Message::OverlayUpdate {
                    seq,
                    holes,
                    colors,
                    cue,
                    drag_border,
                    slot_bar,
                    shadow_preview,
                    ..
                }) => {
                    state.apply_overlay(
                        seq,
                        holes,
                        &colors,
                        cue,
                        drag_border,
                        slot_bar,
                        shadow_preview,
                    );
                    // Every update paints a full frame (a DWM flush each), and they arrive faster than that: queued
                    // ones are folded into the newest so the border/cue never trails the window by a growing backlog.
                    while let Ok(next) = rx.try_recv() {
                        match next {
                            Message::OverlayUpdate {
                                seq,
                                holes,
                                colors,
                                cue,
                                drag_border,
                                slot_bar,
                                shadow_preview,
                                ..
                            } => state.apply_overlay(
                                seq,
                                holes,
                                &colors,
                                cue,
                                drag_border,
                                slot_bar,
                                shadow_preview,
                            ),
                            other => {
                                pending = Some(other);
                                break;
                            }
                        }
                    }
                }
                Ok(Message::Scene(mut s)) => {
                    // Drain any newer queued scenes so a burst of input/events skips stale frames
                    // instead of paying setup work for a scene that has already been superseded.
                    let mut stop = false;
                    let mut cleared = false;
                    while let Ok(next_msg) = rx.try_recv() {
                        match next_msg {
                            Message::Scene(mut newer) => {
                                if s.duration > 0 && !s.live && newer.duration > 0 && !newer.live {
                                    let next_tile_ids =
                                        newer.tiles.iter().map(|tile| tile.id).collect();
                                    carry_vanishing_sprites(
                                        &s.sprites,
                                        &mut newer.sprites,
                                        &next_tile_ids,
                                        0.,
                                    );
                                }
                                s = newer;
                            }
                            Message::OverlayUpdate {
                                seq,
                                holes,
                                colors,
                                cue,
                                drag_border,
                                slot_bar,
                                shadow_preview,
                                ..
                            } => {
                                if s.epoch == seq {
                                    s.drag_border = drag_border;
                                    apply_overlay_update(
                                        &mut s,
                                        holes,
                                        &colors,
                                        cue,
                                        slot_bar,
                                        shadow_preview,
                                    );
                                }
                            }
                            Message::Warm(monitors) => {
                                warm_hosts(monitors, &mut state.hosts, &mut state.next_host_gen)
                            }
                            Message::Clear(ack) => {
                                state.clear_state();
                                let _ = ack.send(());
                                cleared = true;
                                break;
                            }
                            Message::Stop(ack) => {
                                win32::set_peeks(Vec::new());
                                state.last_peeks = None;
                                state.hosts.clear();
                                let _ = ack.send(());
                                stop = true;
                                break;
                            }
                        }
                    }
                    if stop {
                        break;
                    }
                    if cleared {
                        continue;
                    }
                    state.prepare_scene(s);
                }
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                _ => (),
            }
            let Some(s) = state.scene.take() else {
                state.check_device_health();
                state.try_recover_surfaces();
                // Fingers resting mid-swipe: the parked windows' stand-ins must keep playing. Redraw
                // only when one of them actually delivered a new frame (a static window costs nothing).
                let live = state.last_settled_scene.as_ref().is_some_and(|s| s.live);
                let has_cue = state.last_settled_scene.as_ref().is_some_and(|s| {
                    s.cue.is_some() || s.slot_bar.is_some() || !s.shadow_preview.is_empty()
                });
                let period =
                    Duration::from_micros(state.live_refresh_us.clamp(4_000., 33_000.) as u64);
                // Woken early by a message: wait for the period instead of polling again.
                let due = (live || has_cue)
                    && live_polled.elapsed() + Duration::from_micros(500) >= period;
                if due {
                    live_polled = Instant::now();
                }
                if due && ((live && state.refresh_live_pictures()) || has_cue) {
                    state.scene = state.last_settled_scene.take().map(live_redraw_scene);
                    continue;
                }
                state.update_idle_sources();
                continue;
            };
            if s.epoch != EPOCH.load(std::sync::atomic::Ordering::Acquire) {
                // The newer scene may not yet be queued after its epoch was published. Keep the
                // last drawn sprites for its handoff, but never draw or place the stale scene.
                state.scene = Some(s);
                continue;
            }
            if state.refresh_checked.elapsed() >= Duration::from_millis(100) {
                state.refresh_checked = Instant::now();
                state.live_refresh_us = planor::pacing::live_refresh_us(
                    win32::dwm_refresh_period_us(),
                    win32::max_monitor_refresh_hz(),
                );
            }
            // Injected fault `stall` (test mode only): every 30th animation frame is 40 ms late.
            if crate::fault::is(crate::fault::Fault::Stall) && crate::obs::frame_id() % 30 == 29 {
                std::thread::sleep(Duration::from_millis(40));
            }
            let time = Instant::now();
            crate::obs::next_frame();
            state.obs_frame_start = crate::perf::qpc_us();
            let park = s.monitors.iter().map(|m| m.2.x + m.2.w).max().unwrap_or(0) + 1024;
            // A keyboard scroll opens gaps between its stand-ins from the second frame on. A window parked in the
            // first frame (asynchronously) may still be on screen then and show through the gap for a composition
            // (#123). Hold the animation at t = 0 (no gaps yet) until every parked window has left, at most 100 ms.
            let fullscreen_pending = state.fullscreen_snapshots_pending(&s);
            let wait_for_fullscreen_snapshot = !fullscreen_pending.is_empty()
                && state.scene_started.elapsed()
                    < Duration::from_millis(FULLSCREEN_SNAPSHOT_WAIT_MS);
            if !fullscreen_pending.is_empty() && !wait_for_fullscreen_snapshot {
                state
                    .fullscreen_snapshot_skipped
                    .extend(fullscreen_pending.iter().copied());
            }
            let open_staging = !s.live
                && s.duration > 0
                && state.scene_started.elapsed() < Duration::from_millis(280)
                && s.sprites.iter().any(|sp| {
                    matches!(sp.effect, planor::anim::Effect::Open)
                        && !matches!(state.open_stage.get(&sp.id), Some(OpenStage::Ready))
                });
            if open_staging || wait_for_fullscreen_snapshot {
                state.begin = Instant::now();
                state.park_wait_started = state.begin;
            } else if !s.live && s.duration > 0 && state.frame_of_scene > 0 && !state.park_clear {
                let waiting = !crate::fault::is(crate::fault::Fault::NoParkWait)
                    && state.scratch.parking.iter().any(|&(id, want)| {
                        park_blocks_motion(want, win32::frame(id), park, &s.monitors)
                    });
                if waiting && state.park_wait_started.elapsed() < Duration::from_millis(100) {
                    state.begin = Instant::now();
                } else {
                    if waiting {
                        diag::trace(
                            "SLOW park: scroll started before parked windows left (100 ms)",
                        );
                        crate::flagger::emit_runtime_flag(
                            "async_place_storm",
                            "warning",
                            "animation",
                            s.epoch as i64,
                            None,
                            None,
                            None,
                            "SLOW park: parked windows did not leave within 100 ms".into(),
                        );
                    }
                    state.park_clear = true;
                }
            }
            let t = if s.duration == 0 {
                1.
            } else {
                planor::motion(
                    state.begin.elapsed().as_secs_f64() * 1000. / s.duration as f64,
                    s.spring,
                )
            };
            let open_handoff =
                handoff_action(s.action) && t >= 1. && state.open_landed != Some(s.epoch);
            let any_cover_active = state.build_all_hosts(&s, t, park, open_handoff);
            let place_start = Instant::now();
            let (retries, placement_us, did_place) =
                state.apply_placements(&s, t, park, open_handoff, any_cover_active);
            state.post_present(
                s,
                &PresentInfo {
                    t,
                    park,
                    any_cover_active,
                    open_handoff,
                    time,
                    render_start: place_start,
                    retries,
                    placement_us,
                    did_place,
                },
            );
        }
    });
    tx
}

#[cfg(test)]
mod tests {
    use super::thumbnail_clear_of_holes;
    use super::{
        BLANK_PROBE_AXIS, async_place_jitter_ms, blank_probe_points, choose_proxy_backing,
        is_capture_stale, open_capture_usable, open_landing_items, parked_target_rect,
        partition_landing_placements, proxy_blit_rects, refresh_thumb_props_if_resized,
        rescue_retry_due, resolve_underneath_sprite_clip, should_draw_backing,
        snap_growing_tile_for_handoff, wgc_capture_insets,
    };
    use super::{holes_intersecting_rects, holes_needed_before_showing};
    use planor::Rect;
    use std::{
        collections::HashSet,
        time::{Duration, Instant},
    };

    #[test]
    fn failed_timeout_rescue_retries_after_backoff() {
        let last = Instant::now();
        assert!(!rescue_retry_due(
            Some(last),
            last + Duration::from_millis(149)
        ));
        assert!(rescue_retry_due(
            Some(last),
            last + Duration::from_millis(150)
        ));
        assert!(rescue_retry_due(None, last));
    }

    #[test]
    fn post_live_scroll_handoff_keeps_parked_stand_ins_until_the_settled_frame_lands() {
        use super::post_live_scroll_stand_in as h;
        assert_eq!(
            h(true, 0.0, false),
            (true, true),
            "settle animation start keeps park + proxy"
        );
        assert_eq!(
            h(true, 0.6, false),
            (true, true),
            "mid settle keeps park + proxy"
        );
        assert_eq!(
            h(true, 1.0, true),
            (false, true),
            "at t=1 the window may move on screen while the captured stand-in stays until composed"
        );
        assert_eq!(
            h(true, 1.0, false),
            (false, false),
            "after landing/compose the real window shows"
        );
        assert_eq!(
            h(false, 0.5, true),
            (false, false),
            "an ordinary tile is not held by live handoff"
        );
    }

    #[test]
    fn async_place_jitter_is_stable_and_within_test_window() {
        let items = [(
            17,
            Rect {
                x: 40,
                y: 80,
                w: 300,
                h: 200,
            },
        )];
        let first = async_place_jitter_ms(12, &items);
        assert!((20..=50).contains(&first));
        assert_eq!(first, async_place_jitter_ms(12, &items));
    }

    #[test]
    fn wgc_vs_dwm_origins_are_distinguished() {
        let frame = Rect {
            x: 0,
            y: 0,
            w: 1280,
            h: 1364,
        };
        let window = Rect {
            x: -8,
            y: 0,
            w: 1296,
            h: 1372,
        };
        let dwm_insets = (8, 0);

        // Normal WGC capture matches the visible frame -> origin is (0, 0), NOT (8, 0).
        assert_eq!(
            wgc_capture_insets((1280, 1364), frame, Some(window), dwm_insets),
            (0, 0)
        );
        // If WGC actually captured the full GetWindowRect with invisible borders -> use dwm_insets.
        assert_eq!(
            wgc_capture_insets((1296, 1372), frame, Some(window), dwm_insets),
            (8, 0)
        );
        // Without a window rect -> default to (0, 0).
        assert_eq!(
            wgc_capture_insets((1280, 1364), frame, None, dwm_insets),
            (0, 0)
        );

        // Verify blitting with WGC (0, 0) vs DWM (8, 0) produces exact unshifted rects.
        let clip = Rect {
            x: 0,
            y: 0,
            w: 1280,
            h: 1364,
        };
        let (wgc_src, wgc_dst) =
            proxy_blit_rects(frame, clip, (1280, 1364), (0, 0), (0, 0)).unwrap();
        let (dwm_src, dwm_dst) =
            proxy_blit_rects(frame, clip, (1296, 1372), (8, 0), (0, 0)).unwrap();
        assert_eq!(
            wgc_src,
            Rect {
                x: 0,
                y: 0,
                w: 1280,
                h: 1364
            }
        );
        assert_eq!(
            dwm_src,
            Rect {
                x: 8,
                y: 0,
                w: 1280,
                h: 1364
            }
        );
        assert_eq!(wgc_dst, dwm_dst);
    }

    /// #108 review M1: a window resized while its stand-in is live. WGC frames keep the pool's buffer size,
    /// so the frame texture still matches the picture; only `ContentSize` shows the change. The live path
    /// must resize the pool and keep the old picture instead of copying a cropped or banded one.
    #[test]
    fn live_frame_resizes_the_pool_instead_of_copying_when_content_size_changes() {
        use super::{LiveFrame, live_frame_action};
        // Unchanged window: copy in place.
        assert_eq!(
            live_frame_action((800, 600), (800, 600), (800, 600), (800, 600), true),
            LiveFrame::Copy
        );
        // Resized mid-gesture, larger or smaller: textures still equal, content differs -> resize, no copy.
        assert_eq!(
            live_frame_action((1000, 700), (800, 600), (800, 600), (800, 600), true),
            LiveFrame::Resize
        );
        assert_eq!(
            live_frame_action((640, 480), (800, 600), (800, 600), (800, 600), true),
            LiveFrame::Resize
        );
        // Minimised / zero-size content: nothing to copy, nothing to recreate.
        assert_eq!(
            live_frame_action((0, 0), (800, 600), (800, 600), (800, 600), true),
            LiveFrame::Skip
        );
        // After the pool resize, frames of the new size do not match the old picture: skip until the settled
        // path stores a picture of the new size (never copy mismatched textures).
        assert_eq!(
            live_frame_action((1000, 700), (1000, 700), (1000, 700), (800, 600), true),
            LiveFrame::Skip
        );
        // Format mismatch: skip.
        assert_eq!(
            live_frame_action((800, 600), (800, 600), (800, 600), (800, 600), false),
            LiveFrame::Skip
        );
    }

    #[test]
    fn choose_proxy_backing_requires_full_coverage_when_thumb_is_live() {
        // Repro of #38 (bundle 000812248): group widened from 1157 -> 2560; bottom peek is 28px tall.
        let tile = Rect {
            x: 0,
            y: 1364,
            w: 2560,
            h: 1364,
        };
        let clip = Rect {
            x: 0,
            y: 1364,
            w: 2560,
            h: 28,
        };

        // Partial capture (1157 < 2560) with live DWM thumbnail: must NOT draw backing or hide thumbnail.
        assert_eq!(
            choose_proxy_backing(
                tile,
                clip,
                (1157, 1364),
                (0, 0),
                (0, 0),
                true,
                false,
                false,
                true
            ),
            None,
            "partial WGC capture must keep live DWM thumbnail visible during motion"
        );
        // Same partial capture when DWM thumbnail failed (thumb_ok == false): allow partial fallback, 1:1 unscaled.
        let (src, dst) = choose_proxy_backing(
            tile,
            clip,
            (1157, 1364),
            (0, 0),
            (0, 0),
            false,
            false,
            false,
            false,
        )
        .expect("partial fallback allowed when thumb_ok == false");
        assert_eq!(
            src,
            Rect {
                x: 0,
                y: 0,
                w: 1157,
                h: 28
            }
        );
        assert_eq!(
            dst,
            Rect {
                x: 0,
                y: 1364,
                w: 1157,
                h: 28
            }
        );

        // Full-coverage capture (2560 >= 2560) during motion: allowed and 1:1.
        let (full_src, full_dst) = choose_proxy_backing(
            tile,
            clip,
            (2560, 1364),
            (0, 0),
            (0, 0),
            true,
            false,
            false,
            true,
        )
        .expect("full coverage during motion uses WGC backing");
        assert_eq!(
            full_src,
            Rect {
                x: 0,
                y: 0,
                w: 2560,
                h: 28
            }
        );
        assert_eq!(
            full_dst,
            Rect {
                x: 0,
                y: 1364,
                w: 2560,
                h: 28
            }
        );

        // Settled with live DWM thumbnail: never draw WGC backing over it.
        assert_eq!(
            choose_proxy_backing(
                tile,
                clip,
                (2560, 1364),
                (0, 0),
                (0, 0),
                false,
                false,
                false,
                true
            ),
            None
        );
    }

    #[test]
    fn proxy_blit_rects_keeps_top_and_bottom_peeks_unscaled_landscape_and_portrait() {
        // Repro of #18 (bundle 144350042): 3-window group widened 1277 -> 2560 on monitor at y=-1440.
        let host = (0, -1440);
        let top_tile = Rect {
            x: 0,
            y: -2748,
            w: 2560,
            h: 1336,
        };
        let top_clip = Rect {
            x: 0,
            y: -1440,
            w: 2560,
            h: 28,
        };
        let (top_src, top_dst) =
            proxy_blit_rects(top_tile, top_clip, (1293, 1344), (8, 0), host).unwrap();
        assert_eq!(top_src.w, top_dst.w);
        assert_eq!(top_src.h, top_dst.h);
        assert_eq!(top_dst.y, 0);
        assert_eq!(top_dst.h, 28);

        let bot_tile = Rect {
            x: 0,
            y: -76,
            w: 2560,
            h: 1336,
        };
        let bot_clip = Rect {
            x: 0,
            y: -76,
            w: 2560,
            h: 28,
        };
        let (bot_src, bot_dst) =
            proxy_blit_rects(bot_tile, bot_clip, (2576, 1344), (8, 0), host).unwrap();
        assert_eq!(
            bot_src,
            Rect {
                x: 8,
                y: 0,
                w: 2560,
                h: 28
            }
        );
        assert_eq!(
            bot_dst,
            Rect {
                x: 0,
                y: 1364,
                w: 2560,
                h: 28
            }
        );

        // Portrait monitor (-1440, 0, 1440, 2512): grouped peek on right edge (28px wide), negative host origin.
        let p_host = (-1440, 0);
        let p_tile = Rect {
            x: -28,
            y: 0,
            w: 1412,
            h: 1200,
        };
        let p_clip = Rect {
            x: -28,
            y: 0,
            w: 28,
            h: 1200,
        };
        let (p_src, p_dst) =
            proxy_blit_rects(p_tile, p_clip, (1428, 1208), (8, 0), p_host).unwrap();
        assert_eq!(p_src.w, p_dst.w);
        assert_eq!(p_src.h, p_dst.h);
        assert_eq!(
            p_dst,
            Rect {
                x: 1412,
                y: 0,
                w: 28,
                h: 1200
            }
        );
    }

    #[test]
    fn proxy_blit_rects_handles_negative_offsets_and_left_scrolled_windows() {
        // Repro of #55 (bundle 225940320): left window at x=-1455, w=1920, visible 0..465.
        let tile = Rect {
            x: -1455,
            y: 0,
            w: 1920,
            h: 1140,
        };
        let clip = Rect {
            x: 0,
            y: 0,
            w: 465,
            h: 1140,
        };
        let (src, dst) = proxy_blit_rects(tile, clip, (1936, 1148), (8, 0), (0, 0)).unwrap();
        assert_eq!(
            src,
            Rect {
                x: 1463,
                y: 0,
                w: 465,
                h: 1140
            }
        );
        assert_eq!(
            dst,
            Rect {
                x: 0,
                y: 0,
                w: 465,
                h: 1140
            }
        );

        // Negative sx (clip.x < tile.x) pads dst.x and clamps src.x to 0.
        let (neg_src, neg_dst) = proxy_blit_rects(
            Rect {
                x: 10,
                y: 0,
                w: 100,
                h: 100,
            },
            Rect {
                x: 0,
                y: 0,
                w: 50,
                h: 100,
            },
            (100, 100),
            (0, 0),
            (0, 0),
        )
        .unwrap();
        assert_eq!(
            neg_src,
            Rect {
                x: 0,
                y: 0,
                w: 40,
                h: 100
            }
        );
        assert_eq!(
            neg_dst,
            Rect {
                x: 10,
                y: 0,
                w: 40,
                h: 100
            }
        );

        // Stale narrower capture returns None so caller keeps live DWM thumbnail.
        assert_eq!(
            proxy_blit_rects(tile, clip, (957, 1140), (0, 0), (0, 0)),
            None
        );
    }

    #[test]
    fn idle_thumbnail_refresh_updates_props_when_source_grows_after_settling() {
        // Repro of #18 (144350042): parked peek 3016780 resized asynchronously 1277 -> 2560 after settle.
        let tile = Rect {
            x: 0,
            y: -76,
            w: 2560,
            h: 1336,
        };
        let clip = Rect {
            x: 0,
            y: -76,
            w: 2560,
            h: 28,
        };
        let host = (0, -1440);

        // Unchanged size -> no update needed.
        assert_eq!(
            refresh_thumb_props_if_resized(tile, clip, (1293, 1344), (1293, 1344), (8, 0), host),
            None
        );
        // Once the app finishes resizing to 2576x1344 -> thumbnail props expand to full 2560x28.
        let (src, dst) =
            refresh_thumb_props_if_resized(tile, clip, (1293, 1344), (2576, 1344), (8, 0), host)
                .expect("grown source must refresh thumbnail properties");
        assert_eq!(
            src,
            Rect {
                x: 8,
                y: 0,
                w: 2560,
                h: 28
            }
        );
        assert_eq!(
            dst,
            Rect {
                x: 0,
                y: 1364,
                w: 2560,
                h: 28
            }
        );
    }

    /// #110: a stand-in whose captured picture replaces the DWM thumbnail (motion, live stand-in, open handoff) must
    /// position the thumbnail hidden and show it only after the region holes, never visible-then-hidden in one pass;
    /// a settled peek shows its thumbnail right away. Exhaustive over the inputs, tied to `should_draw_backing`.
    #[test]
    fn thumbnail_show_is_deferred_exactly_when_the_picture_replaces_it() {
        for bits in 0..8u8 {
            let (moving, live, handoff) = (bits & 1 != 0, bits & 2 != 0, bits & 4 != 0);
            assert_eq!(
                defer_thumbnail_show(moving, live, handoff),
                moving || live || handoff,
                "moving={moving} live={live} handoff={handoff}"
            );
            assert_eq!(
                defer_thumbnail_show(moving, live, handoff),
                should_draw_backing(moving, live, handoff, true),
                "deferred exactly when a working thumbnail is still replaced by the picture"
            );
        }
        assert!(
            !defer_thumbnail_show(false, false, false),
            "a settled peek shows its thumbnail at once"
        );
    }

    /// #110 review R1/R2: before a thumbnail is positioned visible at `clip`, the region must already cut every
    /// frame hole the clip overlaps; holes cut earlier stay cut (removed only by the precise post-loop apply), and
    /// holes the clip misses are not cut, so a steady scroll past a PiP adds no region change.
    #[test]
    fn holes_are_cut_before_a_visible_thumbnail_overlapping_them_is_positioned() {
        let pip = Rect {
            x: 900,
            y: 600,
            w: 320,
            h: 180,
        };
        let hud = Rect {
            x: 10,
            y: 10,
            w: 50,
            h: 20,
        };
        let stale = Rect {
            x: 2000,
            y: 0,
            w: 10,
            h: 10,
        };
        let peek = Rect {
            x: 1000,
            y: 0,
            w: 920,
            h: 1140,
        };
        let far = Rect {
            x: 0,
            y: 200,
            w: 500,
            h: 300,
        };
        let holes = [hud, pip];
        // Scroll start / end: nothing cut yet, a visible thumbnail lands under the PiP -> cut the PiP first.
        let cut = holes_needed_before_showing(&[], &holes, peek).expect("PiP must be cut first");
        assert_eq!(cut, vec![pip]);
        let mut needed = Vec::new();
        holes_intersecting_rects(&holes, &[peek], &mut needed);
        assert!(
            needed.iter().all(|h| cut.contains(h)),
            "every overlapped hole is cut before showing"
        );
        // Already cut: no region change (steady scroll / settled frames cost nothing).
        assert_eq!(holes_needed_before_showing(&[pip], &holes, peek), None);
        // Clip misses every hole: nothing to cut, even though holes exist.
        assert_eq!(holes_needed_before_showing(&[], &holes, far), None);
        // Holes cut earlier (even ones no longer in the frame) stay cut until the precise post-loop apply.
        let cut = holes_needed_before_showing(&[stale], &holes, peek).expect("PiP must be added");
        assert_eq!(cut, vec![pip, stale]);
        let cut = holes_needed_before_showing(&[hud], &holes, peek).expect("PiP must be added");
        assert_eq!(
            cut,
            vec![hud, pip],
            "frame order kept so the post-loop apply can be a no-op"
        );
    }

    #[test]
    fn should_draw_backing_only_during_motion_or_thumb_failure() {
        assert!(!should_draw_backing(false, false, false, true));
        assert!(should_draw_backing(true, false, false, true));
        assert!(should_draw_backing(false, true, false, true));
        assert!(should_draw_backing(false, false, true, true));
        assert!(should_draw_backing(false, false, false, false));
    }

    /// A parked/clipped tile's DWM thumbnail must not be used where an unmanaged window's hole overlaps its clip:
    /// DWM does not clip the thumbnail to a partial overlay region (GitHub #169, live repro in `scn_overlay`).
    #[test]
    fn thumbnail_is_not_used_when_a_hole_overlaps_its_clip() {
        // The incident's geometry: the clipped left tile's thumbnail clip 0..1223 and the Settings window's hole.
        let left_clip = Rect {
            x: 0,
            y: 0,
            w: 1223,
            h: 1392,
        };
        let right_clip = Rect {
            x: 2512,
            y: 0,
            w: 48,
            h: 1392,
        };
        let settings = Rect {
            x: 858,
            y: 270,
            w: 1086,
            h: 753,
        };
        assert!(
            thumbnail_clear_of_holes(left_clip, &[]),
            "no holes: the thumbnail is used"
        );
        assert!(
            !thumbnail_clear_of_holes(left_clip, &[settings]),
            "a hole over the thumbnail's clip disables it"
        );
        assert!(
            thumbnail_clear_of_holes(right_clip, &[settings]),
            "a hole away from another clip leaves that thumbnail"
        );
        let peek_hole = Rect {
            x: 2530,
            y: 0,
            w: 10,
            h: 1392,
        };
        assert!(
            !thumbnail_clear_of_holes(right_clip, &[peek_hole]),
            "a hole at the edge of the clip disables the thumbnail too"
        );
    }

    #[test]
    fn blank_probe_points_cover_an_even_grid_inside_the_picture() {
        let (w, h) = (1920, 1140);
        let pts = blank_probe_points(w, h);
        assert_eq!(pts.len(), BLANK_PROBE_AXIS * BLANK_PROBE_AXIS);
        assert!(
            pts.iter()
                .all(|&(x, y)| (0..w).contains(&x) && (0..h).contains(&y))
        );
        let unique: HashSet<(i32, i32)> = pts.iter().copied().collect();
        assert_eq!(unique.len(), pts.len(), "probe points must be distinct");
        let min_x = pts.iter().map(|p| p.0).min().unwrap();
        let max_x = pts.iter().map(|p| p.0).max().unwrap();
        let min_y = pts.iter().map(|p| p.1).min().unwrap();
        let max_y = pts.iter().map(|p| p.1).max().unwrap();
        assert!(
            min_x <= w / 8 && max_x >= w * 7 / 8,
            "x should span the picture: {min_x}..{max_x}"
        );
        assert!(
            min_y <= h / 8 && max_y >= h * 7 / 8,
            "y should span the picture: {min_y}..{max_y}"
        );
        // A tiny picture clamps to its only pixel instead of producing out-of-range copies.
        assert_eq!(
            blank_probe_points(1, 1),
            vec![(0, 0); BLANK_PROBE_AXIS * BLANK_PROBE_AXIS]
        );
    }

    #[test]
    fn open_native_placeholder_covers_the_unpainted_frame_only_while_visible_and_bounded() {
        use planor::anim::Effect;
        let host = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1200,
        };
        let native = Rect {
            x: 133,
            y: 100,
            w: 1602,
            h: 1026,
        };
        let staged = Rect {
            x: 6,
            y: 0,
            w: 957,
            h: 1200,
        };
        // A starting app that does not pump yet: its real window is still on screen at its own
        // place and the open sprite has no usable picture. Cover it with the placeholder.
        assert_eq!(
            open_native_placeholder(Effect::Open, false, None, Some(native), host, 40),
            Some(native)
        );
        // The window parked off-screen (or is hidden): nothing to cover.
        let parked = Rect {
            x: 2944,
            y: 100,
            w: 1602,
            h: 1026,
        };
        assert_eq!(
            open_native_placeholder(Effect::Open, false, None, Some(parked), host, 40),
            None
        );
        assert_eq!(
            open_native_placeholder(Effect::Open, false, None, None, host, 40),
            None
        );
        // A usable picture (painted content) is drawn by the sprite itself.
        assert_eq!(
            open_native_placeholder(Effect::Open, true, None, Some(native), host, 40),
            None
        );
        // A window sitting on its staging rect already hides behind a covering stand-in.
        assert_eq!(
            open_native_placeholder(Effect::Open, false, Some(staged), Some(staged), host, 40),
            None
        );
        // Only a monitor-sized part of the frame is painted, never past the host.
        let spilling = Rect {
            x: 1700,
            y: 100,
            w: 600,
            h: 400,
        };
        assert_eq!(
            open_native_placeholder(Effect::Open, false, None, Some(spilling), host, 40),
            Some(Rect {
                x: 1700,
                y: 100,
                w: 220,
                h: 400
            })
        );
        // Other effects (close, minimize, restore, fullscreen) never get this placeholder.
        for effect in [
            Effect::Close,
            Effect::Minimize,
            Effect::Restore,
            Effect::FullscreenEnter,
            Effect::FullscreenExit,
        ] {
            assert_eq!(
                open_native_placeholder(effect, false, None, Some(native), host, 40),
                None,
                "{effect:?}"
            );
        }
        // Bounded lifetime: a hung app is not covered forever.
        assert!(
            open_native_placeholder(
                Effect::Open,
                false,
                None,
                Some(native),
                host,
                OPEN_NATIVE_PLACEHOLDER_MAX_MS - 1
            )
            .is_some()
        );
        assert_eq!(
            open_native_placeholder(
                Effect::Open,
                false,
                None,
                Some(native),
                host,
                OPEN_NATIVE_PLACEHOLDER_MAX_MS
            ),
            None
        );
    }

    #[test]
    fn a_blank_open_capture_is_only_shown_after_an_on_screen_paint_or_real_content() {
        // N-082 / incident 366: WGC first delivers a pure-black surface for a parked newborn
        // window. That picture must never be drawn while the window is unconfirmed.
        assert!(!open_capture_usable(false, true));
        // Real (non-black) content is enough even without staging (first window on an empty monitor).
        assert!(open_capture_usable(false, false));
        // A window confirmed painted on screen at full size is trusted either way.
        assert!(open_capture_usable(true, true));
        assert!(open_capture_usable(true, false));
    }

    #[test]
    fn a_wrong_size_nonblack_open_capture_does_not_confirm_paint_so_the_next_black_frame_is_probed()
    {
        use super::{AppearingFrame, validate_appearing_frame};
        // Frame 1: nonblack but wrong-size (pre-resize/iconic) -> rejected without confirming paint.
        let first = validate_appearing_frame(true, false, true);
        assert_eq!(first, AppearingFrame::WrongSize);
        let confirmed_after_first = matches!(
            first,
            AppearingFrame::Draw {
                confirm_paint: true
            }
        );
        assert!(
            !confirmed_after_first,
            "a wrong-size capture must not mark the window painted"
        );
        // Frame 2: the first full-size picture is pure black. Because frame 1 confirmed nothing,
        // the blank probe still runs and rejects it (it would bypass the probe if frame 1 had
        // set `open_painted`).
        let second = validate_appearing_frame(!confirmed_after_first, true, false);
        assert_eq!(second, AppearingFrame::Blank);
        // A nonblack full-size frame is drawn and confirms the paint.
        assert_eq!(
            validate_appearing_frame(true, false, false),
            AppearingFrame::Draw {
                confirm_paint: true
            }
        );
        // Once confirmed, a later full-size black frame is trusted (existing behaviour).
        assert_eq!(
            validate_appearing_frame(false, true, false),
            AppearingFrame::Draw {
                confirm_paint: false
            }
        );
    }

    #[test]
    fn stale_capture_decision_keeps_origin_bitmap_in_motion_and_drops_settled_mismatch() {
        // (a) Shrinking window in motion: stand-in `rs` keeps original 2560x1364 while OS window
        //     at `park` already shrunk to 1157x1364. Must KEEP the origin-size capture so the
        //     stand-in covers the whole clip without blanking out during the 180 ms animation.
        let shrunk_os = Some(Rect {
            x: 3584,
            y: 0,
            w: 1157,
            h: 1364,
        });
        assert!(
            !is_capture_stale((2560, 1364), (2560, 1364), shrunk_os, true),
            "origin-size bitmap must be kept during motion even after OS window shrunk"
        );
        let tile = Rect {
            x: 0,
            y: 0,
            w: 2560,
            h: 1364,
        };
        let clip = Rect {
            x: 0,
            y: 0,
            w: 2560,
            h: 1364,
        };
        assert_eq!(
            choose_proxy_backing(
                tile,
                clip,
                (2560, 1364),
                (0, 0),
                (0, 0),
                true,
                false,
                false,
                true
            ),
            Some((clip, clip)),
            "kept origin-size bitmap covers full clip during shrinking animation"
        );

        // (b) Growing tile: during motion `rs` is still 1157x1364 so 1157 bitmap matches `rs`;
        //     once settled (`in_motion == false`), 1157 bitmap vs 2560 OS frame is stale.
        let grown_os = Some(Rect {
            x: 3584,
            y: 0,
            w: 2560,
            h: 1364,
        });
        assert!(!is_capture_stale(
            (1157, 1364),
            (1157, 1364),
            grown_os,
            true
        ));
        assert!(is_capture_stale(
            (1157, 1364),
            (2560, 1364),
            grown_os,
            false
        ));

        // (c) Settled proxy / idle refresh with mismatched OS frame is stale and dropped.
        assert!(is_capture_stale(
            (1277, 1364),
            (1277, 1364),
            grown_os,
            false
        ));
        assert!(!is_capture_stale(
            (2560, 1364),
            (2560, 1364),
            grown_os,
            false
        ));
    }

    #[test]
    fn parked_target_rect_holds_constant_y_during_live_group_roll_and_restores_on_settle() {
        // Repro of #46 (bundle 001446456): rolling a 3-window group changed tile.rect.y every frame.
        let bound = Rect {
            x: 0,
            y: -1440,
            w: 2560,
            h: 1392,
        };
        let frame1 = Rect {
            x: 0,
            y: -301,
            w: 1277,
            h: 1336,
        };
        let frame2 = Rect {
            x: 0,
            y: -291,
            w: 1277,
            h: 1336,
        };
        let p1 = parked_target_rect(3584, frame1, bound, true);
        let p2 = parked_target_rect(3584, frame2, bound, true);
        assert_eq!(
            p1, p2,
            "parked target stays constant during live roll (no per-frame DeferWindowPos storm)"
        );
        assert_eq!(
            p1,
            Rect {
                x: 3584,
                y: -1440,
                w: 1277,
                h: 1336
            }
        );
        // At settle, parked target keeps bound.y as well (zero extra settle move, no mixed-DPI y drift).
        let settled = parked_target_rect(3584, frame2, bound, false);
        assert_eq!(
            settled,
            Rect {
                x: 3584,
                y: -1440,
                w: 1277,
                h: 1336
            }
        );
    }

    #[test]
    fn partition_landing_placements_routes_timed_out_covers_to_async() {
        // Repro of #44: a cross-monitor window whose placeholder cover timed out while handling
        // WM_DPICHANGED must be placed asynchronously rather than blocking synchronous EndDeferWindowPos.
        let park = 3584;
        let placements = vec![
            (
                10,
                Rect {
                    x: park,
                    y: -1440,
                    w: 1277,
                    h: 1392,
                },
            ), // parked
            (
                20,
                Rect {
                    x: -1412,
                    y: -1859,
                    w: 1412,
                    h: 2512,
                },
            ), // cover timed out (cross-DPI)
            (
                30,
                Rect {
                    x: 0,
                    y: -1440,
                    w: 1277,
                    h: 1392,
                },
            ), // normal on-screen landing
        ];
        let mut timed_out = HashSet::new();
        timed_out.insert(20);

        let (mut parking, mut sync_landing, mut async_landing) = (vec![], vec![], vec![]);
        partition_landing_placements(
            &placements,
            park,
            &timed_out,
            &mut parking,
            &mut sync_landing,
            &mut async_landing,
        );
        assert_eq!(parking, vec![placements[0]]);
        assert_eq!(async_landing, vec![placements[1]]);
        assert_eq!(sync_landing, vec![placements[2]]);
    }

    #[test]
    fn open_landing_items_includes_timed_out_async_cover_even_when_sync_landing_is_empty() {
        let newborn = (
            42,
            Rect {
                x: 0,
                y: 0,
                w: 960,
                h: 1140,
            },
        );
        let sibling = (
            43,
            Rect {
                x: 966,
                y: 0,
                w: 954,
                h: 1140,
            },
        );

        // Sole newborn whose cover timed out: sync_landing is empty, async_landing has newborn.
        assert_eq!(
            open_landing_items("open_close", 1.0, &[], &[newborn]),
            Some(vec![newborn]),
            "open_close handoff must still trigger when only async_landing is non-empty"
        );
        // Mixed sync + async landing: both are tracked together.
        assert_eq!(
            open_landing_items("open_close", 1.0, &[sibling], &[newborn]),
            Some(vec![sibling, newborn])
        );
        // Mid-animation, non-open/close, or both empty -> None.
        assert_eq!(open_landing_items("open_close", 0.5, &[], &[newborn]), None);
        assert_eq!(open_landing_items("idle", 1.0, &[], &[newborn]), None);
        assert_eq!(open_landing_items("open_close", 1.0, &[], &[]), None);
    }

    use super::*;

    #[test]
    fn device_lost_hr_and_recovery_backoff() {
        assert!(is_device_lost_hr(0x887A_0005u32 as i32)); // DXGI_ERROR_DEVICE_REMOVED
        assert!(is_device_lost_hr(0x887A_0006u32 as i32)); // DXGI_ERROR_DEVICE_HUNG
        assert!(is_device_lost_hr(0x887A_0007u32 as i32)); // DXGI_ERROR_DEVICE_RESET
        assert!(is_device_lost_hr(0x887A_0020u32 as i32)); // DXGI_ERROR_DRIVER_INTERNAL_ERROR
        assert!(is_device_lost_hr(0x8899_000Cu32 as i32)); // D2DERR_RECREATE_TARGET
        assert!(!is_device_lost_hr(0));
        assert!(!is_device_lost_hr(0x8000_4005u32 as i32)); // E_FAIL

        let mut rec = SurfaceRecovery::default();
        let t0 = Instant::now();
        assert!(rec.can_try(t0));
        assert!(rec.record_failure(t0), "first failure should log");
        assert!(!rec.can_try(t0 + Duration::from_millis(100)));
        assert!(rec.can_try(t0 + Duration::from_millis(250)));
        assert!(
            !rec.record_failure(t0 + Duration::from_millis(250)),
            "subsequent failures suppress log spam"
        );
        assert_eq!(SurfaceRecovery::retry_delay(3), Duration::from_millis(1000));
        assert_eq!(
            SurfaceRecovery::retry_delay(10),
            Duration::from_millis(2000)
        );
        rec.reset();
        assert_eq!(rec.attempts, 0);
        assert!(rec.can_try(t0));
        assert!(!rec.logged);
    }

    #[test]
    fn holes_intersecting_rects_only_flags_overlapping_thumbnails() {
        let holes = vec![
            Rect {
                x: 100,
                y: 100,
                w: 300,
                h: 300,
            },
            Rect {
                x: 1000,
                y: 100,
                w: 200,
                h: 200,
            },
        ];
        let mut out = Vec::new();
        // No thumbnails -> no SetWindowRgn holes needed (prevents DWM black flashes).
        holes_intersecting_rects(&holes, &[], &mut out);
        assert!(out.is_empty());

        // Thumbnail away from all holes -> still no SetWindowRgn holes.
        holes_intersecting_rects(
            &holes,
            &[Rect {
                x: 500,
                y: 500,
                w: 100,
                h: 100,
            }],
            &mut out,
        );
        assert!(out.is_empty());

        // Thumbnail overlapping only the second hole -> only that hole requires SetWindowRgn.
        holes_intersecting_rects(
            &holes,
            &[Rect {
                x: 1100,
                y: 150,
                w: 150,
                h: 150,
            }],
            &mut out,
        );
        assert_eq!(out, vec![holes[1]]);
    }

    #[test]
    fn closing_neighbour_growth_snaps_the_real_window_and_keeps_the_sprite_visible() {
        let bound = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1140,
        };
        let half = Rect {
            x: 0,
            y: 0,
            w: 957,
            h: 1140,
        };
        let right = Rect {
            x: 963,
            y: 0,
            w: 957,
            h: 1140,
        };
        let full = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1140,
        };
        // A remaining window that grows into the closed neighbour's space is snapped to its final
        // rect instead of animating behind a matte backdrop.
        assert!(snap_growing_tile_for_handoff(
            "open_close",
            false,
            half,
            full,
            bound
        ));
        assert!(snap_growing_tile_for_handoff(
            "minimize", false, right, full, bound
        ));
        assert!(!snap_growing_tile_for_handoff(
            "open_close",
            true,
            half,
            full,
            bound
        ));
        assert!(!snap_growing_tile_for_handoff(
            "open_close",
            false,
            full,
            full,
            bound
        ));
        assert!(!snap_growing_tile_for_handoff(
            "drag_reflow",
            false,
            half,
            full,
            bound
        ));
        assert!(!snap_growing_tile_for_handoff(
            "open_close",
            false,
            half,
            Rect {
                x: 2000,
                y: 0,
                w: 1200,
                h: 1140
            },
            bound
        ));
        // Win+W 2026-12-16 #6: a remaining window interrupted mid-open has an in-flight origin
        // that extends past the monitor edge; it still overlaps the full-width target and must snap.
        assert!(snap_growing_tile_for_handoff(
            "open_close",
            false,
            Rect {
                x: 1508,
                y: 0,
                w: 957,
                h: 1140
            },
            full,
            bound
        ));
        // Win+W 2026-12-16 #5 double close: the last remaining window can start scrolled off the
        // monitor (negative x) and still grow into the full work area; it must snap at once so
        // the closing sprites slide out over a filled screen, never a blank one.
        assert!(snap_growing_tile_for_handoff(
            "open_close",
            false,
            Rect {
                x: -963,
                y: 0,
                w: 957,
                h: 1140
            },
            full,
            bound
        ));
        // Once the neighbour covers the monitor, the closing sprite stays on top clipped to the
        // monitor, not to the neighbour's old edge (Win+W 2026-12-16 #5).
        assert_eq!(
            resolve_underneath_sprite_clip(bound, full, planor::anim::ClipSide::RightOf),
            Some((bound, true))
        );
        // A neighbour that has not covered the monitor keeps the ordinary underneath layer and moving
        // boundary (the clip uses the visual rect).
        assert_eq!(
            resolve_underneath_sprite_clip(
                bound,
                Rect {
                    x: 0,
                    y: 0,
                    w: 1400,
                    h: 1140
                },
                planor::anim::ClipSide::RightOf
            ),
            Some((
                Rect {
                    x: 1400,
                    y: 0,
                    w: 520,
                    h: 1140
                },
                false
            ))
        );
        assert_eq!(
            resolve_underneath_sprite_clip(bound, right, planor::anim::ClipSide::RightOf),
            None
        );
    }

    #[test]
    fn stand_in_rect_holds_origin_size_during_motion_and_open_handoff() {
        let origin = Rect {
            x: 0,
            y: 0,
            w: 1000,
            h: 1200,
        };
        let current = Rect {
            x: 50,
            y: 0,
            w: 2560,
            h: 1200,
        };
        // Mid-animation: keeps origin size at interpolated position.
        assert_eq!(
            stand_in_rect(origin, current, 0.5, false),
            Rect {
                x: 50,
                y: 0,
                w: 1000,
                h: 1200
            }
        );
        // At t=1.0 while open/close async handoff is still waiting for real window to arrive: keeps origin size.
        assert_eq!(
            stand_in_rect(origin, current, 1.0, true),
            Rect {
                x: 50,
                y: 0,
                w: 1000,
                h: 1200
            }
        );
        // Settled: adopts full target rect.
        assert_eq!(stand_in_rect(origin, current, 1.0, false), current);
    }

    #[test]
    fn draw_sig_detects_hole_changes() {
        let mut sig = DrawSig::default();
        let lines = vec![border_line(
            Rect {
                x: 0,
                y: 0,
                w: 900,
                h: 1000,
            },
            0x3B82F6,
            Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1040,
            },
            Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1080,
            },
        )];
        let holes_a = vec![Rect {
            x: 100,
            y: 100,
            w: 400,
            h: 400,
        }];
        let holes_b = vec![Rect {
            x: 150,
            y: 120,
            w: 400,
            h: 400,
        }];
        sig.set_from(None, &[], &lines, &holes_a, 2.0, 8.0, 1.0);
        assert!(sig.matches(None, &[], &lines, &holes_a, 2.0, 8.0, 1.0));
        assert!(!sig.matches(None, &[], &lines, &holes_b, 2.0, 8.0, 1.0));
    }

    #[test]
    fn multi_host_gpu_reset_only_recreates_once_per_generation() {
        // Production `plan_device_invalidation`: 2 hosts sharing device generation 1; host 0 hits
        // D2DERR_RECREATE_TARGET (where GetDeviceRemovedReason may still be OK).
        let mut shared_gen = Some(1u64);
        let mut host_gens = [Some(1u64), Some(1u64)];

        assert!(plan_device_invalidation(&mut shared_gen, &mut host_gens, 1));
        assert_eq!(shared_gen, None);
        assert_eq!(
            host_gens,
            [None, None],
            "all hosts on dead gen 1 must be invalidated together"
        );

        // Host 0 recreates on gen 2.
        shared_gen = Some(2);
        host_gens[0] = Some(2);

        // A second failure referencing dead gen 1 must NOT reset gen 2 or invalidate host 0.
        assert!(!plan_device_invalidation(
            &mut shared_gen,
            &mut host_gens,
            1
        ));
        assert_eq!(shared_gen, Some(2));
        assert_eq!(host_gens, [Some(2), None]);
    }

    #[test]
    fn want_visible_and_hide_recovery_behavior() {
        let mut sig = DrawSig::default();
        let mut want_visible = false;
        let mut valid = false;
        let mut rgn_holes = vec![Rect {
            x: 10,
            y: 10,
            w: 100,
            h: 100,
        }];
        let lines = vec![border_line(
            Rect {
                x: 0,
                y: 0,
                w: 900,
                h: 1000,
            },
            0x3B82F6,
            Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1040,
            },
            Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1080,
            },
        )];

        // Scene with pictures (settled peek/clipped proxy) updates `last_draw` even while keeping
        // `last_draw_valid == false`, so idle recovery restores the latest border.
        record_visible_frame_state(
            &mut sig,
            &mut want_visible,
            &mut valid,
            None,
            &[],
            &lines,
            &[],
            2.0,
            8.0,
            1.0,
            true,
            true,
        );
        assert!(want_visible);
        assert!(
            !valid,
            "frames with WGC backing pictures keep last_draw_valid=false"
        );
        assert!(should_draw_on_recovery(want_visible, &sig));
        assert!(sig.matches(None, &[], &lines, &[], 2.0, 8.0, 1.0));

        // Host hides (fullscreen or #48 unfocused) -> clears want_visible, DrawSig, and rgn_holes.
        clear_hidden_frame_state(&mut sig, &mut want_visible, &mut valid, &mut rgn_holes);
        assert!(!want_visible);
        assert!(!valid);
        assert!(rgn_holes.is_empty());
        assert!(!should_draw_on_recovery(want_visible, &sig));
    }

    #[test]
    fn capture_handles_drop_off_the_calling_thread_without_blocking() {
        use super::DropReaper;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        enum Retired {
            Blocking {
                started: crossbeam_channel::Sender<()>,
                release: crossbeam_channel::Receiver<()>,
            },
            Mark(Arc<AtomicUsize>),
        }
        impl Drop for Retired {
            fn drop(&mut self) {
                match self {
                    Retired::Blocking { started, release } => {
                        let _ = started.send(());
                        let _ = release.recv_timeout(Duration::from_secs(5));
                    }
                    Retired::Mark(n) => {
                        n.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
        let (started_tx, started_rx) = crossbeam_channel::unbounded();
        let (release_tx, release_rx) = crossbeam_channel::unbounded();
        let reaper = DropReaper::new(2, "Test.CaptureReap");
        let t = Instant::now();
        reaper.retire(Retired::Blocking {
            started: started_tx,
            release: release_rx,
        });
        assert!(
            t.elapsed() < Duration::from_millis(100),
            "retire must return without waiting for the drop"
        );
        started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("the first drop starts on a worker");
        // While worker 1 is wedged in its drop, worker 2 still releases other retired handles.
        let dropped = Arc::new(AtomicUsize::new(0));
        reaper.retire(Retired::Mark(Arc::clone(&dropped)));
        let deadline = Instant::now() + Duration::from_secs(1);
        while dropped.load(Ordering::Relaxed) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            dropped.load(Ordering::Relaxed),
            1,
            "a second worker must drop while the first is blocked"
        );
        // Releasing the wedged drop lets the queued handles drain normally.
        let _ = release_tx.send(());
        reaper.retire(Retired::Mark(Arc::clone(&dropped)));
        let deadline = Instant::now() + Duration::from_secs(1);
        while dropped.load(Ordering::Relaxed) < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            dropped.load(Ordering::Relaxed),
            2,
            "all retired drops complete"
        );
    }

    #[test]
    fn stale_capture_source_rejected_after_generation_bump() {
        let mut host_gen = 1u64;
        let mut next_host_gen = 2u64;
        let in_flight_job_gen = host_gen;
        assert!(accept_source_delivery(host_gen, in_flight_job_gen));

        // GPU invalidation bumps host generation via production helper.
        bump_host_generation(&mut host_gen, &mut next_host_gen);
        assert_eq!(host_gen, 2);
        assert_eq!(next_host_gen, 3);
        assert!(!accept_source_delivery(host_gen, in_flight_job_gen));
        assert!(accept_source_delivery(host_gen, host_gen));
    }

    #[test]
    fn create_ok_draw_fails_backoff_grows_and_suppresses_logs() {
        let mut rec = SurfaceRecovery::default();
        let t0 = Instant::now();

        // Attempt 1: Surface::new succeeds (does NOT reset rec), draw fails -> logs once, 250 ms.
        assert!(rec.can_try(t0));
        assert!(rec.record_failure(t0));
        assert_eq!(rec.attempts, 1);
        assert!(!rec.can_try(t0 + Duration::from_millis(200)));

        // Attempt 2 at +250 ms: create ok, draw fails again -> no duplicate log, 500 ms backoff.
        let t1 = t0 + Duration::from_millis(250);
        assert!(rec.can_try(t1));
        assert!(!rec.record_failure(t1));
        assert_eq!(rec.attempts, 2);
        assert!(!rec.can_try(t1 + Duration::from_millis(400)));

        // Attempt 3 at +500 ms: create ok, draw fails -> 1000 ms backoff.
        let t2 = t1 + Duration::from_millis(500);
        assert!(rec.can_try(t2));
        assert!(!rec.record_failure(t2));
        assert_eq!(rec.attempts, 3);
        assert!(!rec.can_try(t2 + Duration::from_millis(900)));

        // Attempt 4 at +1000 ms: create ok, draw fails -> 2000 ms cap.
        let t3 = t2 + Duration::from_millis(1000);
        assert!(rec.can_try(t3));
        assert!(!rec.record_failure(t3));
        assert_eq!(rec.attempts, 4);
        assert!(!rec.can_try(t3 + Duration::from_millis(1900)));
        assert!(rec.can_try(t3 + Duration::from_millis(2000)));

        // Only a full normal draw resets attempts and logged flag.
        rec.reset();
        assert_eq!(rec.attempts, 0);
        assert!(!rec.logged);
    }

    #[test]
    fn tile_stand_in_and_park_shrink_grow_and_portrait() {
        let bound = Rect {
            x: 0,
            y: 0,
            w: 2560,
            h: 1392,
        };

        // 1. Shrinking tile at x > 0 during open_handoff (1988 -> 1277 at x=1283):
        //    rs overflows bound (1283 + 1988 > 2560), but final_rect fits (1283 + 1277 == 2560).
        //    Must NOT be parked (lands on screen), while proxy stays true for the handoff stand-in.
        let origin = Rect {
            x: 0,
            y: 0,
            w: 1988,
            h: 1392,
        };
        let final_r = Rect {
            x: 1283,
            y: 0,
            w: 1277,
            h: 1392,
        };
        let (rs, draw_clip, park_window, proxy) = tile_stand_in_and_park(
            origin, final_r, final_r, bound, 1.0, true, false, false, false, false, false,
        );
        assert_eq!(
            rs,
            Rect {
                x: 1283,
                y: 0,
                w: 1988,
                h: 1392
            }
        );
        assert_eq!(
            draw_clip,
            Some(Rect {
                x: 1283,
                y: 0,
                w: 1277,
                h: 1392
            })
        );
        assert!(
            !park_window,
            "shrinking tile whose final rect fits in bound must not be parked"
        );
        assert!(
            proxy,
            "moved tile still uses stand-in proxy during open_handoff"
        );

        // 2. Growing tile whose final rect overflows bound (600 -> 1400 at x=1500):
        //    final_rect overflows (1500 + 1400 > 2560), so it MUST be parked AND drawn at its
        //    final size (`rs == grow_final`), not held at the old origin size.
        let grow_origin = Rect {
            x: 1500,
            y: 0,
            w: 600,
            h: 1392,
        };
        let grow_final = Rect {
            x: 1500,
            y: 0,
            w: 1400,
            h: 1392,
        };
        let (grow_rs, grow_clip, grow_park, grow_proxy) = tile_stand_in_and_park(
            grow_origin,
            grow_final,
            grow_final,
            bound,
            1.0,
            true,
            false,
            false,
            false,
            false,
            false,
        );
        assert_eq!(
            grow_rs, grow_final,
            "parked tile at t>=1 must draw at final rect, not old origin size"
        );
        assert_eq!(
            grow_clip,
            Some(Rect {
                x: 1500,
                y: 0,
                w: 1060,
                h: 1392
            })
        );
        assert!(
            grow_park,
            "growing tile whose final rect overflows bound must be parked"
        );
        assert!(grow_proxy);

        // 3. Unmoved tile during open_handoff must NOT become a thumbnail proxy and keeps its rect.
        let still = Rect {
            x: 0,
            y: 0,
            w: 1277,
            h: 1392,
        };
        let (still_rs, _, still_park, still_proxy) = tile_stand_in_and_park(
            still, still, still, bound, 1.0, true, false, false, false, false, false,
        );
        assert_eq!(still_rs, still);
        assert!(!still_park);
        assert!(
            !still_proxy,
            "unmoved tile must not create thumbnail proxy during open_handoff"
        );

        // 4. Portrait monitor: shrinking height at y > 0 lands (holds origin size while landing),
        //    growing height past bound parks and draws at final size.
        let p_bound = Rect {
            x: -1440,
            y: 0,
            w: 1440,
            h: 2512,
        };
        let p_shrink_o = Rect {
            x: -1440,
            y: 0,
            w: 1440,
            h: 2000,
        };
        let p_shrink_f = Rect {
            x: -1440,
            y: 1259,
            w: 1440,
            h: 1253,
        };
        let (p_shrink_rs, _, p_shrink_park, p_shrink_proxy) = tile_stand_in_and_park(
            p_shrink_o, p_shrink_f, p_shrink_f, p_bound, 1.0, true, false, false, false, false,
            false,
        );
        assert_eq!(
            p_shrink_rs,
            Rect {
                x: -1440,
                y: 1259,
                w: 1440,
                h: 2000
            }
        );
        assert!(
            !p_shrink_park,
            "portrait shrinking tile at y>0 fits final bound and must not park"
        );
        assert!(p_shrink_proxy);

        let p_grow_o = Rect {
            x: -1440,
            y: 1600,
            w: 1440,
            h: 600,
        };
        let p_grow_f = Rect {
            x: -1440,
            y: 1600,
            w: 1440,
            h: 1253,
        };
        let (p_grow_rs, _, p_grow_park, _) = tile_stand_in_and_park(
            p_grow_o, p_grow_f, p_grow_f, p_bound, 1.0, true, false, false, false, false, false,
        );
        assert_eq!(
            p_grow_rs, p_grow_f,
            "portrait parked tile at t>=1 must draw at final rect"
        );
        assert!(
            p_grow_park,
            "portrait growing tile overflowing bottom bound must park"
        );
    }

    /// #36 (bundle 000644700 "in groups, the taskbar should remain in the foreground"): a 2-window group on a
    /// 2560x1440 monitor with a 48 px bottom taskbar (work area h=1392). The bottom peek's tile rect is
    /// (0,1364,1277,1364). v0.6.0 drew its WGC picture at the whole rect, so 76 px of it (y 1364..1440) covered
    /// the taskbar. Every drawn part of a peek must stay inside the strip's work area.
    #[test]
    fn group_peek_never_draws_over_the_taskbar() {
        let host = Rect {
            x: 0,
            y: 0,
            w: 2560,
            h: 1440,
        };
        let bound = Rect {
            x: 0,
            y: 0,
            w: 2560,
            h: 1392,
        };
        let peek = Rect {
            x: 0,
            y: 1364,
            w: 1277,
            h: 1364,
        };
        let inside = |r: Rect| {
            r.x >= bound.x
                && r.y >= bound.y
                && r.x + r.w <= bound.x + bound.w
                && r.y + r.h <= bound.y + bound.h
        };
        // Settled (t = 1), moving (t = 0.5 from one row lower) and mid-roll from above the strip.
        for (origin, t, moving) in [
            (peek, 1.0, false),
            (Rect { y: 1500, ..peek }, 0.5, true),
            (Rect { y: 1000, ..peek }, 0.5, true),
            (Rect { y: -1300, ..peek }, 0.3, true),
        ] {
            let current = interpolate(origin, peek, t);
            let (rs, clip, park, proxy) = tile_stand_in_and_park(
                origin, current, peek, bound, t, false, moving, false, false, true, false,
            );
            assert!(park && proxy, "a group peek is parked and drawn as a proxy");
            // A stand-in entirely outside the strip draws nothing; the settled sliver is always visible.
            let Some(clip) = clip else {
                assert!(moving, "the settled peek sliver is visible");
                continue;
            };
            assert!(
                inside(clip),
                "peek clip {clip:?} (stand-in {rs:?}) must lie inside the work area {bound:?}"
            );
            // WGC backing (any source size, with or without a live thumbnail) and the DWM thumbnail use the same
            // 1:1 blit: the destination never leaves the clip.
            for src in [(1277, 1364), (1293, 1372), (2576, 1400), (600, 400)] {
                for thumb_ok in [false, true] {
                    if let Some((_, dst)) = choose_proxy_backing(
                        rs,
                        clip,
                        src,
                        (8, 0),
                        (host.x, host.y),
                        moving,
                        false,
                        false,
                        thumb_ok,
                    ) {
                        assert!(
                            inside(dst),
                            "backing dst {dst:?} for source {src:?} leaves the work area {bound:?}"
                        );
                    }
                }
                if let Some((_, dst)) = proxy_blit_rects(rs, clip, src, (8, 0), (host.x, host.y)) {
                    assert!(
                        inside(dst),
                        "thumbnail dst {dst:?} for source {src:?} leaves the work area {bound:?}"
                    );
                }
            }
        }
    }

    /// #36: a border is clipped to the tile's bound, so a coloured window gliding past the work area (a group roll,
    /// a deck taller than the strip) never strokes over the taskbar; host-local coordinates on a negative-origin host.
    #[test]
    fn border_lines_carry_the_work_area_clip() {
        let host = Rect {
            x: -1440,
            y: -419,
            w: 1440,
            h: 2560,
        };
        let bound = Rect {
            x: -1440,
            y: -419,
            w: 1440,
            h: 2512,
        };
        let drawn = Rect {
            x: -1440,
            y: 2000,
            w: 1440,
            h: 1200,
        };
        let l = border_line(drawn, 0xA855F7, bound, host);
        assert_eq!(
            l.rect,
            Rect {
                x: 0,
                y: 2419,
                w: 1440,
                h: 1200
            }
        );
        assert_eq!(
            l.clip,
            Rect {
                x: 0,
                y: 0,
                w: 1440,
                h: 2512
            }
        );
        assert_eq!(l.color, 0xA855F7);
        assert!(
            l.clip.y + l.clip.h <= host.h - 48,
            "the clip stops at the taskbar"
        );
    }

    #[test]
    fn verify_reject_requires_matching_epoch_responsive_and_stable_size() {
        let origin = Rect {
            x: 0,
            y: 0,
            w: 1000,
            h: 1000,
        };
        let want = Rect {
            x: 0,
            y: 0,
            w: 600,
            h: 1000,
        };
        let constrained = Rect {
            x: 0,
            y: 0,
            w: 800,
            h: 1000,
        };
        let shrinking_prev = Rect {
            x: 0,
            y: 0,
            w: 950,
            h: 1000,
        };

        // Epoch mismatch -> never reject.
        assert!(!should_verify_reject(
            10,
            11,
            want,
            Some(constrained),
            constrained,
            false,
            (800, 120)
        ));
        // Hung window -> never reject.
        assert!(!should_verify_reject(
            10,
            10,
            want,
            Some(constrained),
            constrained,
            true,
            (800, 120)
        ));
        // Still shrinking (size changed between pass 1 and pass 2) -> never reject.
        assert!(!should_verify_reject(
            10,
            10,
            want,
            Some(shrinking_prev),
            constrained,
            false,
            (800, 120)
        ));
        // Responsive but slow app with unchanged size equal to origin (no min_track constraint) -> never reject.
        assert!(!should_verify_reject(
            10,
            10,
            want,
            Some(origin),
            origin,
            false,
            (200, 120)
        ));
        // Timed-out handoff/cover without matching min_track -> never reject.
        assert!(!should_verify_reject(
            10,
            10,
            want,
            Some(constrained),
            constrained,
            false,
            (200, 120)
        ));
        // Stable, responsive, matching epoch, AND confirmed by real WM_GETMINMAXINFO minimum -> reject.
        assert!(should_verify_reject(
            10,
            10,
            want,
            Some(constrained),
            constrained,
            false,
            (800, 120)
        ));
        // Even if timed out, a real WM_GETMINMAXINFO minimum matching `got` is rejected.
        assert!(should_verify_reject(
            10,
            10,
            want,
            Some(constrained),
            constrained,
            false,
            (800, 120)
        ));
    }

    #[test]
    fn verify_shrink_accepts_one_axis_pinned_with_the_other_axis_matching() {
        let want = Rect {
            x: 963,
            y: 0,
            w: 957,
            h: 1140,
        };
        // Android emulator phone window: kept the height, kept its aspect-pinned width.
        assert!(should_verify_shrink(
            want,
            Rect {
                x: 963,
                y: 0,
                w: 497,
                h: 1139,
            }
        ));
        // Portrait strip: the height is pinned shorter while the width matches.
        assert!(should_verify_shrink(
            want,
            Rect {
                x: 963,
                y: 0,
                w: 957,
                h: 620,
            }
        ));
        // A slow app still at its old size on both axes is not a constraint.
        assert!(!should_verify_shrink(
            want,
            Rect {
                x: 963,
                y: 0,
                w: 497,
                h: 500,
            }
        ));
        // A larger frame is the minimum-size rejection path, not a shrink.
        assert!(!should_verify_shrink(
            want,
            Rect {
                x: 963,
                y: 0,
                w: 1100,
                h: 1140,
            }
        ));
        // The requested frame itself is not a shrink.
        assert!(!should_verify_shrink(want, want));
    }

    #[test]
    fn open_landing_accepts_exact_and_stable_character_grid_sizes() {
        let origin = Rect {
            x: 100,
            y: 0,
            w: 800,
            h: 1392,
        };
        let want = Rect {
            x: 100,
            y: 0,
            w: 1277,
            h: 1392,
        };

        // Exact arrival succeeds on first poll.
        let mut s = None;
        assert!(open_landing_item_arrived(origin, want, want, &mut s));

        // In-place grow with unchanged old size (`got == origin`): must NOT be accepted early!
        let mut s_inplace = None;
        for _ in 0..5 {
            assert!(
                !open_landing_item_arrived(origin, want, origin, &mut s_inplace),
                "in-place grow still at origin size must not land early"
            );
        }

        // Character-grid terminal resized from origin (800 -> 1269, 8 px narrower than target):
        // arrives after 3 stable polls.
        let grid = Rect {
            x: 100,
            y: 0,
            w: 1269,
            h: 1384,
        };
        let mut s_grid = None;
        assert!(!open_landing_item_arrived(origin, want, grid, &mut s_grid));
        assert!(!open_landing_item_arrived(origin, want, grid, &mut s_grid));
        assert!(open_landing_item_arrived(origin, want, grid, &mut s_grid));

        // Still actively resizing -> resets stability counter, does not prematurely arrive.
        let mut s_move = None;
        assert!(!open_landing_item_arrived(
            origin,
            want,
            Rect { w: 1200, ..want },
            &mut s_move
        ));
        assert!(!open_landing_item_arrived(
            origin,
            want,
            Rect { w: 1230, ..want },
            &mut s_move
        ));
        assert!(!open_landing_item_arrived(
            origin,
            want,
            Rect { w: 1260, ..want },
            &mut s_move
        ));
    }

    #[test]
    fn all_targets_already_placed_checks_real_frames_and_force_place() {
        let on_screen = Rect {
            x: 0,
            y: 0,
            w: 960,
            h: 1080,
        };
        let parked = Rect {
            x: 3584,
            y: 0,
            w: 960,
            h: 1080,
        };
        let placements = vec![(1, on_screen), (2, parked)];

        // Matches real OS frames (including parked window at park_x) -> skips placement.
        assert!(all_targets_already_placed(
            "idle",
            false,
            false,
            &placements,
            |id| { Some(if id == 1 { on_screen } else { parked }) }
        ));
        // Drifted window -> must place.
        assert!(!all_targets_already_placed(
            "idle",
            false,
            false,
            &placements,
            |id| {
                Some(if id == 1 {
                    Rect { x: 20, ..on_screen }
                } else {
                    parked
                })
            }
        ));
        // `force_place = true` -> must place even if frames match.
        assert!(!all_targets_already_placed(
            "idle",
            true,
            false,
            &placements,
            |id| { Some(if id == 1 { on_screen } else { parked }) }
        ));
        // Non-idle action -> must place.
        assert!(!all_targets_already_placed(
            "scroll",
            false,
            false,
            &placements,
            |id| { Some(if id == 1 { on_screen } else { parked }) }
        ));
    }

    #[test]
    fn any_on_screen_target_moved_skips_verify_when_no_on_screen_window_changed() {
        let park = 3584;
        let on_screen = Rect {
            x: 0,
            y: 0,
            w: 957,
            h: 1140,
        };
        let parked = Rect {
            x: park,
            y: 0,
            w: 957,
            h: 1140,
        };
        let placements = vec![(1, on_screen), (2, parked)];

        assert!(!any_on_screen_target_moved(
            park,
            false,
            &placements,
            |id| { Some(if id == 1 { on_screen } else { parked }) }
        ));
        assert!(any_on_screen_target_moved(park, false, &placements, |id| {
            Some(if id == 1 {
                Rect {
                    x: 100,
                    ..on_screen
                }
            } else {
                parked
            })
        }));
        assert!(any_on_screen_target_moved(park, true, &placements, |id| {
            Some(if id == 1 { on_screen } else { parked })
        }));
    }

    #[test]
    fn update_scene_moved_preserves_verify_after_small_final_animated_step_and_skips_focus_only() {
        let park = 3584;
        let target = Rect {
            x: 957,
            y: 0,
            w: 957,
            h: 1140,
        };
        let parked = Rect {
            x: park,
            y: 0,
            w: 957,
            h: 1140,
        };
        let placements = vec![(1, target), (2, parked)];
        let mut scene_moved = (0u64, false);

        // (a) Animated scene (epoch 10): earlier frame moved > 2 px, final eased frame has <= 2 px left.
        let frame1 = any_on_screen_target_moved(park, false, &placements, |id| {
            Some(if id == 1 {
                Rect { x: 0, ..target }
            } else {
                parked
            })
        });
        assert!(frame1);
        assert!(update_scene_moved(&mut scene_moved, 10, frame1));

        let final_frame = any_on_screen_target_moved(park, false, &placements, |id| {
            Some(if id == 1 {
                Rect { x: 956, ..target }
            } else {
                parked
            })
        });
        assert!(
            !final_frame,
            "final eased frame within 1 px has frame_moved=false"
        );
        assert!(
            update_scene_moved(&mut scene_moved, 10, final_frame),
            "scene_moved must stay true for epoch 10 so VerifyState still runs at settle"
        );

        // (b) Subsequent zero-movement focus-only scene (epoch 11) must NOT schedule VerifyState.
        let focus_only = any_on_screen_target_moved(park, false, &placements, |id| {
            Some(if id == 1 { target } else { parked })
        });
        assert!(!focus_only);
        assert!(
            !update_scene_moved(&mut scene_moved, 11, focus_only),
            "zero-movement focus-only epoch 11 must not schedule VerifyState"
        );
    }

    #[test]
    fn overlay_update_patches_active_scene_without_altering_motion() {
        let mut scene = Scene {
            epoch: 42,
            input: None,
            input_qpc_us: None,
            diagnostics: false,
            monitors: std::sync::Arc::from([]),
            tiles: vec![Tile {
                pinned: false,
                hidden: false,
                bound: Rect {
                    x: 0,
                    y: 0,
                    w: 1920,
                    h: 1080,
                },
                fullscreen: false,
                os_frame: None,
                preview: false,
                id: 101,
                rect: Rect {
                    x: 0,
                    y: 0,
                    w: 960,
                    h: 1080,
                },
                monitor: "MON0".into(),
                color: Some(0x3B82F6),
                cookie: 1,
                cover: None,
            }],
            duration: 180,
            spring: false,
            width: 2.0,
            radius: 8.0,
            holes: std::sync::Arc::from([]),
            holes_age_us: 0,
            cue: None,
            drag_border: None,
            action: "open_close",
            live: false,
            force_place: false,
            sprites: Vec::new(),
            drag_opacity: 0.85,
            dragged_id: None,
            reduced_motion: false,
            slot_bar: None,
            shadow_preview: Vec::new(),
        };
        let new_holes = std::sync::Arc::from([Rect {
            x: 200,
            y: 200,
            w: 400,
            h: 300,
        }]);
        apply_overlay_update(
            &mut scene,
            std::sync::Arc::clone(&new_holes),
            &[(101, None)],
            None,
            None,
            Vec::new(),
        );
        assert_eq!(scene.epoch, 42);
        assert_eq!(scene.action, "open_close");
        assert_eq!(scene.duration, 180);
        assert_eq!(scene.holes.as_ref(), new_holes.as_ref());
        assert_eq!(scene.tiles[0].color, None);
    }

    /// #67: after a GPU device loss the settled scene is re-armed so the WGC pictures the device took with it are
    /// rebuilt; it must come back as a static idle frame (no motion, no zones, no forced placement) while keeping
    /// its epoch, tiles and monitors, so nothing moves and the daemon's epoch accounting still matches.
    #[test]
    fn recovery_rearms_the_settled_scene_as_a_static_idle_frame() {
        let settled = Scene {
            epoch: 77,
            drag_border: None,
            input: None,
            input_qpc_us: None,
            diagnostics: false,
            monitors: std::sync::Arc::from([(
                "MON0".to_owned(),
                Rect {
                    x: 0,
                    y: 0,
                    w: 1920,
                    h: 1140,
                },
                Rect {
                    x: 0,
                    y: 0,
                    w: 1920,
                    h: 1200,
                },
            )]),
            tiles: vec![Tile {
                pinned: false,
                hidden: false,
                bound: Rect {
                    x: 0,
                    y: 0,
                    w: 1920,
                    h: 1140,
                },
                fullscreen: false,
                os_frame: None,
                preview: true,
                id: 101,
                rect: Rect {
                    x: 0,
                    y: 0,
                    w: 28,
                    h: 1140,
                },
                monitor: "MON0".into(),
                color: Some(0x3B82F6),
                cookie: 3,
                cover: None,
            }],
            duration: 180,
            spring: true,
            width: 2.0,
            radius: 8.0,
            holes: std::sync::Arc::from([]),
            holes_age_us: 0,
            cue: Some(crate::cue::GestureCue {
                slot: None,
                zone_trailing: false,
                incoming_rgb: 0x3B82F6,
                monitor: "MON0".into(),
                monitor_area: Rect {
                    x: 0,
                    y: 0,
                    w: 1920,
                    h: 1140,
                },
                held_rect: Rect {
                    x: 0,
                    y: 0,
                    w: 100,
                    h: 100,
                },
                target_rect: None,
                zones: Vec::new(),
                first_toward_end: false,
                horizontal: true,
                input: crate::cue::CueInput::Trackpad,
                kind: crate::cue::CueKind::StackEntryPreview { after: false },
                started_at: Instant::now(),
            }),
            action: "open_close",
            live: true,
            force_place: true,
            sprites: Vec::new(),
            drag_opacity: 0.85,
            dragged_id: None,
            reduced_motion: false,
            slot_bar: None,
            shadow_preview: Vec::new(),
        };
        let idle = idle_scene_from_settled(settled);
        assert_eq!(idle.action, "idle");
        assert_eq!(idle.duration, 0, "a re-armed scene must not animate");
        assert!(
            !idle.live,
            "a re-armed scene must not park the real windows"
        );
        assert!(!idle.force_place, "windows are already placed; no OS move");
        assert!(
            idle.cue.is_none(),
            "stale gesture cues must not be redrawn after recovery"
        );
        assert_eq!(
            idle.epoch, 77,
            "the epoch must survive so the daemon's overlay patches still match"
        );
        assert_eq!(idle.tiles.len(), 1);
        assert_eq!(idle.tiles[0].id, 101);
        assert_eq!(
            idle.tiles[0].cookie, 3,
            "the capture source key (id, cookie) must survive to be re-requested"
        );
        assert_eq!(idle.monitors.len(), 1);
    }

    /// #108 re-review F1: an `OverlayUpdate` (holes or border colours) that lands between a slow lift and its
    /// queued settle re-arms the settled scene. A live scene must stay live, or the real windows unpark at the
    /// mid-scroll position until the settle moves them again; a settled scene still re-arms as a static frame.
    #[test]
    fn overlay_patch_keeps_a_live_settled_scene_live_and_a_settled_one_idle() {
        let scene = |live: bool| Scene {
            epoch: 9,
            input: None,
            input_qpc_us: None,
            diagnostics: false,
            monitors: std::sync::Arc::from([]),
            tiles: Vec::new(),
            duration: 120,
            spring: true,
            width: 2.0,
            radius: 8.0,
            holes: std::sync::Arc::from([]),
            holes_age_us: 0,
            cue: None,
            drag_border: None,
            action: "scroll",
            live,
            force_place: true,
            sprites: Vec::new(),
            drag_opacity: 0.85,
            dragged_id: None,
            reduced_motion: false,
            slot_bar: None,
            shadow_preview: Vec::new(),
        };
        let mut live = scene(true);
        let holes: std::sync::Arc<[Rect]> = std::sync::Arc::from([Rect {
            x: 10,
            y: 10,
            w: 50,
            h: 40,
        }]);
        apply_overlay_update(
            &mut live,
            std::sync::Arc::clone(&holes),
            &[],
            None,
            None,
            Vec::new(),
        );
        let live = overlay_patched_settled_scene(live);
        assert!(
            live.live,
            "a live settled scene stays live: its windows stay parked behind their stand-ins"
        );
        assert_eq!(
            (live.action, live.duration, live.force_place),
            ("idle", 0, false),
            "no motion, no OS placement"
        );
        assert_eq!(
            live.epoch, 9,
            "the epoch survives so later patches still match"
        );
        assert_eq!(live.holes.as_ref(), holes.as_ref(), "the patch is applied");
        let idle = overlay_patched_settled_scene(scene(false));
        assert!(!idle.live);
        assert_eq!(
            (idle.action, idle.duration, idle.force_place),
            ("idle", 0, false)
        );
    }

    /// #67: the re-arm only happens once a surface actually came back, the device is not still dead, no scene is
    /// already queued, and there is a settled scene to replay.
    #[test]
    fn scene_rearm_after_recovery_is_gated() {
        assert!(needs_scene_rearm(true, None, false, true));
        assert!(
            !needs_scene_rearm(false, None, false, true),
            "no surface recovered: nothing was dropped"
        );
        assert!(
            !needs_scene_rearm(true, Some(4), false, true),
            "device still dead: re-arming would just fail again"
        );
        assert!(
            !needs_scene_rearm(true, None, true, true),
            "a newer scene is already queued"
        );
        assert!(
            !needs_scene_rearm(true, None, false, false),
            "nothing settled to replay"
        );
    }
    #[test]
    fn park_y_for_monitor_keeps_mixed_dpi_stacked_monitor_nearest() {
        // Exact 3-monitor layout from #75 / #77 / #78 Win+W bundles:
        // Monitor 0 (laptop, 150% DPI) sits below wider Monitor 1 (120% DPI), with Portrait Monitor 2 on left.
        let mon0 = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1200,
        };
        let mon1 = Rect {
            x: 0,
            y: -1440,
            w: 2560,
            h: 1440,
        };
        let mon2 = Rect {
            x: -1440,
            y: -1859,
            w: 1440,
            h: 2560,
        };
        let all = [mon0, mon1, mon2];
        let park_x = 2560 + 1024; // 3584

        // Monitor 0 at y=0 would be closer to Monitor 1 (dx=1024 vs 1664); park_y_for_monitor must shift y
        // so Monitor 0 is strictly nearest (avoiding WM_DPICHANGED on park/unpark).
        let y0 = super::park_y_for_monitor(
            park_x,
            mon0,
            Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1140,
            },
            &all,
        );
        assert_ne!(y0, 0, "mon0 must not park at y=0 where mon1 is closer");
        let r0 = Rect {
            x: park_x,
            y: y0,
            w: 1920,
            h: 1140,
        };
        assert!(super::is_strictly_nearest_monitor(r0, mon0, &all));

        // Monitor 1 is already strictly nearest at its own bound.y (-1440).
        let y1 = super::park_y_for_monitor(
            park_x,
            mon1,
            Rect {
                x: 0,
                y: -1440,
                w: 2560,
                h: 1392,
            },
            &all,
        );
        assert_eq!(y1, -1440);

        // Monitor 2 (portrait on left) must also get a y where mon2 is strictly nearest.
        let y2 = super::park_y_for_monitor(
            park_x,
            mon2,
            Rect {
                x: -1440,
                y: -1859,
                w: 1440,
                h: 2512,
            },
            &all,
        );
        let r2 = Rect {
            x: park_x,
            y: y2,
            w: 1440,
            h: 2512,
        };
        assert!(super::is_strictly_nearest_monitor(r2, mon2, &all));

        // Single-monitor fast path always keeps bound.y.
        assert_eq!(
            super::park_y_for_monitor(
                park_x,
                mon0,
                Rect {
                    x: 0,
                    y: 0,
                    w: 1920,
                    h: 1140
                },
                &[mon0]
            ),
            0
        );
    }

    #[test]
    fn park_y_for_monitor_stays_within_win32_coordinate_limits() {
        // Monitors stacked so far apart that the nearest-monitor search overshoots 16-bit coordinates.
        let mon0 = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        };
        let mon1 = Rect {
            x: 0,
            y: 990_000,
            w: 1920,
            h: 1080,
        };
        let mon2 = Rect {
            x: 0,
            y: -990_000,
            w: 1920,
            h: 1080,
        };
        let all = [mon0, mon1, mon2];
        let lim = super::WIN32_COORD_LIMIT;
        for m in all {
            let bound = Rect {
                x: m.x,
                y: m.y,
                w: m.w,
                h: m.h - 40,
            };
            let y = super::park_y_for_monitor(m.x + 5000, m, bound, &all);
            assert!(
                y >= -lim && y.saturating_add(m.h) <= lim,
                "y {y} for {m:?} beyond limits"
            );
        }
        // Bounds themselves far beyond the limit are clamped, never wrapped.
        let far = Rect {
            x: 0,
            y: 2_000_000_000,
            w: 100,
            h: 100,
        };
        let y = super::park_y_for_monitor(0, far, far, &[far, mon0]);
        assert!(
            y >= -lim && y.saturating_add(far.h) <= lim,
            "far y {y} beyond limits"
        );
    }

    #[test]
    fn the_settle_check_keeps_a_fullscreen_window_that_shrank_itself_by_a_pixel() {
        // #77: the scene was built with the window at the monitor height; Chromium then went to h - 1 on its own.
        let nominal = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1200,
        };
        let got = Rect { h: 1199, ..nominal };
        assert_eq!(
            super::verify_want(nominal, Some(nominal), got),
            got,
            "the app's own size stays"
        );
        // A real drift (more than 2 px) or a window that is not fullscreen is still corrected to the planned rect.
        let far = Rect {
            w: 1500,
            h: 900,
            ..nominal
        };
        assert_eq!(super::verify_want(nominal, Some(nominal), far), nominal);
        assert_eq!(super::verify_want(nominal, None, got), nominal);
    }

    #[test]
    fn fullscreen_preserved_rect_keeps_near_exact_size_without_resize() {
        let want = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1200,
        };
        // Chromium borderless fullscreen often reports h - 1 (1199); preserve it when fullscreen.
        let cur = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1199,
        };
        assert_eq!(
            super::fullscreen_preserved_rect(want, Some(cur), true),
            Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1199
            }
        );
        // Non-fullscreen tiles always snap to exact tile_rect.
        assert_eq!(
            super::fullscreen_preserved_rect(want, Some(cur), false),
            want
        );
        // Larger size deltas (>2 px) are still corrected.
        let smaller = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1140,
        };
        assert_eq!(
            super::fullscreen_preserved_rect(want, Some(smaller), true),
            want
        );
    }

    #[test]
    fn should_register_peek_hit_only_for_settled_parked_proxies() {
        // Settled parked thumbnail -> clickable peek.
        assert!(super::should_register_peek_hit(
            false, false, false, true, true, false
        ));
        // Settled parked WGC-only fallback (thumb_ok == false) -> still clickable peek (#75).
        assert!(super::should_register_peek_hit(
            false, false, false, true, false, true
        ));
        // Live touchpad scroll -> must NOT intercept clicks as peeks (#75).
        assert!(!super::should_register_peek_hit(
            false, true, false, true, true, true
        ));
        // Open/close handoff -> must NOT intercept clicks as peeks.
        assert!(!super::should_register_peek_hit(
            false, false, true, true, true, true
        ));
        // Moving animation -> must NOT intercept clicks.
        assert!(!super::should_register_peek_hit(
            true, false, false, true, true, true
        ));
        // On-screen unparked window -> never a peek hit.
        assert!(!super::should_register_peek_hit(
            false, false, false, false, true, false
        ));
    }
}

#[cfg(test)]
mod park_range_tests {
    use super::*;

    /// Windows clamps window y to -32768; a park target beyond it was re-placed every tick (flicker).
    #[test]
    fn park_y_never_beyond_the_16_bit_window_range() {
        let m = |x, y, w, h| Rect { x, y, w, h };
        let all = [
            m(0, 0, 1920, 1200),
            m(0, -1440, 2560, 1440),
            m(-1440, -1859, 1440, 2560),
        ];
        for mon in all {
            let y = park_y_for_monitor(3584, mon, mon, &all);
            assert!(y >= -32768, "{mon:?} -> {y}");
        }
    }
}

#[cfg(test)]
mod dragged_hole_tests {
    use super::*;
    fn r(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect { x, y, w, h }
    }
    #[test]
    fn dragged_hole_is_found_even_when_clipped_to_the_monitor_and_pip_is_not_taken() {
        let held = r(1500, 800, 900, 700); // straddles the monitor's right edge at 1920
        let pip = r(1600, 900, 200, 120);
        let clipped = r(1500, 800, 420, 700); // the dragged window's hole after clipping to the host
        assert_eq!(dragged_hole_index(held, &[pip, clipped]), Some(1));
        assert_eq!(dragged_hole_index(held, &[r(0, 0, 100, 100)]), None);
    }
}

#[cfg(test)]
mod peek_border_tests {
    use super::*;

    #[test]
    fn a_peek_never_shows_the_windows_invisible_right_or_bottom_border() {
        // A 957x1140 tile whose window is 973x1148 with 8 px invisible borders left/right/bottom.
        let tile = Rect {
            x: -909,
            y: 0,
            w: 957,
            h: 1140,
        };
        let clip = Rect {
            x: 0,
            y: 0,
            w: 48,
            h: 1140,
        };
        let (src, dst) = proxy_blit_rects(tile, clip, (973, 1148), (8, 0), (0, 0)).unwrap();
        assert_eq!(
            src.x + src.w,
            8 + 957,
            "the source ends at the visible right edge"
        );
        assert_eq!(dst.w, src.w);
        let clip = Rect {
            x: 0,
            y: 1000,
            w: 957,
            h: 200,
        };
        let tile = Rect {
            x: 0,
            y: 0,
            w: 957,
            h: 1140,
        };
        let (src, _) = proxy_blit_rects(tile, clip, (973, 1148), (8, 0), (0, 0)).unwrap();
        assert_eq!(src.y + src.h, 1140, "and the visible bottom edge");
    }
}

#[cfg(test)]
mod drag_border_monitor_tests {
    use super::*;

    #[test]
    fn the_carried_border_is_drawn_only_on_the_monitor_holding_the_window_centre() {
        let laptop = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1200,
        };
        let portrait = Rect {
            x: -1440,
            y: -1859,
            w: 1440,
            h: 2560,
        };
        let above = Rect {
            x: 0,
            y: -1440,
            w: 2560,
            h: 1440,
        };
        // The DPI-grown frame seen live: 1598x1741 at (-137,55) pokes 137 px into the portrait monitor.
        let frame = Rect {
            x: -137,
            y: 55,
            w: 1598,
            h: 1741,
        };
        assert!(drag_border_belongs_here(frame, laptop));
        assert!(
            !drag_border_belongs_here(frame, portrait),
            "no fragment on the neighbour"
        );
        assert!(!drag_border_belongs_here(frame, above));
        let normal = Rect {
            x: 695,
            y: -741,
            w: 1277,
            h: 1392,
        };
        assert!(drag_border_belongs_here(normal, above));
        assert!(!drag_border_belongs_here(normal, laptop));
    }
}

#[cfg(test)]
mod sprite_layer_and_staging_tests {
    use super::*;

    /// Sprite blit case: label, animation from and to rects, full source rect, and the sprite origin.
    type SpriteBlitCase = (&'static str, Rect, Rect, Rect, (i32, i32));

    fn test_tile(id: isize, rect: Rect, bound: Rect) -> Tile {
        Tile {
            pinned: false,
            hidden: false,
            bound,
            fullscreen: false,
            os_frame: None,
            preview: false,
            id,
            rect,
            monitor: "M0".into(),
            color: None,
            cookie: 1,
            cover: None,
        }
    }

    #[test]
    fn strip_borders_render_below_sprites_and_sprite_borders_above() {
        let host = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1200,
        };
        let bound = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1152,
        };
        let drawn = Rect {
            x: 8,
            y: 8,
            w: 948,
            h: 1136,
        };
        assert!(!border_line(drawn, 0x3b82f6, bound, host).above_sprites);
        assert!(border_line_above(drawn, 0x3b82f6, bound, host).above_sprites);
    }

    #[test]
    fn open_staging_prefers_target_rect_when_covered_by_moving_stand_ins() {
        let bound = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1152,
        };
        let left = Rect {
            x: 8,
            y: 8,
            w: 948,
            h: 1136,
        };
        let right = Rect {
            x: 964,
            y: 8,
            w: 948,
            h: 1136,
        };
        let off_left = Rect {
            x: -956,
            y: 8,
            w: 948,
            h: 1136,
        };
        let tiles = vec![
            test_tile(1, off_left, bound),
            test_tile(2, left, bound),
            test_tile(3, right, bound),
        ];
        let mut origins = HashMap::new();
        origins.insert(1, left);
        origins.insert(2, right);
        origins.insert(
            3,
            Rect {
                x: 964,
                y: -1136,
                w: 948,
                h: 1136,
            },
        );
        let sprites = vec![planor::anim::Sprite {
            id: 3,
            effect: planor::anim::Effect::Open,
            from: origins[&3],
            to: right,
            underneath: None,
        }];
        assert_eq!(
            open_staging_rect(3, right, "M0", bound, &tiles, &origins, &sprites, &[]),
            Some(right)
        );
    }

    #[test]
    fn open_staging_aligns_inside_covering_tile_across_inter_tile_gap() {
        let bound = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1152,
        };
        let left = Rect {
            x: 12,
            y: 12,
            w: 942,
            h: 1128,
        };
        let right = Rect {
            x: 966,
            y: 12,
            w: 942,
            h: 1128,
        };
        // A 3-column opening tile straddles the 12 px gap [954..966] between `left` and `right`.
        let middle = Rect {
            x: 644,
            y: 12,
            w: 632,
            h: 1128,
        };
        let tiles = vec![
            test_tile(
                1,
                Rect {
                    x: 12,
                    y: 12,
                    w: 620,
                    h: 1128,
                },
                bound,
            ),
            test_tile(
                2,
                Rect {
                    x: 1288,
                    y: 12,
                    w: 620,
                    h: 1128,
                },
                bound,
            ),
            test_tile(3, middle, bound),
        ];
        let mut origins = HashMap::new();
        origins.insert(1, left);
        origins.insert(2, right);
        let sprites = vec![planor::anim::Sprite {
            id: 3,
            effect: planor::anim::Effect::Open,
            from: middle,
            to: middle,
            underneath: None,
        }];
        let staged = open_staging_rect(3, middle, "M0", bound, &tiles, &origins, &sprites, &[])
            .expect("should align inside an existing moving cover");
        assert_eq!((staged.w, staged.h), (middle.w, middle.h));
        assert!(
            staged.x >= left.x && staged.x + staged.w <= left.x + left.w,
            "staged rect {staged:?} should fit cleanly inside left cover {left:?}"
        );
    }

    #[test]
    fn open_staging_skips_when_hole_overlaps_or_no_moving_cover_exists() {
        let bound = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1152,
        };
        let right = Rect {
            x: 964,
            y: 8,
            w: 948,
            h: 1136,
        };
        let sprites = vec![planor::anim::Sprite {
            id: 3,
            effect: planor::anim::Effect::Open,
            from: right,
            to: right,
            underneath: None,
        }];
        // Empty monitor: no covering stand-ins.
        assert_eq!(
            open_staging_rect(
                3,
                right,
                "M0",
                bound,
                &[test_tile(3, right, bound)],
                &HashMap::new(),
                &sprites,
                &[],
            ),
            None
        );
        // Existing tile is stationary (o == tile.rect), so overlay does not cover it.
        let left = Rect {
            x: 8,
            y: 8,
            w: 948,
            h: 1136,
        };
        let mut origins = HashMap::new();
        origins.insert(1, left);
        assert_eq!(
            open_staging_rect(
                3,
                right,
                "M0",
                bound,
                &[test_tile(1, left, bound), test_tile(3, right, bound)],
                &origins,
                &sprites,
                &[],
            ),
            None
        );
        // Floating hole overlaps the only moving cover.
        origins.insert(2, right);
        let hole = Rect {
            x: 1100,
            y: 200,
            w: 300,
            h: 200,
        };
        assert_eq!(
            open_staging_rect(
                3,
                right,
                "M0",
                bound,
                &[test_tile(2, left, bound), test_tile(3, right, bound)],
                &origins,
                &sprites,
                &[hole],
            ),
            None
        );
    }

    #[test]
    fn underneath_border_flag_and_shrinking_clip_behave_as_expected() {
        let host = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        };
        let bound = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1032,
        };
        let drawn = Rect {
            x: 963,
            y: 0,
            w: 957,
            h: 1032,
        };
        let under = border_line_underneath(drawn, 0x3b82f6, bound, host);
        assert!(under.underneath);
        assert!(!under.above_sprites);
        assert!(!border_line(drawn, 0x3b82f6, bound, host).underneath);
        assert!(!border_line_above(drawn, 0x3b82f6, bound, host).underneath);

        // 1 -> 2 open: W1 shrinks 1920 -> 957, mid-frame current is 1438.
        let origin = bound;
        let current = Rect { w: 1438, ..bound };
        let final_rect = Rect { w: 957, ..bound };
        assert_eq!(
            shrink_clip_for_underneath(bound, origin, current, final_rect, true),
            Some(current),
            "shrinking tile clips to current when an underneath sprite is active"
        );
        assert_eq!(
            shrink_clip_for_underneath(bound, origin, current, final_rect, false),
            Some(bound),
            "without an underneath sprite, existing stand-in clip is unchanged"
        );
        // Growing tile (2 -> 1 close) is not shrunk.
        assert_eq!(
            shrink_clip_for_underneath(final_rect, final_rect, current, bound, true),
            Some(final_rect),
            "growing tile keeps its stand-in clip"
        );
    }

    #[test]
    fn open_staging_keeps_slot_rect_for_underneath_open() {
        let bound = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1032,
        };
        let left = Rect {
            x: 0,
            y: 0,
            w: 957,
            h: 1032,
        };
        let right = Rect {
            x: 963,
            y: 0,
            w: 957,
            h: 1032,
        };
        let tiles = vec![test_tile(1, left, bound), test_tile(2, right, bound)];
        let mut origins = HashMap::new();
        origins.insert(1, bound); // W1 covers full screen at t=0 while staging W2
        origins.insert(2, left);
        let sprites = vec![planor::anim::Sprite {
            id: 2,
            effect: planor::anim::Effect::Open,
            from: left,
            to: right,
            underneath: Some(planor::anim::Underneath {
                anchor: 1,
                anchor_rect: left,
                clip: planor::anim::ClipSide::RightOf,
            }),
        }];
        assert_eq!(
            open_staging_rect(2, right, "M0", bound, &tiles, &origins, &sprites, &[]),
            Some(right),
            "underneath open stages at its target slot (covered by W1 at t=0), never on the left"
        );
    }

    #[test]
    fn parked_motion_rect_defers_resize_while_animating_and_resizes_on_settle() {
        let full = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1140,
        };
        let half = Rect {
            x: 0,
            y: 0,
            w: 957,
            h: 1140,
        };
        assert_eq!(parked_motion_rect(full, half, 0.0, false), full);

        assert_eq!(parked_motion_rect(full, half, 0.5, false), full);
        assert_eq!(parked_motion_rect(full, half, 1.0, false), half);
        assert_eq!(parked_motion_rect(half, full, 0.4, false), half);
        assert_eq!(parked_motion_rect(half, full, 1.0, false), full);
        assert_eq!(parked_motion_rect(half, full, 0.5, true), full);
    }

    #[test]
    fn resizing_blit_slices_keeps_one_to_one_aspect_without_edge_smear() {
        let full_src = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1140,
        };
        let shrunk = Rect {
            x: 0,
            y: 0,
            w: 1438,
            h: 1140,
        };
        assert_eq!(
            resizing_blit_slices(shrunk, shrunk, full_src, (0, 0)),
            vec![(shrunk, shrunk)],
            "shrinking crops 1:1 without squashing the window or title bar"
        );

        let half_src = Rect {
            x: 0,
            y: 0,
            w: 957,
            h: 1140,
        };
        let slices = resizing_blit_slices(shrunk, shrunk, half_src, (0, 0));
        assert_eq!(
            slices,
            vec![(half_src, half_src)],
            "growing keeps captured window 1:1 unstretched with zero 1 px smear slices"
        );
        for (src, dst) in &slices {
            assert_eq!(
                crate::flagger::check_proxy_aspect(*src, *dst),
                None,
                "resizing slices must never trip aspect deformation or smear checks"
            );
        }

        let shifted = Rect {
            x: -500,
            y: 0,
            w: 1000,
            h: 1200,
        };
        let clip = Rect {
            x: 0,
            y: 0,
            w: 500,
            h: 1200,
        };
        assert_eq!(
            resizing_blit_slices(
                shifted,
                clip,
                Rect {
                    x: 0,
                    y: 0,
                    w: 800,
                    h: 1000,
                },
                (0, 0),
            ),
            vec![(
                Rect {
                    x: 500,
                    y: 0,
                    w: 300,
                    h: 1000,
                },
                Rect {
                    x: 0,
                    y: 0,
                    w: 300,
                    h: 1000,
                },
            )]
        );
    }

    #[test]
    fn thumbnail_insets_skips_border_crop_when_source_already_matches_tile() {
        assert_eq!(thumbnail_insets((957, 1140), (957, 1140), (8, 0)), (0, 0));
        assert_eq!(thumbnail_insets((1920, 1140), (1920, 1140), (8, 0)), (0, 0));
        assert_eq!(thumbnail_insets((973, 1148), (957, 1140), (8, 0)), (8, 0));
        assert_eq!(thumbnail_insets((1936, 1148), (1920, 1140), (8, 4)), (8, 4));
    }

    #[test]
    fn thumbnail_source_and_insets_aligns_stacked_chrome_preview_flush_with_active_tile() {
        // Incident #79: Windows 11 DwmQueryThumbnailSourceSize returns the extended frame size
        // (957x1044) while GetWindowRect (973x1052) and DwmUpdateThumbnailProperties::rcSource
        // include Chrome's 8px invisible left/right resize borders. Using outer_size restores the
        // 8px left crop so the stacked preview aligns pixel-for-pixel at x=963..1920.
        let (src_size, insets) =
            thumbnail_source_and_insets((957, 1044), Some((973, 1052)), (957, 1044), (8, 0));
        assert_eq!(src_size, (973, 1044));
        assert_eq!(insets, (8, 0));
        let tile = Rect {
            x: 963,
            y: -954,
            w: 957,
            h: 1044,
        };
        let clip = Rect {
            x: 963,
            y: 0,
            w: 957,
            h: 90,
        };
        let (src, dst) = proxy_blit_rects(tile, clip, src_size, insets, (0, 0)).unwrap();
        assert_eq!(
            src,
            Rect {
                x: 8,
                y: 954,
                w: 957,
                h: 90
            }
        );
        assert_eq!(
            dst,
            Rect {
                x: 963,
                y: 0,
                w: 957,
                h: 90
            }
        );

        // Borderless windows (insets=0) remain exact 1:1 with zero shift.
        let (src_size2, insets2) =
            thumbnail_source_and_insets((957, 1044), Some((957, 1044)), (957, 1044), (0, 0));
        assert_eq!(src_size2, (957, 1044));
        assert_eq!(insets2, (0, 0));
    }

    #[test]
    fn filter_unsent_async_placements_deduplicates_within_retry_window() {
        let mut sent = HashMap::new();
        let now = Instant::now();
        let retry = Duration::from_millis(120);
        let target = Rect {
            x: 2944,
            y: 0,
            w: 1920,
            h: 1140,
        };
        let batch = vec![(101, target)];
        assert_eq!(
            filter_unsent_async_placements(&mut sent, 1, &batch, now, retry),
            batch
        );
        assert!(
            filter_unsent_async_placements(
                &mut sent,
                1,
                &batch,
                now + Duration::from_millis(16),
                retry
            )
            .is_empty()
        );
        let stage = Rect {
            x: 963,
            y: 0,
            w: 957,
            h: 1140,
        };
        assert_eq!(
            filter_unsent_async_placements(
                &mut sent,
                1,
                &[(101, stage)],
                now + Duration::from_millis(16),
                retry
            ),
            vec![(101, stage)]
        );
        assert_eq!(
            filter_unsent_async_placements(
                &mut sent,
                1,
                &[(101, stage)],
                now + Duration::from_millis(140),
                retry
            ),
            vec![(101, stage)]
        );
    }

    #[test]
    fn interrupted_or_coalesced_closes_keep_their_last_drawn_position() {
        use planor::anim::{Effect, Sprite};

        let from = Rect {
            x: 0,
            y: 0,
            w: 100,
            h: 80,
        };
        let close = Sprite {
            id: 1,
            effect: Effect::Close,
            from,
            to: Rect { x: 100, ..from },
            underneath: None,
        };
        let later_close = Sprite { id: 2, ..close };
        let mut next = vec![later_close];
        super::carry_vanishing_sprites(&[close], &mut next, &HashSet::new(), 0.25);
        assert_eq!(next.len(), 2);
        assert_eq!(next[1].from, Rect { x: 25, ..from });
        assert_eq!(next[1].to, close.to);

        // A skipped scene has not drawn a frame: its close starts at its original position.
        let mut skipped = vec![later_close];
        super::carry_vanishing_sprites(&[close], &mut skipped, &HashSet::new(), 0.);
        assert_eq!(skipped[1], close);
        // Do not resurrect a restored tile, duplicate an existing sprite, or carry a finished close.
        let mut restored = vec![later_close];
        super::carry_vanishing_sprites(&[close], &mut restored, &HashSet::from([1]), 0.);
        assert_eq!(restored.len(), 1);
        super::carry_vanishing_sprites(&[later_close], &mut restored, &HashSet::new(), 0.);
        assert_eq!(restored.len(), 1);
        super::carry_vanishing_sprites(&[close], &mut restored, &HashSet::new(), 0.95);
        assert_eq!(restored.len(), 1);
        // A carried close whose anchor also closed must stay on top: never tuck under a gone
        // window and lose its visible area.
        let anchored = Sprite {
            underneath: Some(planor::anim::Underneath {
                anchor: 7,
                anchor_rect: from,
                clip: planor::anim::ClipSide::RightOf,
            }),
            ..close
        };
        let mut anchor_remains = vec![later_close];
        super::carry_vanishing_sprites(&[anchored], &mut anchor_remains, &HashSet::from([7]), 0.25);
        assert_eq!(anchor_remains[1].underneath, anchored.underneath);
        let mut anchor_gone = vec![later_close];
        super::carry_vanishing_sprites(&[anchored], &mut anchor_gone, &HashSet::new(), 0.25);
        assert_eq!(
            anchor_gone[1].underneath, None,
            "a carried close must not tuck under an anchor that closed in the next scene"
        );
    }

    #[test]
    fn park_wait_only_blocks_for_windows_on_any_monitor() {
        let screen = Rect {
            x: 0,
            y: 0,
            w: 100,
            h: 100,
        };
        let second = Rect { x: 100, ..screen };
        let monitors = vec![("a".into(), screen, screen), ("b".into(), second, second)];
        let parked = Rect { x: 1224, ..screen };
        let outside = Rect {
            x: -30,
            y: 0,
            w: 20,
            h: 20,
        };
        assert!(!super::park_blocks_motion(parked, None, 1224, &monitors));
        assert!(!super::park_blocks_motion(
            parked,
            Some(outside),
            1224,
            &monitors
        ));
        assert!(super::park_blocks_motion(
            parked,
            Some(Rect { x: -19, ..outside }),
            1224,
            &monitors
        ));
        assert!(super::park_blocks_motion(
            parked,
            Some(second),
            1224,
            &monitors
        ));
        assert!(!super::park_blocks_motion(
            screen,
            Some(screen),
            1224,
            &monitors
        ));
    }

    #[test]
    fn needs_open_landing_skips_already_arrived_windows_and_tracks_parked_ones() {
        let origin = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1140,
        };
        let want = Rect {
            x: 0,
            y: 0,
            w: 957,
            h: 1140,
        };
        let parked = Rect {
            x: 2944,
            y: 0,
            w: 957,
            h: 1140,
        };
        // A synchronously landed sprite still needs compositor time, even though its OS frame matches.
        assert!(needs_open_landing(1, origin, want, &[], Some(want), true));
        // A window that already matched before this frame needs no extra handoff.
        assert!(!needs_open_landing(1, origin, want, &[], Some(want), false));
        assert!(!needs_open_landing(
            1,
            origin,
            want,
            &[(1, want)],
            Some(Rect {
                x: want.x + 1,
                w: want.w - 1,
                ..want
            }),
            false
        ));
        // Still at old size (not yet shrunk) or parked off-screen: still needs handoff.
        assert!(needs_open_landing(
            1,
            origin,
            want,
            &[],
            Some(origin),
            false
        ));
        assert!(needs_open_landing(
            1,
            origin,
            want,
            &[],
            Some(parked),
            false
        ));
        assert!(needs_open_landing(1, origin, want, &[], None, false));
        // Stationary window that did not move: skip handoff.
        assert!(!needs_open_landing(1, want, want, &[], Some(origin), false));
    }

    #[test]
    fn can_preresize_on_screen_only_when_final_rect_stays_covered_by_origin() {
        let bound = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1140,
        };
        let half = Rect {
            x: 0,
            y: 0,
            w: 957,
            h: 1140,
        };
        assert!(can_preresize_on_screen(bound, half, bound, true, false));
        assert!(!can_preresize_on_screen(bound, half, bound, false, false));
        assert!(!can_preresize_on_screen(bound, half, bound, true, true));
        assert!(!can_preresize_on_screen(half, bound, bound, true, false));
    }

    #[test]
    fn fullscreen_sprite_blit_keeps_one_to_one_aspect_for_enter_and_exit() {
        let half_src = Rect {
            x: 0,
            y: 0,
            w: 957,
            h: 1140,
        };
        let growing = Rect {
            x: 480,
            y: 0,
            w: 1440,
            h: 1140,
        };
        let (src, dst, needs_bg) =
            fullscreen_sprite_blit(growing, half_src, (0, 0)).expect("enter blit");
        assert_eq!((src.w, src.h), (957, 1140));
        assert_eq!((dst.x, dst.y, dst.w, dst.h), (480, 0, 957, 1140));
        assert!(
            needs_bg,
            "growing fullscreen sprite requests matte backdrop"
        );
        assert_eq!(crate::flagger::check_proxy_aspect(src, dst), None);

        let full_src = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1140,
        };
        let shrinking = Rect {
            x: 480,
            y: 0,
            w: 1440,
            h: 1140,
        };
        let (src2, dst2, needs_bg2) =
            fullscreen_sprite_blit(shrinking, full_src, (0, 0)).expect("exit blit");
        assert_eq!((src2.w, src2.h), (1440, 1140));
        assert_eq!((dst2.x, dst2.y, dst2.w, dst2.h), (480, 0, 1440, 1140));
        assert!(!needs_bg2, "shrinking fullscreen sprite needs no backdrop");
        assert_eq!(crate::flagger::check_proxy_aspect(src2, dst2), None);
    }

    #[test]
    fn fullscreen_snapshot_waits_for_a_source_sized_capture() {
        let from = Rect {
            x: 960,
            y: 0,
            w: 951,
            h: 1080,
        };
        let sprite = planor::anim::Sprite {
            id: 1,
            effect: planor::anim::Effect::FullscreenEnter,
            from,
            to: Rect {
                x: 0,
                w: 1920,
                ..from
            },
            underneath: None,
        };
        assert!(!fullscreen_snapshot_ready(&sprite, (337, 185)));
        assert!(fullscreen_snapshot_ready(&sprite, (927, 1056)));
        assert!(fullscreen_snapshot_ready(&sprite, (1920, 1080)));

        let open = planor::anim::Sprite {
            effect: planor::anim::Effect::Open,
            ..sprite
        };
        assert!(!fullscreen_snapshot_ready(&open, (1920, 1080)));
    }

    #[test]
    fn should_park_immediately_on_frame_0_defers_fullscreen_switches() {
        let r = Rect {
            x: 0,
            y: 0,
            w: 957,
            h: 1140,
        };
        let sprites = vec![
            planor::anim::Sprite {
                id: 1,
                effect: planor::anim::Effect::Open,
                from: r,
                to: r,
                underneath: None,
            },
            planor::anim::Sprite {
                id: 2,
                effect: planor::anim::Effect::Restore,
                from: r,
                to: r,
                underneath: None,
            },
            planor::anim::Sprite {
                id: 3,
                effect: planor::anim::Effect::FullscreenEnter,
                from: r,
                to: r,
                underneath: None,
            },
            planor::anim::Sprite {
                id: 4,
                effect: planor::anim::Effect::FullscreenExit,
                from: r,
                to: r,
                underneath: None,
            },
        ];
        assert!(should_park_immediately_on_frame_0(1, &sprites));
        assert!(should_park_immediately_on_frame_0(2, &sprites));
        assert!(!should_park_immediately_on_frame_0(3, &sprites));
        assert!(!should_park_immediately_on_frame_0(4, &sprites));
    }

    #[test]
    fn fullscreen_action_uses_settle_handoff_and_keeps_from_size_while_parked() {
        assert!(
            handoff_action("fullscreen"),
            "fullscreen/maximize must hold its 1:1 overlay across landing until the window unparks (#72)"
        );
        let half = Rect {
            x: 963,
            y: 0,
            w: 957,
            h: 1140,
        };
        let full = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1140,
        };
        let enter = planor::anim::Sprite {
            id: 1,
            effect: planor::anim::Effect::FullscreenEnter,
            from: half,
            to: full,
            underneath: None,
        };
        let exit = planor::anim::Sprite {
            id: 1,
            effect: planor::anim::Effect::FullscreenExit,
            from: full,
            to: half,
            underneath: None,
        };
        let open = planor::anim::Sprite {
            id: 2,
            effect: planor::anim::Effect::Open,
            from: half,
            to: full,
            underneath: None,
        };
        // FullscreenEnter/Exit keep sp.from size while parked during t < 1. so no mid-flight swapchain rebuild stalls DWM.
        assert_eq!(fullscreen_park_rect(&enter, full), half);
        assert_eq!(fullscreen_park_rect(&exit, half), full);
        // Open still parks at its target tile_rect.
        assert_eq!(fullscreen_park_rect(&open, full), full);
    }

    #[test]
    fn capture_visible_src_rect_strips_bottom_shadow_and_clamps_to_capture() {
        // Windows 11 DWM frame: left=8, right=8, top=0, bottom=8 shadow (976x1148 for 960x1140 visible).
        assert_eq!(
            capture_visible_src_rect((976, 1148), (960, 1140), (8, 0)),
            Rect {
                x: 8,
                y: 0,
                w: 960,
                h: 1140
            },
            "must strip the 8 px invisible bottom shadow border so vertical grows never expose a seam"
        );
        // High-DPI 150% monitor: left=12, right=12, top=0, bottom=12 shadow.
        assert_eq!(
            capture_visible_src_rect((1464, 1722), (1440, 1710), (12, 0)),
            Rect {
                x: 12,
                y: 0,
                w: 1440,
                h: 1710
            }
        );
        // Borderless Chromium/Electron window with zero insets.
        assert_eq!(
            capture_visible_src_rect((960, 1140), (960, 1140), (0, 0)),
            Rect {
                x: 0,
                y: 0,
                w: 960,
                h: 1140
            }
        );
        // Stale smaller capture must clamp to capture dimensions rather than sampling out of bounds.
        assert_eq!(
            capture_visible_src_rect((640, 480), (960, 1140), (0, 0)),
            Rect {
                x: 0,
                y: 0,
                w: 640,
                h: 480
            }
        );
    }

    #[test]
    fn sprite_blit_keeps_strict_one_to_one_across_transitions_and_negative_monitors() {
        let cases: &[SpriteBlitCase] = &[
            (
                "negative-x landscape grow",
                Rect {
                    x: -1920,
                    y: 0,
                    w: 960,
                    h: 1140,
                },
                Rect {
                    x: -1920,
                    y: 0,
                    w: 1920,
                    h: 1140,
                },
                Rect {
                    x: 8,
                    y: 0,
                    w: 960,
                    h: 1140,
                },
                (-1920, 0),
            ),
            (
                "negative-y stacked shrink",
                Rect {
                    x: 0,
                    y: -1080,
                    w: 1920,
                    h: 1080,
                },
                Rect {
                    x: 0,
                    y: -1080,
                    w: 960,
                    h: 1080,
                },
                Rect {
                    x: 0,
                    y: 0,
                    w: 1920,
                    h: 1080,
                },
                (0, -1080),
            ),
            (
                "portrait vertical grow",
                Rect {
                    x: 1920,
                    y: 0,
                    w: 1080,
                    h: 960,
                },
                Rect {
                    x: 1920,
                    y: 0,
                    w: 1080,
                    h: 1920,
                },
                Rect {
                    x: 8,
                    y: 0,
                    w: 1080,
                    h: 960,
                },
                (1920, 0),
            ),
            (
                "mixed grow-w shrink-h",
                Rect {
                    x: 0,
                    y: 0,
                    w: 960,
                    h: 1400,
                },
                Rect {
                    x: 0,
                    y: 0,
                    w: 1920,
                    h: 1080,
                },
                Rect {
                    x: 0,
                    y: 0,
                    w: 960,
                    h: 1400,
                },
                (0, 0),
            ),
            (
                "close/minimize stale smaller capture",
                Rect {
                    x: 0,
                    y: 0,
                    w: 960,
                    h: 1140,
                },
                Rect {
                    x: 0,
                    y: -1140,
                    w: 960,
                    h: 1140,
                },
                Rect {
                    x: 0,
                    y: 0,
                    w: 600,
                    h: 800,
                },
                (0, 0),
            ),
        ];
        for &(label, from, to, src_full, origin) in cases {
            for step in 0..=20 {
                let p = step as f64 / 20.0;
                let sampled = planor::anim::snap(
                    from,
                    to,
                    planor::anim::sample(planor::anim::Effect::FullscreenEnter, from, to, p).rect,
                );
                let frame_r = Rect {
                    x: sampled.x as i32,
                    y: sampled.y as i32,
                    w: sampled.w as i32,
                    h: sampled.h as i32,
                };
                let (src, dst, needs_bg) =
                    fullscreen_sprite_blit(frame_r, src_full, origin).expect(label);
                assert_eq!(
                    (src.w, src.h),
                    (dst.w, dst.h),
                    "{label} step={step}: must stay strict 1:1 (no stretch/squash)"
                );
                assert!(
                    crate::flagger::check_proxy_aspect(src, dst).is_none(),
                    "{label} step={step}: flagger must report zero deformation"
                );
                assert_eq!(
                    needs_bg,
                    frame_r.w > src_full.w || frame_r.h > src_full.h,
                    "{label} step={step}: backdrop flag mismatch"
                );
                assert!(src.x >= src_full.x && src.x + src.w <= src_full.x + src_full.w);
                assert!(src.y >= src_full.y && src.y + src.h <= src_full.y + src_full.h);
            }
        }
    }

    #[test]
    fn resizing_blit_slices_and_backdrop_handle_scrolled_past_source_and_portrait_grow() {
        let clip = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1140,
        };
        let src_full = capture_visible_src_rect((976, 1148), (960, 1140), (8, 0));
        // Growing tile scrolled left so its 1:1 body [-1000..-40] is completely off-screen,
        // while its expanded right half [0..920] is still visible inside `clip`.
        let r = Rect {
            x: -1000,
            y: 0,
            w: 1920,
            h: 1140,
        };
        let r_clip = intersect(r, clip).unwrap();
        let slices = resizing_blit_slices(r, r_clip, src_full, (0, 0));
        assert!(slices.is_empty(), "body is scrolled off left edge");
        assert!(
            resizing_tile_needs_backdrop(r, r_clip, src_full),
            "visible grown region must still paint matte backdrop instead of falling through to DWM thumbnail"
        );

        // Portrait vertical grow on a negative-X monitor.
        let pclip = Rect {
            x: -1080,
            y: 0,
            w: 1080,
            h: 1872,
        };
        let psrc = capture_visible_src_rect((1096, 944), (1080, 936), (8, 0));
        assert_eq!(
            psrc,
            Rect {
                x: 8,
                y: 0,
                w: 1080,
                h: 936
            }
        );
        for step in 0..=10 {
            let h = 936 + (936 * step) / 10;
            let pr = Rect {
                x: -1080,
                y: 0,
                w: 1080,
                h,
            };
            let pr_clip = intersect(pr, pclip).unwrap();
            let pslices = resizing_blit_slices(pr, pr_clip, psrc, (-1080, 0));
            assert_eq!(pslices.len(), 1);
            let (s, d) = pslices[0];
            assert_eq!((s.w, s.h), (d.w, d.h));
            assert!(crate::flagger::check_proxy_aspect(s, d).is_none());
            assert_eq!(resizing_tile_needs_backdrop(pr, pr_clip, psrc), h > 936);
        }
    }

    #[test]
    fn handoff_action_covers_every_animated_parking_action() {
        for action in [
            "open_close",
            "fullscreen",
            "scroll",
            "resize",
            "stack_switch",
            "minimize",
        ] {
            assert!(
                handoff_action(action),
                "animated action `{action}` parks windows and must hold overlay until DWM composes landing"
            );
        }
        assert!(!handoff_action("idle"));
        assert!(handoff_action("drag_reflow"));
    }

    #[test]
    fn open_landing_needs_rescue_guards_destroyed_minimized_iconic_and_landed() {
        let want = Rect {
            x: 0,
            y: 0,
            w: 960,
            h: 1140,
        };
        // Edge-parked under taskbar -> must rescue.
        assert!(open_landing_needs_rescue(
            Some(Rect {
                x: 0,
                y: 1199,
                w: 960,
                h: 1140
            }),
            want,
            false,
            true,
        ));
        // Stuck at park_x -> must rescue.
        assert!(open_landing_needs_rescue(
            Some(Rect {
                x: 2944,
                y: 0,
                w: 960,
                h: 1140
            }),
            want,
            false,
            true,
        ));
        // Already landed within 2 px -> skip.
        assert!(!open_landing_needs_rescue(
            Some(Rect {
                x: 1,
                y: 0,
                w: 961,
                h: 1140
            }),
            want,
            false,
            true,
        ));
        // Destroyed window -> never rescue or flag.
        assert!(!open_landing_needs_rescue(None, want, false, true));
        // Minimized window -> never unminimize on timeout.
        assert!(!open_landing_needs_rescue(
            Some(Rect {
                x: -31992,
                y: -32000,
                w: 160,
                h: 28
            }),
            want,
            true,
            true,
        ));
        // Windows iconic parking rect even if IsIconic lagged -> never rescue.
        assert!(!open_landing_needs_rescue(
            Some(Rect {
                x: -31992,
                y: -32000,
                w: 160,
                h: 28
            }),
            want,
            false,
            true,
        ));
        // Hidden window -> skip.
        assert!(!open_landing_needs_rescue(
            Some(Rect {
                x: 2944,
                y: 0,
                w: 960,
                h: 1140
            }),
            want,
            false,
            false,
        ));
    }

    #[test]
    fn open_staging_rect_rejects_unmanaged_holes_and_uses_occluded_fallback() {
        let bound = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1140,
        };
        let new_slot = Rect {
            x: 964,
            y: 0,
            w: 956,
            h: 1140,
        };
        let tiles = vec![
            Tile {
                id: 1,
                cookie: 1,
                monitor: "M0".into(),
                rect: Rect {
                    x: 0,
                    y: 0,
                    w: 956,
                    h: 1140,
                },
                bound,
                os_frame: None,
                color: None,
                pinned: false,
                hidden: false,
                fullscreen: false,
                preview: false,
                cover: None,
            },
            Tile {
                id: 2,
                cookie: 2,
                monitor: "M0".into(),
                rect: new_slot,
                bound,
                os_frame: None,
                color: None,
                pinned: false,
                hidden: false,
                fullscreen: false,
                preview: false,
                cover: None,
            },
        ];
        let mut origins = HashMap::new();
        origins.insert(1, bound);
        let sprites = vec![planor::anim::Sprite {
            id: 2,
            effect: planor::anim::Effect::Open,
            from: Rect {
                x: 0,
                y: 0,
                w: 956,
                h: 1140,
            },
            to: new_slot,
            underneath: None,
        }];
        // Without holes, newborn can stage at its own slot behind neighbour 1's full-width frame-0 stand-in.
        assert_eq!(
            open_staging_rect(2, new_slot, "M0", bound, &tiles, &origins, &sprites, &[]),
            Some(new_slot)
        );
        // With an unmanaged popup hole over the right half, staging must move away from the hole.
        let hole = Rect {
            x: 1200,
            y: 200,
            w: 300,
            h: 300,
        };
        let staged = open_staging_rect(
            2,
            new_slot,
            "M0",
            bound,
            &tiles,
            &origins,
            &sprites,
            &[hole],
        );
        assert!(
            staged.is_some_and(|r| intersect(r, hole).is_none()
                && r.w == new_slot.w
                && r.h == new_slot.h),
            "staged newborn must never be exposed through an unmanaged overlay hole: {staged:?}"
        );
        // With holes blocking both halves, staging returns None rather than flashing through a hole.
        let holes = [
            hole,
            Rect {
                x: 200,
                y: 200,
                w: 300,
                h: 300,
            },
        ];
        assert_eq!(
            open_staging_rect(2, new_slot, "M0", bound, &tiles, &origins, &sprites, &holes),
            None
        );
    }

    #[test]
    fn parked_target_rect_for_monitor_never_overlaps_any_monitor_in_heterogeneous_topologies() {
        let topologies: &[(&str, Vec<Rect>)] = &[
            (
                "negative-left + primary + portrait-right",
                vec![
                    Rect {
                        x: -1920,
                        y: 0,
                        w: 1920,
                        h: 1080,
                    },
                    Rect {
                        x: 0,
                        y: 0,
                        w: 1920,
                        h: 1200,
                    },
                    Rect {
                        x: 1920,
                        y: -360,
                        w: 1080,
                        h: 1920,
                    },
                ],
            ),
            (
                "ultrawide stacked above narrower laptop",
                vec![
                    Rect {
                        x: 0,
                        y: -1440,
                        w: 3440,
                        h: 1440,
                    },
                    Rect {
                        x: 760,
                        y: 0,
                        w: 1920,
                        h: 1080,
                    },
                ],
            ),
            (
                "L-shaped 3-monitor",
                vec![
                    Rect {
                        x: 0,
                        y: 0,
                        w: 2560,
                        h: 1440,
                    },
                    Rect {
                        x: 2560,
                        y: 0,
                        w: 1920,
                        h: 1080,
                    },
                    Rect {
                        x: 0,
                        y: -1080,
                        w: 1920,
                        h: 1080,
                    },
                ],
            ),
        ];
        for (name, mons) in topologies {
            let park_x = mons.iter().map(|m| m.x + m.w).max().unwrap() + 1024;
            for &mon in mons {
                let bound = Rect {
                    h: mon.h - 48,
                    ..mon
                };
                let tile = Rect {
                    x: mon.x,
                    y: mon.y,
                    w: mon.w / 2,
                    h: bound.h,
                };
                let parked = parked_target_rect_for_monitor(park_x, tile, mon, bound, mons);
                assert!(
                    parked.y >= -32768 && parked.y + parked.h <= WIN32_COORD_LIMIT,
                    "{name}: parked y out of Win32 16-bit range: {parked:?}"
                );
                for &other in mons {
                    assert!(
                        intersect(parked, other).is_none(),
                        "{name}: parked rect {parked:?} overlapped monitor {other:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn three_window_simultaneous_resize_reflow_blits_stay_strict_one_to_one_without_overlap() {
        let clip = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1140,
        };
        let scenarios: &[(&str, Vec<(Rect, Rect)>)] = &[
            (
                "open 3rd window shrinks 2 existing tiles",
                vec![
                    (
                        Rect {
                            x: 0,
                            y: 0,
                            w: 957,
                            h: 1140,
                        },
                        Rect {
                            x: 0,
                            y: 0,
                            w: 636,
                            h: 1140,
                        },
                    ),
                    (
                        Rect {
                            x: 963,
                            y: 0,
                            w: 957,
                            h: 1140,
                        },
                        Rect {
                            x: 642,
                            y: 0,
                            w: 636,
                            h: 1140,
                        },
                    ),
                ],
            ),
            (
                "close middle of 3 windows grows left and shifts+grows right",
                vec![
                    (
                        Rect {
                            x: 0,
                            y: 0,
                            w: 636,
                            h: 1140,
                        },
                        Rect {
                            x: 0,
                            y: 0,
                            w: 957,
                            h: 1140,
                        },
                    ),
                    (
                        Rect {
                            x: 1284,
                            y: 0,
                            w: 636,
                            h: 1140,
                        },
                        Rect {
                            x: 963,
                            y: 0,
                            w: 957,
                            h: 1140,
                        },
                    ),
                ],
            ),
            (
                "border-resize middle of 3 expands middle while shrinking both neighbours",
                vec![
                    (
                        Rect {
                            x: 0,
                            y: 0,
                            w: 636,
                            h: 1140,
                        },
                        Rect {
                            x: 0,
                            y: 0,
                            w: 450,
                            h: 1140,
                        },
                    ),
                    (
                        Rect {
                            x: 642,
                            y: 0,
                            w: 636,
                            h: 1140,
                        },
                        Rect {
                            x: 456,
                            y: 0,
                            w: 1008,
                            h: 1140,
                        },
                    ),
                    (
                        Rect {
                            x: 1284,
                            y: 0,
                            w: 636,
                            h: 1140,
                        },
                        Rect {
                            x: 1470,
                            y: 0,
                            w: 450,
                            h: 1140,
                        },
                    ),
                ],
            ),
        ];
        for (label, pairs) in scenarios {
            for step in 0..=20 {
                let t = step as f64 / 20.0;
                let mut drawn_dsts: Vec<Rect> = Vec::new();
                for &(orig, fin) in pairs {
                    // Simulate Windows 11 DWM capture with (8,0) side insets + 8px bottom shadow.
                    let src_full = capture_visible_src_rect(
                        (orig.w + 16, orig.h + 8),
                        (orig.w, orig.h),
                        (8, 0),
                    );
                    assert_eq!((src_full.w, src_full.h), (orig.w, orig.h));
                    let cur = interpolate(orig, fin, t);
                    let Some(r_clip) = intersect(cur, clip) else {
                        continue;
                    };
                    let slices = resizing_blit_slices(cur, r_clip, src_full, (0, 0));
                    let needs_bg = resizing_tile_needs_backdrop(cur, r_clip, src_full);
                    assert_eq!(
                        needs_bg,
                        cur.w > src_full.w || cur.h > src_full.h,
                        "{label} step={step}: backdrop flag mismatch"
                    );
                    for (s, d) in slices {
                        assert_eq!((s.w, s.h), (d.w, d.h), "{label} step={step}: 1:1 broken");
                        assert!(
                            crate::flagger::check_proxy_aspect(s, d).is_none(),
                            "{label} step={step}: flagger flagged deformation"
                        );
                        assert!(s.x >= src_full.x && s.x + s.w <= src_full.x + src_full.w);
                        assert!(s.y >= src_full.y && s.y + s.h <= src_full.y + src_full.h);
                        drawn_dsts.push(d);
                    }
                }
                // No two concurrently resizing tiles may overlap on any frame.
                for i in 0..drawn_dsts.len() {
                    for j in (i + 1)..drawn_dsts.len() {
                        assert!(
                            intersect(drawn_dsts[i], drawn_dsts[j]).is_none(),
                            "{label} step={step}: resizing tiles overlapped: {:?} vs {:?}",
                            drawn_dsts[i],
                            drawn_dsts[j]
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn incident_73_drag_drop_keeps_focused_tile_on_top_and_prevents_black_gap() {
        let bound = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1140,
        };
        let paseo_dest = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1140,
        };
        let studio_orig = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1140,
        };
        let studio_dest = Rect {
            x: 1926,
            y: 0,
            w: 957,
            h: 1140,
        };

        // Outgoing unfocused studio64 (priority 0) MUST paint below focused dropped paseo (priority 2).
        assert_eq!(tile_paint_priority(studio_dest, bound, false), 0);
        assert_eq!(tile_paint_priority(paseo_dest, bound, false), 1);
        assert_eq!(tile_paint_priority(paseo_dest, bound, true), 2);
        assert!(
            tile_paint_priority(studio_dest, bound, false)
                < tile_paint_priority(paseo_dest, bound, true)
        );

        // During drag_reflow, studio64 leaving off-screen stays anchored at studio_orig underneath paseo.
        assert!(drag_reflow_anchor_outgoing(
            "drag_reflow",
            studio_orig,
            studio_dest,
            bound,
            true,
        ));
        // Normal scroll still slides outgoing tiles off-screen normally.
        assert!(!drag_reflow_anchor_outgoing(
            "scroll",
            studio_orig,
            studio_dest,
            bound,
            true,
        ));

        // Replay Incident #73 seq 87 (dropped left at x=-131) and seq 89 (dropped right at x=1493):
        // at every t in [0..1], the union of anchored studio64 + sliding paseo covers 100% of [0..1920]
        // (ZERO black gap) and paseo always paints on top.
        for drop_x in [-131i32, 1493] {
            let paseo_orig = Rect {
                x: drop_x,
                y: 0,
                w: 1920,
                h: 1140,
            };
            for step in 0..=20 {
                let t = step as f64 / 20.0;
                let paseo_cur = interpolate(paseo_orig, paseo_dest, t);
                let studio_cur = if t < 1. { studio_orig } else { studio_dest };
                let mut covered_l = bound.w;
                let mut covered_r = 0;
                for r in [studio_cur, paseo_cur] {
                    if let Some(c) = intersect(r, bound) {
                        covered_l = covered_l.min(c.x);
                        covered_r = covered_r.max(c.x + c.w);
                    }
                }
                assert_eq!(
                    (covered_l, covered_r),
                    (0, bound.w),
                    "drop_x={drop_x} step={step}: monitor must have zero black/empty gap"
                );
            }
        }
    }

    #[test]
    fn trim_rect_excluding_foreground_eliminates_dwm_thumb_overlap_and_black_gaps() {
        let bound = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1140,
        };
        // Incident #73 seq 89: studio64 anchored [0..1920], paseo sliding right->left [1092..1920].
        let fg = Rect {
            x: 1092,
            y: 0,
            w: 828,
            h: 1140,
        };
        let trimmed = trim_rect_excluding_foreground(bound, fg, true).unwrap();
        assert_eq!(
            trimmed,
            Rect {
                x: 0,
                y: 0,
                w: 1092,
                h: 1140
            }
        );
        assert!(
            intersect(trimmed, fg).is_none(),
            "zero overlap even for kind=0 DWM thumbs"
        );
        assert_eq!(
            trimmed.w + fg.w,
            bound.w,
            "100% coverage with zero black gap"
        );

        // Incident #73 seq 87: paseo sliding left->right [0..1789].
        let fg_l = Rect {
            x: 0,
            y: 0,
            w: 1789,
            h: 1140,
        };
        let trimmed_r = trim_rect_excluding_foreground(bound, fg_l, true).unwrap();
        assert_eq!(
            trimmed_r,
            Rect {
                x: 1789,
                y: 0,
                w: 131,
                h: 1140
            }
        );
        assert!(intersect(trimmed_r, fg_l).is_none());

        // Fully occluded at t=1.0 -> returns None (outgoing proxy not drawn at all).
        assert_eq!(trim_rect_excluding_foreground(bound, bound, true), None);

        // Portrait vertical drop: fg covers [600..1920] -> bg trimmed to [0..600].
        let pbound = Rect {
            x: 0,
            y: 0,
            w: 1080,
            h: 1920,
        };
        let pfg = Rect {
            x: 0,
            y: 600,
            w: 1080,
            h: 1320,
        };
        let ptrim = trim_rect_excluding_foreground(pbound, pfg, false).unwrap();
        assert_eq!(
            ptrim,
            Rect {
                x: 0,
                y: 0,
                w: 1080,
                h: 600
            }
        );
        assert!(intersect(ptrim, pfg).is_none());
    }
}

#[cfg(test)]
mod drag_opacity_tests {
    use super::{drag_only_opacity, drawn_window_opacity};

    /// Owner rule: only the dragged window uses `animation.drag_opacity`. Every other drawn window
    /// (moving neighbours, carried group members, stand-ins, sprites and other shadow copies) stays
    /// fully opaque for every drag kind and every scene action.
    #[test]
    fn only_the_dragged_window_uses_drag_opacity_for_every_drag_kind() {
        // Mouse click-drag, touchpad drag, group drag and tab tear-off: the dragged window is
        // translucent at the configured opacity, clamped to the documented 0.2 floor and 1.0 cap.
        assert!((drag_only_opacity(true, 0.85) - 0.85).abs() < 1e-6);
        assert_eq!(drag_only_opacity(true, 0.05), 0.2);
        assert_eq!(drag_only_opacity(true, 2.0), 1.0);
        // Every other window: opaque at any drag opacity, even at the 0.2 floor.
        for opacity in [0.2, 0.6, 0.85, 1.0, 2.0] {
            assert_eq!(drag_only_opacity(false, opacity), 1.0);
        }
        // Direct-manipulation scenes: even while dragging (drag_reflow) or scrolling, only the
        // dragged window is translucent; moving neighbours, carried group members and stand-ins are
        // fully opaque. Other actions are opaque for every window.
        for (action, dragged) in [
            ("drag_reflow", Some(101)),
            ("scroll", Some(101)),
            ("drag_reflow", None),
            ("scroll", None),
            ("open_close", Some(101)),
            ("minimize", Some(101)),
            ("fullscreen", Some(101)),
            ("resize", Some(101)),
            ("stack_switch", Some(101)),
            ("idle", Some(101)),
        ] {
            for id in [101, 102, 103] {
                for moving in [true, false] {
                    let expected = if moving && dragged == Some(id) {
                        0.85
                    } else {
                        1.0
                    };
                    assert!(
                        (drawn_window_opacity(id, dragged, 0.85, action, moving) - expected).abs()
                            < 1e-6,
                        "{action}: window {id} moving={moving} must be {expected}"
                    );
                }
            }
        }
        // Sprites representing other windows (open/close/minimize/restore/fullscreen) are opaque even
        // while a drag is active; the dragged window's own sprite would use drag_opacity.
        for effect in [
            planor::anim::Effect::Open,
            planor::anim::Effect::Close,
            planor::anim::Effect::Minimize,
            planor::anim::Effect::Restore,
            planor::anim::Effect::FullscreenEnter,
            planor::anim::Effect::FullscreenExit,
        ] {
            let from = planor::Rect {
                x: 0,
                y: 0,
                w: 900,
                h: 600,
            };
            let to = planor::Rect {
                x: 100,
                y: 0,
                w: 900,
                h: 600,
            };
            for action in [
                "drag_reflow",
                "scroll",
                "open_close",
                "minimize",
                "fullscreen",
            ] {
                let other = drawn_window_opacity(102, Some(101), 0.85, action, true);
                let frame = planor::anim::sample_with_opacity(effect, from, to, 0.4, other);
                assert_eq!(
                    frame.opacity, 1.0,
                    "{action}/{effect:?} of another window must stay opaque during a drag"
                );
                let dragged = drawn_window_opacity(101, Some(101), 0.85, action, true);
                let frame = planor::anim::sample_with_opacity(effect, from, to, 0.4, dragged);
                let expected = if matches!(
                    effect,
                    planor::anim::Effect::FullscreenEnter | planor::anim::Effect::FullscreenExit
                ) {
                    1.0
                } else {
                    0.85
                };
                assert!(
                    (frame.opacity - expected).abs() < 1e-6,
                    "{action}/{effect:?} of the dragged window must be {expected}"
                );
            }
        }
    }
}

#[cfg(test)]
mod placement_throttle_tests {
    use super::{PLACEMENT_RETRY, PlacementThrottle, landing_in_flight_for_epoch};
    use planor::Rect;
    use std::time::{Duration, Instant};

    fn portrait_rect(width: i32, dpi_scale_pct: i32) -> Rect {
        // Negative-X portrait monitor (1440x2560 at -1440,-1859) with a DPI-scaled visible frame.
        let w = width * dpi_scale_pct / 100;
        Rect {
            x: -1440,
            y: -1859,
            w,
            h: 2512,
        }
    }

    #[test]
    fn slow_app_identical_retry_is_coalesced_while_new_targets_and_interrupted_drags_are_immediate()
    {
        let mut throttle = PlacementThrottle::default();
        let t0 = Instant::now();
        let a = portrait_rect(720, 96);
        let b = portrait_rect(780, 96);
        let want = |items: Vec<(isize, Rect)>| items;

        assert_eq!(
            throttle.filter(&[(7, a)], t0, PLACEMENT_RETRY),
            want(vec![(7, a)]),
            "first target is always sent"
        );
        assert!(
            throttle
                .filter(&[(7, a)], t0 + Duration::from_millis(30), PLACEMENT_RETRY)
                .is_empty(),
            "same target within the retry window is not sent again to a slow app"
        );
        assert_eq!(
            throttle.filter(&[(7, b)], t0 + Duration::from_millis(40), PLACEMENT_RETRY),
            want(vec![(7, b)]),
            "a new resize target (next wheel notch or drag step) is sent immediately"
        );
        assert!(
            throttle
                .filter(&[(7, b)], t0 + Duration::from_millis(45), PLACEMENT_RETRY)
                .is_empty(),
            "duplicate overlay re-render for the new target is coalesced"
        );
        assert_eq!(
            throttle.filter(&[(7, a)], t0 + Duration::from_millis(50), PLACEMENT_RETRY),
            want(vec![(7, a)]),
            "returning to an earlier target after an interrupted drag/cancel is placed immediately"
        );
        assert!(
            throttle
                .filter(&[(7, a)], t0 + Duration::from_millis(100), PLACEMENT_RETRY)
                .is_empty(),
            "the repeated frame after the return is still coalesced"
        );
        assert_eq!(
            throttle.filter(&[(7, a)], t0 + Duration::from_millis(150), PLACEMENT_RETRY),
            want(vec![(7, a)]),
            "after the retry window a still-unmoved slow app gets the target again"
        );
    }

    #[test]
    fn a_landing_already_in_flight_skips_duplicate_sync_placements_for_that_epoch_only() {
        assert!(landing_in_flight_for_epoch(Some(33), 33));
        assert!(!landing_in_flight_for_epoch(Some(32), 33));
        assert!(!landing_in_flight_for_epoch(None, 33));
    }

    #[test]
    fn fast_apps_dpi_scaled_portrait_targets_and_distinct_windows_are_never_dropped() {
        let mut throttle = PlacementThrottle::default();
        let t0 = Instant::now();
        let at96 = portrait_rect(720, 96);
        let at120 = portrait_rect(720, 120);
        let at125 = portrait_rect(720, 125);
        // Two windows on the same monitor: per-window tracking keeps both.
        assert_eq!(
            throttle.filter(&[(11, at96), (12, at96)], t0, PLACEMENT_RETRY),
            vec![(11, at96), (12, at96)]
        );
        // A fast app answers within one refresh: a later step for one window is sent at once, and other windows
        // keep their own retry state.
        assert_eq!(
            throttle.filter(
                &[(11, at120)],
                t0 + Duration::from_millis(16),
                PLACEMENT_RETRY
            ),
            vec![(11, at120)],
            "a 200% fast step is immediate"
        );
        assert_eq!(
            throttle.filter(
                &[(12, at125)],
                t0 + Duration::from_millis(17),
                PLACEMENT_RETRY
            ),
            vec![(12, at125)],
            "a DPI-scaled target on the other window is independent"
        );
        assert!(
            throttle
                .filter(
                    &[(11, at120)],
                    t0 + Duration::from_millis(18),
                    PLACEMENT_RETRY
                )
                .is_empty()
        );
        throttle.clear();
        assert_eq!(
            throttle.filter(
                &[(11, at120)],
                t0 + Duration::from_millis(19),
                PLACEMENT_RETRY
            ),
            vec![(11, at120)],
            "clear_state resets the throttle (stop/start or device loss)"
        );
    }
}

#[cfg(test)]
mod source_retirement_tests {
    use super::{DropReaper, ReapOnDrop, retire_source};
    use std::{
        sync::{Arc, Mutex, mpsc},
        thread::{self, ThreadId},
        time::Duration,
    };

    type Log = Arc<Mutex<Vec<(&'static str, ThreadId)>>>;

    struct LoggedDrop {
        name: &'static str,
        log: Log,
        done: Option<mpsc::Sender<()>>,
    }
    impl Drop for LoggedDrop {
        fn drop(&mut self) {
            self.log
                .lock()
                .unwrap()
                .push((self.name, thread::current().id()));
            if let Some(done) = self.done.take() {
                let _ = done.send(());
            }
        }
    }

    #[test]
    fn retire_source_releases_picture_on_caller_thread_before_reaping_core() {
        let log: Log = Arc::default();
        let (tx, rx) = mpsc::channel();
        let reaper = DropReaper::new(1, "Planor.TestReap");
        let picture = (
            LoggedDrop {
                name: "bitmap",
                log: log.clone(),
                done: None,
            },
            LoggedDrop {
                name: "copy",
                log: log.clone(),
                done: None,
            },
        );
        let core = LoggedDrop {
            name: "core",
            log: log.clone(),
            done: Some(tx),
        };
        let caller = thread::current().id();
        retire_source(picture, core, &reaper);
        rx.recv_timeout(Duration::from_secs(5))
            .expect("retired core must be dropped by a reaper worker");
        let events = log.lock().unwrap();
        let names: Vec<&str> = events.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            names,
            ["bitmap", "copy", "core"],
            "the render-thread picture must be released, bitmap before its texture, before the core is reaped"
        );
        assert_eq!(events[0].1, caller, "bitmap must drop on the render thread");
        assert_eq!(events[1].1, caller, "copy must drop on the render thread");
        assert_ne!(
            events[2].1, caller,
            "WGC core must close off the render thread in the reaper"
        );
    }

    fn leaked_reaper(name: &'static str) -> &'static DropReaper<LoggedDrop> {
        Box::leak(Box::new(DropReaper::new(1, name)))
    }

    fn wait_log_len(log: &Log, n: usize) {
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while log.lock().unwrap().len() < n {
            assert!(
                std::time::Instant::now() < until,
                "expected {n} retired drops, saw {:?}",
                log.lock().unwrap()
            );
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn unclaimed_capture_deliveries_retire_cores_on_disconnect_and_send_failure() {
        let log: Log = Arc::default();
        let reaper = leaked_reaper("Planor.TestDeliveryReap");
        let caller = thread::current().id();

        // Receiver disconnect (render thread exits) with queued deliveries: whatever thread drops
        // the queued values, the cores must be retired through the reaper, never closed inline.
        let (tx, rx) = crossbeam_channel::unbounded::<ReapOnDrop<LoggedDrop>>();
        for name in ["queued1", "queued2"] {
            tx.send(ReapOnDrop::new(
                LoggedDrop {
                    name,
                    log: log.clone(),
                    done: None,
                },
                reaper,
            ))
            .unwrap();
        }
        drop(rx);
        drop(tx);
        wait_log_len(&log, 2);

        // Channel send failure after receiver disconnect: SendError owns the delivery until it is
        // dropped; that drop must retire the core through the reaper too.
        let (tx2, rx2) = crossbeam_channel::unbounded::<ReapOnDrop<LoggedDrop>>();
        drop(rx2);
        let err = tx2
            .send(ReapOnDrop::new(
                LoggedDrop {
                    name: "send_failed",
                    log: log.clone(),
                    done: None,
                },
                reaper,
            ))
            .unwrap_err();
        drop(err);
        wait_log_len(&log, 3);

        let events = log.lock().unwrap();
        let names: Vec<&str> = events.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            names,
            ["queued1", "queued2", "send_failed"],
            "all unclaimed deliveries must be dropped by reaper workers"
        );
        for (name, thread_id) in events.iter() {
            assert_ne!(
                *thread_id, caller,
                "unclaimed delivery {name} was dropped on the posting thread instead of the reaper"
            );
        }
    }

    #[test]
    fn claimed_capture_delivery_is_released_on_the_owner_thread() {
        let log: Log = Arc::default();
        let reaper = leaked_reaper("Planor.TestClaimReap");
        let caller = thread::current().id();
        let mut wrapper = ReapOnDrop::new(
            LoggedDrop {
                name: "claimed",
                log: log.clone(),
                done: None,
            },
            reaper,
        );
        let claimed = wrapper.take().expect("claimed value");
        drop(wrapper);
        assert!(
            log.lock().unwrap().is_empty(),
            "a claimed delivery must not be handed to the reaper"
        );
        drop(claimed);
        let events = log.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "claimed");
        assert_eq!(events[0].1, caller, "the owner drops the claimed value");
    }

    #[test]
    fn source_done_channel_wraps_pending_cores_in_reap_on_drop() {
        let source = include_str!("render.rs").replace("\r\n", "\n");
        assert!(
            source.contains("type SourceDone = SourceDelivery;"),
            "the capture completion channel must carry SourceDelivery wrappers"
        );
        let delivery = struct_body(&source, "struct SourceDelivery {\n");
        assert!(
            delivery.contains("ReapOnDrop<SourceCore>"),
            "SourceDelivery must own an unclaimed core through ReapOnDrop<SourceCore>"
        );
        let capture_thread = source
            .find("for (mon, generation, key, device) in source_jobs")
            .expect("capture worker loop");
        let send = &source[capture_thread..];
        assert!(
            send.starts_with("for (mon, generation, key, device) in source_jobs")
                && send.contains("SourceDelivery::new(")
                && send.contains("source_done_tx.send(delivery)"),
            "the capture worker must wrap a source before sending and drop it on send failure"
        );
    }

    fn struct_body<'a>(source: &'a str, header: &str) -> &'a str {
        let start = source
            .find(header)
            .unwrap_or_else(|| panic!("missing `{header}`"))
            + header.len();
        let rest = &source[start..];
        let end = rest.find("\n}").expect("unterminated struct");
        &rest[..end]
    }

    #[test]
    fn source_core_holds_no_direct2d_or_texture_and_source_retires_picture_first() {
        // Windows checkouts can use CRLF even when the committed source uses LF.
        let source = include_str!("render.rs").replace("\r\n", "\n");
        assert!(
            source.contains("D2D1_FACTORY_TYPE_SINGLE_THREADED"),
            "the Direct2D factory is single-threaded: its bitmaps must stay on the render thread"
        );
        let core = struct_body(&source, "struct SourceCore {\n");
        for forbidden in ["ID2D1", "ID3D11Texture2D", "IDXGISurface", "bitmap", "copy"] {
            assert!(
                !core.contains(forbidden),
                "SourceCore is reaped off the render thread and must not own `{forbidden}`"
            );
        }
        let reaper = source
            .find("static CAPTURE_REAPER: OnceLock<DropReaper<SourceCore>>")
            .expect("the capture reaper takes SourceCore only");
        assert!(
            source[reaper..].starts_with("static CAPTURE_REAPER: OnceLock<DropReaper<SourceCore>>")
        );
        let owned = struct_body(&source, "struct Source {\n");
        assert!(owned.contains("bitmap: Option<ID2D1Bitmap1>"));
        assert!(owned.contains("copy: Option<ID3D11Texture2D>"));
        assert!(owned.contains("ManuallyDrop<SourceCore>"));
        let drop = struct_body(&source, "impl Drop for Source {\n");
        let bitmap = drop.find("self.bitmap.take()").expect("bitmap taken out");
        let copy = drop.find("self.copy.take()").expect("copy taken out");
        let core = drop
            .find("ManuallyDrop::take(&mut self.core)")
            .expect("core taken out");
        let retire = drop.find("retire_source(").expect("retire_source used");
        assert!(
            bitmap < copy && copy < core && core < retire,
            "Drop for Source must take bitmap and copy before the core, then retire the picture before the core"
        );
        assert_eq!(
            drop.matches("capture_reaper()").count(),
            1,
            "the core is handed to the capture reaper once, after the picture is released"
        );
    }
}

#[cfg(test)]
mod open_gate_and_theme_refresh_tests {
    use super::{
        AppearingFrame, OPEN_NATIVE_PLACEHOLDER_MAX_MS, open_native_placeholder,
        validate_appearing_frame,
    };
    use planor::Rect;
    use planor::anim::Effect;

    /// The blank probe runs before the dimension check: a frame that would confirm a paint and is
    /// both pure black and wrong-size is reported as blank and confirms nothing, so the next
    /// full-size black frame is still probed.
    #[test]
    fn appearing_frame_gate_probes_blank_before_size_and_confirms_only_a_passing_frame() {
        assert_eq!(
            validate_appearing_frame(true, true, true),
            AppearingFrame::Blank,
            "the blank probe runs first for a frame that would confirm a paint"
        );
        assert_eq!(
            validate_appearing_frame(true, true, false),
            AppearingFrame::Blank
        );
        assert_eq!(
            validate_appearing_frame(true, false, true),
            AppearingFrame::WrongSize
        );
        // A frame that would not confirm a paint still cannot be drawn at the wrong size.
        assert_eq!(
            validate_appearing_frame(false, true, true),
            AppearingFrame::WrongSize
        );
        assert_eq!(
            validate_appearing_frame(false, true, false),
            AppearingFrame::Draw {
                confirm_paint: false
            },
            "a confirmed window keeps showing later black frames"
        );
        assert_eq!(
            validate_appearing_frame(false, false, false),
            AppearingFrame::Draw {
                confirm_paint: false
            }
        );
        for (blank, wrong_size) in [(false, false)] {
            assert_eq!(
                validate_appearing_frame(true, blank, wrong_size),
                AppearingFrame::Draw {
                    confirm_paint: true
                },
                "only a nonblank, right-size frame confirms the first paint"
            );
        }
    }

    #[test]
    fn open_placeholder_tolerates_a_grazing_staging_rect_and_clips_negative_origins() {
        let host = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1200,
        };
        let native = Rect {
            x: 133,
            y: 100,
            w: 1602,
            h: 1026,
        };
        let staged = Rect {
            x: 6,
            y: 0,
            w: 957,
            h: 1200,
        };
        // The window is only near its staging rect (within 2 px), not exactly on it: it already
        // hides behind a covering stand-in, so no card is painted.
        let near = Rect {
            x: staged.x + 2,
            ..staged
        };
        assert_eq!(
            open_native_placeholder(Effect::Open, false, Some(staged), Some(near), host, 40),
            None
        );
        // Three pixels off the staging rect is a different placement: the native frame shows.
        let off = Rect {
            x: staged.x + 3,
            ..staged
        };
        assert_eq!(
            open_native_placeholder(Effect::Open, false, Some(staged), Some(off), host, 40),
            Some(off)
        );
        // A negative-origin monitor clips the card on its leading and top edges too.
        let left_host = Rect {
            x: -1440,
            y: -1859,
            w: 1440,
            h: 2560,
        };
        let spilling_left = Rect {
            x: -1500,
            y: -1800,
            w: 600,
            h: 400,
        };
        assert_eq!(
            open_native_placeholder(
                Effect::Open,
                false,
                None,
                Some(spilling_left),
                left_host,
                40
            ),
            Some(Rect {
                x: -1440,
                y: -1800,
                w: 540,
                h: 400
            })
        );
        // One millisecond past the 600 ms bound the card is gone for good.
        assert_eq!(
            open_native_placeholder(
                Effect::Open,
                false,
                None,
                Some(native),
                host,
                OPEN_NATIVE_PLACEHOLDER_MAX_MS + 1
            ),
            None
        );
    }

    /// The placeholder card palette is cached on the surface and refreshed at most once a second
    /// while drawing, together with the theme and accent, so a theme switch reaches the next
    /// card or cue without a registry read on every frame.
    #[test]
    fn surface_caches_theme_and_refreshes_palette_at_most_once_a_second() {
        let source = include_str!("render.rs").replace("\r\n", "\n");
        let new = source
            .find("cover_palette: crate::theme::system_cover_palette(),")
            .expect("Surface::new caches the placeholder palette");
        let new_head = &source[new.saturating_sub(400)..new + 120];
        assert!(
            new_head.contains("dark: crate::theme::system_is_dark(),")
                && new_head.contains("accent: crate::theme::accent_color(),")
                && new_head.contains("dark_at: Instant::now(),"),
            "Surface::new caches dark, accent, cover_palette and the refresh instant together"
        );
        let gate = "if self.dark_at.elapsed() >= Duration::from_secs(1) {";
        let at = source
            .find(gate)
            .expect("the theme refresh is gated to at most once a second");
        let close = source[at..]
            .find("\n                }\n")
            .expect("unterminated refresh block");
        let block = &source[at..at + close];
        for needed in [
            "self.dark = crate::theme::system_is_dark();",
            "self.accent = crate::theme::accent_color();",
            "self.cover_palette = crate::theme::system_cover_palette();",
            "self.dark_at = Instant::now();",
        ] {
            assert!(block.contains(needed), "refresh block misses `{needed}`");
        }
        assert!(
            block.matches("system_cover_palette()").count() == 1,
            "the palette is read once per refresh, not per frame"
        );
        let after = &source[at + close..];
        assert!(
            after[..after.len().min(120)].contains("let cover_palette = self.cover_palette;"),
            "the draw uses the cached palette after the refresh"
        );
    }
}

#[cfg(test)]
mod source_delivery_claim_tests {
    use super::SourceDelivery;

    fn delivery(
        made: Option<std::result::Result<super::ReapOnDrop<super::SourceCore>, String>>,
    ) -> SourceDelivery {
        SourceDelivery {
            mon: "MON0".into(),
            generation: 7,
            key: (42, 0),
            ms: 12,
            made,
        }
    }

    /// A failed capture creation travels as an error, and a delivery can be claimed only once.
    #[test]
    fn source_delivery_reports_creation_failure_and_rejects_a_second_claim() {
        let mut failed =
            SourceDelivery::new("MON0".into(), 7, (42, 0), Err("no device".into()), 12);
        assert_eq!(failed.mon, "MON0");
        assert_eq!(failed.generation, 7);
        assert_eq!(failed.key, (42, 0));
        assert_eq!(failed.take_result().err().as_deref(), Some("no device"));
        assert_eq!(
            failed.take_result().err().as_deref(),
            Some("capture result already claimed"),
            "an error delivery is claimed once"
        );
        let mut none = delivery(None);
        assert_eq!(
            none.take_result().err().as_deref(),
            Some("capture result already claimed")
        );
        // A delivery whose wrapper was taken before the claim owns nothing to retire.
        let mut empty_ok = delivery(Some(Err("worker error".into())));
        assert_eq!(
            empty_ok.take_result().err().as_deref(),
            Some("worker error")
        );
        assert!(empty_ok.made.is_none());
    }
}

#[cfg(test)]
mod reaper_resilience_tests {
    use super::{DropReaper, ReapOnDrop};
    use std::{
        sync::{Arc, Mutex, mpsc},
        thread::{self, ThreadId},
        time::Duration,
    };

    type Log = Arc<Mutex<Vec<(&'static str, ThreadId)>>>;

    struct LoggedDrop {
        name: &'static str,
        log: Log,
        done: Option<mpsc::Sender<()>>,
    }
    impl Drop for LoggedDrop {
        fn drop(&mut self) {
            self.log
                .lock()
                .unwrap()
                .push((self.name, thread::current().id()));
            if let Some(done) = self.done.take() {
                let _ = done.send(());
            }
        }
    }

    enum ReaperItem {
        Panic,
        Mark(mpsc::Sender<ThreadId>),
    }
    impl Drop for ReaperItem {
        fn drop(&mut self) {
            match self {
                ReaperItem::Panic => panic!("drop panics in the reaper"),
                ReaperItem::Mark(tx) => {
                    let _ = tx.send(thread::current().id());
                }
            }
        }
    }

    #[test]
    fn reaper_worker_survives_a_panicking_drop_and_continues_with_later_handles() {
        let (tx, rx) = mpsc::channel();
        let reaper = DropReaper::new(1, "Planor.TestPanicReap");
        let caller = thread::current().id();
        reaper.retire(ReaperItem::Panic);
        reaper.retire(ReaperItem::Mark(tx));
        let worker = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the worker must drop later handles after a panicking drop");
        assert_ne!(
            worker, caller,
            "the later handle is still retired off the calling thread"
        );
    }

    #[test]
    fn reaper_with_zero_requested_threads_still_reaps_off_the_caller() {
        let log: Log = Arc::default();
        let (tx, rx) = mpsc::channel();
        let reaper = DropReaper::new(0, "Planor.TestZeroReap");
        let caller = thread::current().id();
        reaper.retire(LoggedDrop {
            name: "zero",
            log: log.clone(),
            done: Some(tx),
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("at least one reaper worker must exist");
        let events = log.lock().unwrap();
        assert_eq!(events[0].0, "zero");
        assert_ne!(events[0].1, caller);
    }

    /// A reaper whose receiver is gone must forget the handle instead of closing a blocking WGC
    /// object on the calling thread.
    #[test]
    fn closed_reaper_channel_forgets_the_handle_instead_of_dropping_it_inline() {
        let (tx, rx) = crossbeam_channel::unbounded::<LoggedDrop>();
        drop(rx);
        let reaper = DropReaper { tx };
        let log: Log = Arc::default();
        reaper.retire(LoggedDrop {
            name: "forgotten",
            log: log.clone(),
            done: None,
        });
        assert!(
            log.lock().unwrap().is_empty(),
            "retire must not drop the handle on the calling thread when no worker takes it"
        );
    }

    #[test]
    fn reap_on_drop_leaves_a_claimed_value_to_its_owner() {
        let log: Log = Arc::default();
        let reaper: &'static DropReaper<LoggedDrop> =
            Box::leak(Box::new(DropReaper::new(1, "Planor.TestOwnerReap")));
        let caller = thread::current().id();
        let mut wrapper = ReapOnDrop::new(
            LoggedDrop {
                name: "owner",
                log: log.clone(),
                done: None,
            },
            reaper,
        );
        let owned = wrapper.take().expect("value");
        // The wrapper now owns nothing: dropping it after the value was claimed is a no-op.
        drop(wrapper);
        assert!(log.lock().unwrap().is_empty());
        drop(owned);
        let events = log.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].1, caller,
            "the owner thread drops the claimed core"
        );
    }
}
