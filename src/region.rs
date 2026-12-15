//! Off-thread parked-window hiding-region operations.
//!
//! `SetWindowRgn` sends a cross-thread message and blocks until the target window's UI thread
//! pumps messages. A hung app therefore blocks any thread that calls it. The render and daemon
//! paths only enqueue an intent here; a bounded pool of four worker threads owns every region
//! syscall, one in-flight operation per HWND at a time, so a hung window can pin only one worker
//! and is deferred with backoff instead of getting a new thread. Requests for one HWND coalesce to
//! the latest intent and never wait for a mutex held across a syscall.
//!
//! Ownership is carried as a monotonic token stored in `Planor.Parked.HidingRegion`, plus a 64-bit
//! hash of the normalized hiding-region rectangles stored in `Planor.Parked.RegionHash`. Install
//! order is hash property, marker property, then `SetWindowRgn`, so a crash at any step can never
//! leave a Planor region without its marker. Clear order is `SetWindowRgn(NULL)`, remove the
//! marker, then remove the hash.
//!
//! Automatic clears require an in-process ownership token tracked by this coordinator, a matching
//! marker property AND a matching region hash. A marker without a hash (legacy), a marker from
//! another process, or a mismatched region is never cleared automatically: a mismatch removes only
//! our properties and keeps the app's region. The startup sweep reports legacy markers and the
//! user-confirmed `planor repair-regions --confirm` command clears them.
//!
//! Residual risk accepted by the owner: an app can install its own region in the microsecond gap
//! between our `GetWindowRgn` check and `SetWindowRgn`, or install an identical region shape. Win32
//! has no atomic check-and-set for another process's window region. The probe/hash/token sequence
//! narrows the race; it cannot prove ownership of an identical shape.
use crossbeam_channel::{Receiver, Sender, TryRecvError, unbounded};
use planor::Rect;
use std::collections::{HashMap, HashSet};
#[cfg(test)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use windows_sys::Win32::{
    Foundation::RECT as WinRect,
    Graphics::Gdi::{
        CombineRgn, CreateRectRgn, DeleteObject, GetRegionData, GetWindowRgn, RDH_RECTANGLES,
        RGN_DIFF, RGNDATA, RGNDATAHEADER, SetWindowRgn,
    },
    UI::WindowsAndMessaging::{GetPropW, RemovePropW, SetPropW},
};

pub(crate) type RegionToken = u64;
const PARKED_REGION_PROP: &str = "Planor.Parked.HidingRegion";
const PARKED_REGION_HASH_PROP: &str = "Planor.Parked.RegionHash";

/// Bounded worker pool size: spawned once per coordinator, never grown for a hung window.
pub(crate) const REGION_WORKER_LIMIT: usize = 4;
/// Delay before a timed-out window is dispatched again (hung-window backoff).
const DEFER_BACKOFF: Duration = Duration::from_millis(120);
/// Bounded responsiveness probe before an install (WM_NULL, SMTO_ABORTIFHUNG|SMTO_BLOCK).
const INSTALL_PROBE_MS: u32 = 100;

/// Window property name marking a hiding region Planor set as a parked-window region.
pub(crate) fn parked_region_tag() -> Vec<u16> {
    crate::wide(PARKED_REGION_PROP)
}

/// Window property name holding the hash of the hiding-region rectangle list.
pub(crate) fn parked_region_hash_tag() -> Vec<u16> {
    crate::wide(PARKED_REGION_HASH_PROP)
}

static REGION_TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

/// Next ownership token. The process id in the high bits keeps a token from a previous Planor
/// process (or a plain legacy marker value) from matching a token of this process.
pub(crate) fn next_region_token() -> RegionToken {
    let seq = REGION_TOKEN_SEQ.fetch_add(1, Ordering::Relaxed) & 0xFFFF_FFFF;
    ((std::process::id() as u64) << 32) | seq
}

fn is_local_token(token: RegionToken) -> bool {
    (token >> 32) as u32 == std::process::id()
}

fn marker_value(id: isize) -> Option<RegionToken> {
    unsafe {
        let p = GetPropW(id as _, parked_region_tag().as_ptr());
        (!p.is_null()).then_some(p as usize as RegionToken)
    }
}

fn stored_hash_value(id: isize) -> Option<u64> {
    unsafe {
        let p = GetPropW(id as _, parked_region_hash_tag().as_ptr());
        (!p.is_null()).then_some(p as usize as u64)
    }
}

/// Whether `id` currently carries Planor's parked-hiding-region marker. A property read, not a
/// cross-thread message, so an unmarked application region is never queued for clearing.
pub(crate) fn has_parked_region(id: isize) -> bool {
    marker_value(id).is_some()
}

/// Geometry of a Planor hiding region: the whole window minus every monitor cut.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RegionShape {
    pub outer: Rect,
    pub bounds: Vec<Rect>,
}

/// The region Planor believes it currently owns on one window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OwnedRegion {
    pub token: RegionToken,
    pub shape: RegionShape,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RegionOutcome {
    Installed,
    Cleared,
    /// The marker matched Planor's token, but the window region is no longer Planor's shape (the
    /// app replaced it after the marker was set). The app region stays; Planor's properties are
    /// released.
    PreservedApp,
    /// No Planor marker was present; there was nothing to clear.
    NoMarker,
    /// The marker belongs to a different token; nothing was changed.
    StaleToken,
    /// A syscall or property operation failed; state was kept for a retry.
    Failed,
    /// Ownership state is uncertain (property/syscall failure or legacy marker without hash).
    /// Ownership and the journal entry are retained; never treated as "no owner".
    Unknown,
    /// A newer request replaced this one before a worker ran it.
    Superseded,
}

impl RegionOutcome {
    fn clear_confirmed(self) -> bool {
        matches!(self, Self::Cleared | Self::PreservedApp | Self::NoMarker)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InstallOutcome {
    Installed,
    /// Existing app/foreign region (or a same-process marker whose current region hash no longer
    /// matches) was kept; the window must park far away and gets no Planor region.
    PreservedApp,
    /// The bounded responsiveness probe failed (hung/starting window): install dropped.
    ProbeFailed,
    /// Install failed or rollback was uncertain; the coordinator keeps ownership in Unknown.
    Failed,
}

pub(crate) trait RegionBackend: Send + Sync + 'static {
    fn install_region(&self, id: isize, token: RegionToken, shape: &RegionShape) -> InstallOutcome;
    /// Clear a hiding region owned by this process. `owner` is the coordinator's proof; the
    /// backend verifies marker token, stored hash and current region hash before changing anything.
    fn clear_region(&self, id: isize, owner: &OwnedRegion) -> RegionOutcome;
    /// Clear a Planor-marked region without an ownership proof. ONLY the user-confirmed
    /// `planor repair-regions --confirm` command calls this; no automatic path may call it.
    fn clear_marked_region(&self, id: isize) -> RegionOutcome;
}

fn build_region(shape: &RegionShape) -> windows_sys::Win32::Graphics::Gdi::HRGN {
    unsafe {
        let rgn = CreateRectRgn(0, 0, shape.outer.w.max(1), shape.outer.h.max(1));
        if rgn.is_null() {
            return rgn;
        }
        for m in &shape.bounds {
            let cut = CreateRectRgn(
                m.x - shape.outer.x,
                m.y - shape.outer.y,
                m.x + m.w - shape.outer.x,
                m.y + m.h - shape.outer.y,
            );
            if !cut.is_null() {
                CombineRgn(rgn, rgn, cut, RGN_DIFF);
                DeleteObject(cut as _);
            }
        }
        rgn
    }
}

fn fnv_mix(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= b as u64;
        *h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
}

/// 64-bit FNV-1a hash of the normalized (sorted, non-empty) rectangles of a GDI region.
fn region_hash_from_rgn(rgn: windows_sys::Win32::Graphics::Gdi::HRGN) -> Option<u64> {
    unsafe {
        let size = GetRegionData(rgn, 0, std::ptr::null_mut());
        if size == 0 {
            return None;
        }
        let words = (size as usize).div_ceil(4);
        let mut buf = vec![0u32; words];
        let got = GetRegionData(rgn, size, buf.as_mut_ptr() as *mut RGNDATA);
        if got == 0 || got > size {
            return None;
        }
        let data = buf.as_ptr() as *const u8;
        let header = data as *const RGNDATAHEADER;
        let rdh = *header;
        if rdh.iType != RDH_RECTANGLES {
            return None;
        }
        let count = rdh.nCount as usize;
        if (size as usize)
            < std::mem::size_of::<RGNDATAHEADER>()
                .saturating_add(count * std::mem::size_of::<WinRect>())
        {
            return None;
        }
        let rects_ptr = data.add(std::mem::size_of::<RGNDATAHEADER>()) as *const WinRect;
        let mut rects: Vec<(i32, i32, i32, i32)> = Vec::with_capacity(count);
        for i in 0..count {
            let r = *rects_ptr.add(i);
            if r.right > r.left && r.bottom > r.top {
                rects.push((r.left, r.top, r.right, r.bottom));
            }
        }
        rects.sort_unstable();
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        fnv_mix(&mut h, &(rects.len() as u32).to_le_bytes());
        for (l, t, r, b) in rects {
            fnv_mix(&mut h, &l.to_le_bytes());
            fnv_mix(&mut h, &t.to_le_bytes());
            fnv_mix(&mut h, &r.to_le_bytes());
            fnv_mix(&mut h, &b.to_le_bytes());
        }
        Some(h.max(1))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CurrentRegion {
    NoRegion,
    Hash(u64),
    Error,
}

fn current_region_hash(id: isize) -> CurrentRegion {
    unsafe {
        let probe = CreateRectRgn(0, 0, 1, 1);
        if probe.is_null() {
            return CurrentRegion::Error;
        }
        let kind = GetWindowRgn(id as _, probe);
        if kind == 0 {
            DeleteObject(probe as _);
            return CurrentRegion::NoRegion;
        }
        let hash = region_hash_from_rgn(probe);
        DeleteObject(probe as _);
        match hash {
            Some(h) => CurrentRegion::Hash(h),
            None => CurrentRegion::Error,
        }
    }
}

fn shape_hash(shape: &RegionShape) -> Option<u64> {
    let rgn = build_region(shape);
    if rgn.is_null() {
        return None;
    }
    let hash = region_hash_from_rgn(rgn);
    unsafe { DeleteObject(rgn as _) };
    hash
}

fn set_prop(id: isize, tag: &[u16], value: usize) -> bool {
    unsafe { SetPropW(id as _, tag.as_ptr(), value as _) != 0 }
}

fn remove_prop_checked(id: isize, tag: &[u16]) -> bool {
    unsafe {
        if GetPropW(id as _, tag.as_ptr()).is_null() {
            return true;
        }
        !RemovePropW(id as _, tag.as_ptr()).is_null()
    }
}

fn remove_marker_if_token(id: isize, token: RegionToken) -> bool {
    if marker_value(id) != Some(token) {
        return false;
    }
    remove_prop_checked(id, &parked_region_tag())
}

fn remove_hash_if_value(id: isize, hash: u64) -> bool {
    if stored_hash_value(id) != Some(hash) {
        return false;
    }
    remove_prop_checked(id, &parked_region_hash_tag())
}

/// Roll back our install properties after a failed install, only while they still hold our
/// token/hash (an app that replaced them keeps its own). If `previous` holds an owned park's
/// marker/hash (a failed repark whose SetWindowRgn left the old region in place), restore those
/// properties instead so a Planor region never remains without its marker/hash.
fn rollback_install_props(
    id: isize,
    token: RegionToken,
    hash: u64,
    previous: Option<(RegionToken, u64)>,
) -> bool {
    if marker_value(id) != Some(token) {
        return true;
    }
    let hash_tag = parked_region_hash_tag();
    let marker_tag = parked_region_tag();
    match previous {
        Some((old_marker, old_hash)) => {
            let hash_ok = set_prop(id, &hash_tag, old_hash as usize)
                || stored_hash_value(id) == Some(old_hash);
            let marker_ok = set_prop(id, &marker_tag, old_marker as usize)
                || marker_value(id) == Some(old_marker);
            hash_ok && marker_ok
        }
        None => {
            let marker_ok = remove_marker_if_token(id, token);
            let hash_ok = remove_hash_if_value(id, hash);
            marker_ok && hash_ok
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExistingRegion {
    /// No region (or only our previous owned region with matching hash): install may proceed.
    Installable,
    /// An app/foreign region (or a same-process marker whose current region hash differs) must be
    /// kept; park the window far away instead.
    Preserve,
    /// Could not read/rollback state; retain ownership as Unknown.
    Fail,
}

fn precheck_existing_region(id: isize, cleanup_own_mismatch: bool) -> ExistingRegion {
    if let Some(m) = marker_value(id) {
        if !is_local_token(m) {
            // Legacy marker value or another Planor process: NEVER cleared automatically.
            return ExistingRegion::Preserve;
        }
        let Some(stored) = stored_hash_value(id) else {
            // Marker without hash (legacy): never cleared or overwritten automatically.
            return ExistingRegion::Preserve;
        };
        match current_region_hash(id) {
            CurrentRegion::Error => ExistingRegion::Fail,
            CurrentRegion::NoRegion => {
                // Marker+hash but no region: stale partial state from this process. Remove only our
                // properties and park far away.
                if cleanup_own_mismatch
                    && (!remove_marker_if_token(id, m) || !remove_hash_if_value(id, stored))
                {
                    return ExistingRegion::Fail;
                }
                ExistingRegion::Preserve
            }
            CurrentRegion::Hash(cur) if cur != stored => {
                // Another process/app replaced the region after our marker: remove only our marker
                // and hash, keep the app region, park far away.
                if cleanup_own_mismatch
                    && (!remove_marker_if_token(id, m) || !remove_hash_if_value(id, stored))
                {
                    return ExistingRegion::Fail;
                }
                ExistingRegion::Preserve
            }
            CurrentRegion::Hash(_) => ExistingRegion::Installable,
        }
    } else {
        match current_region_hash(id) {
            CurrentRegion::Error => ExistingRegion::Fail,
            CurrentRegion::NoRegion => {
                if cleanup_own_mismatch && stored_hash_value(id).is_some() {
                    if !remove_prop_checked(id, &parked_region_hash_tag()) {
                        return ExistingRegion::Fail;
                    }
                }
                ExistingRegion::Installable
            }
            CurrentRegion::Hash(_) => ExistingRegion::Preserve,
        }
    }
}

/// Preflight for `prepare_move_inner`: can this window be parked behind a Planor region right now?
/// A window that fails the 100 ms responsiveness probe, already has an unmarked/foreign region, or
/// carries a legacy marker is not installable and parks far away instead. Own stale marker+hash
/// properties whose region no longer matches are cleaned (properties only, app region kept).
pub(crate) fn can_region_park(id: isize) -> bool {
    if is_fenced(id) {
        return false;
    }
    // Probe uses the same 100 ms bounded WM_NULL check as install.
    if !crate::win32::responds_within(id, INSTALL_PROBE_MS) {
        return false;
    }
    matches!(
        precheck_existing_region(id, true),
        ExistingRegion::Installable
    )
}

struct Win32RegionOps;

impl RegionBackend for Win32RegionOps {
    fn install_region(&self, id: isize, token: RegionToken, shape: &RegionShape) -> InstallOutcome {
        // A hung window never gets a new region: bounded probe right before any property change.
        if !crate::win32::responds_within(id, INSTALL_PROBE_MS) {
            return InstallOutcome::ProbeFailed;
        }
        // Precheck: keep an unmarked app region, a legacy/foreign marker, or a same-process marker
        // whose current region hash differs from its stored hash; park far away instead.
        match precheck_existing_region(id, true) {
            ExistingRegion::Fail => return InstallOutcome::Failed,
            ExistingRegion::Preserve => return InstallOutcome::PreservedApp,
            ExistingRegion::Installable => {}
        }
        let Some(hash) = shape_hash(shape) else {
            return InstallOutcome::Failed;
        };
        // Remember an owned park's marker/hash (repark) so a failed install can restore them
        // instead of leaving the old Planor region without properties.
        let previous = marker_value(id)
            .filter(|m| is_local_token(*m))
            .and_then(|m| stored_hash_value(id).map(|h| (m, h)));
        let hash_tag = parked_region_hash_tag();
        let marker_tag = parked_region_tag();
        // Install order: hash property, marker property, then SetWindowRgn. A crash at any step
        // leaves no Planor region without its marker.
        if !set_prop(id, &hash_tag, hash as usize) {
            let rolled_back = match previous {
                Some((_, old_hash)) => {
                    set_prop(id, &hash_tag, old_hash as usize)
                        || stored_hash_value(id) == Some(old_hash)
                }
                None => remove_prop_checked(id, &hash_tag),
            };
            if !rolled_back {
                crate::diag::trace(format!(
                    "region install: hash property rollback failed for hwnd {id:#x}"
                ));
            }
            return InstallOutcome::Failed;
        }
        if !set_prop(id, &marker_tag, token as usize) {
            let rolled_back = match previous {
                Some((_, old_hash)) => {
                    set_prop(id, &hash_tag, old_hash as usize)
                        || stored_hash_value(id) == Some(old_hash)
                }
                None => remove_hash_if_value(id, hash),
            };
            if !rolled_back {
                crate::diag::trace(format!(
                    "region install: marker SetProp failed and hash rollback failed for hwnd {id:#x}"
                ));
            }
            return InstallOutcome::Failed;
        }
        let rgn = build_region(shape);
        if rgn.is_null() {
            let rolled_back = rollback_install_props(id, token, hash, previous);
            if !rolled_back {
                crate::diag::trace(format!(
                    "region install: region build failed and property rollback incomplete for hwnd {id:#x}"
                ));
            }
            return InstallOutcome::Failed;
        }
        if unsafe { SetWindowRgn(id as _, rgn, 0) } == 0 {
            unsafe { DeleteObject(rgn as _) };
            // SetWindowRgn failure removes only our properties, and only if they still hold our
            // token/hash (an app that replaced them keeps its own); a failed repark restores the
            // previous owned marker/hash because the old region is still in place.
            let rolled_back = rollback_install_props(id, token, hash, previous);
            if !rolled_back {
                crate::diag::trace(format!(
                    "region install: SetWindowRgn failed and property rollback incomplete for hwnd {id:#x}"
                ));
            }
            return InstallOutcome::Failed;
        }
        InstallOutcome::Installed
    }

    fn clear_region(&self, id: isize, owned: &OwnedRegion) -> RegionOutcome {
        let Some(marker) = marker_value(id) else {
            // No marker. Remove an orphan hash of our shape if present; never touch the region.
            if let Some(h) = stored_hash_value(id) {
                if Some(h) == shape_hash(&owned.shape)
                    && !remove_prop_checked(id, &parked_region_hash_tag())
                {
                    return RegionOutcome::Failed;
                }
            }
            return RegionOutcome::NoMarker;
        };
        if marker != owned.token {
            // Another park/process owns the marker (including legacy tokens): never touch it.
            return RegionOutcome::StaleToken;
        }
        let Some(stored) = stored_hash_value(id) else {
            // Legacy/no-proof marker: never cleared automatically.
            return RegionOutcome::Unknown;
        };
        let Some(expected) = shape_hash(&owned.shape) else {
            return RegionOutcome::Unknown;
        };
        if stored != expected {
            return RegionOutcome::Unknown;
        }
        match current_region_hash(id) {
            CurrentRegion::Error => RegionOutcome::Unknown,
            CurrentRegion::NoRegion => {
                // Region already gone (partial clear/crash): remove our properties marker-last.
                if !remove_marker_if_token(id, owned.token) {
                    return RegionOutcome::Failed;
                }
                if !remove_hash_if_value(id, stored) {
                    return RegionOutcome::Failed;
                }
                RegionOutcome::Cleared
            }
            CurrentRegion::Hash(cur) if cur != stored => {
                // The app replaced our hiding region after we marked it: remove only our properties
                // and keep the app region.
                if !remove_marker_if_token(id, owned.token) {
                    return RegionOutcome::Failed;
                }
                if !remove_hash_if_value(id, stored) {
                    return RegionOutcome::Failed;
                }
                RegionOutcome::PreservedApp
            }
            CurrentRegion::Hash(_) => {
                // Clear order: SetWindowRgn(NULL), then marker, then hash.
                if unsafe { SetWindowRgn(id as _, std::ptr::null_mut(), 1) } == 0 {
                    // Keep properties for a retry: a region without its marker must not be left.
                    return RegionOutcome::Failed;
                }
                if !remove_marker_if_token(id, owned.token) {
                    return RegionOutcome::Failed;
                }
                if !remove_hash_if_value(id, stored) {
                    return RegionOutcome::Failed;
                }
                RegionOutcome::Cleared
            }
        }
    }

    fn clear_marked_region(&self, id: isize) -> RegionOutcome {
        if marker_value(id).is_none() {
            if stored_hash_value(id).is_some()
                && !remove_prop_checked(id, &parked_region_hash_tag())
            {
                return RegionOutcome::Failed;
            }
            return RegionOutcome::NoMarker;
        }
        // User-confirmed repair of a marker left by another Planor process: clear order is
        // SetWindowRgn(NULL), marker, hash.
        if unsafe { SetWindowRgn(id as _, std::ptr::null_mut(), 1) } == 0 {
            return RegionOutcome::Failed;
        }
        if !remove_prop_checked(id, &parked_region_tag()) {
            return RegionOutcome::Failed;
        }
        if stored_hash_value(id).is_some() && !remove_prop_checked(id, &parked_region_hash_tag()) {
            return RegionOutcome::Failed;
        }
        RegionOutcome::Cleared
    }
}

#[derive(Clone)]
struct Scheduled {
    seq: u64,
    op: Op,
}

#[derive(Clone)]
enum ClearKind {
    /// Clear the park owned by this process under `token` (the token from the removed `PARKED`
    /// entry). The coordinator only calls the backend when its tracked owner matches this token.
    Owned(RegionToken),
    /// User-confirmed repair of a marked window with no in-process ownership proof.
    UserConfirmed,
}

#[derive(Clone)]
enum Op {
    Install {
        token: RegionToken,
        shape: RegionShape,
    },
    Clear(ClearKind),
}

struct Waiter {
    seq: u64,
    tx: Sender<RegionOutcome>,
}

#[derive(Default)]
struct WindowState {
    /// Latest park token accepted for this window. Older clear requests are stale once it moves.
    latest_token: Option<RegionToken>,
    owner: Option<OwnedRegion>,
    /// Ownership uncertain (failure/legacy mismatch): retain ownership and the journal entry.
    unknown: bool,
    /// Park token whose hiding region was skipped to preserve an app-owned region.
    preserved_app_token: Option<RegionToken>,
    desired: Option<Scheduled>,
    in_flight: Option<Scheduled>,
    running: bool,
    defer_until: Option<Instant>,
    waiters: Vec<Waiter>,
}

struct Inner {
    windows: HashMap<isize, WindowState>,
    fenced: HashSet<isize>,
    next_seq: u64,
}

/// Completion handle for one confirmed region clear. Wait with [`RegionSystem::wait_clear`].
pub(crate) struct ClearTicket {
    id: isize,
    #[allow(dead_code)]
    seq: u64,
    rx: Receiver<RegionOutcome>,
}

/// A region operation system over a [`RegionBackend`]. Generic so tests can exercise the worker
/// pool, coalescing, fence and token rules without real windows.
pub(crate) struct RegionSystem<B: RegionBackend> {
    backend: B,
    inner: Mutex<Inner>,
    work_tx: Sender<isize>,
    workers_spawned: AtomicUsize,
    #[cfg(test)]
    fail_dispatch: AtomicBool,
}

static WORKER_SEQ: AtomicUsize = AtomicUsize::new(1);

impl<B: RegionBackend> RegionSystem<B> {
    pub(crate) fn new(backend: B) -> Arc<Self> {
        let (work_tx, work_rx) = unbounded::<isize>();
        let sys = Arc::new(Self {
            backend,
            inner: Mutex::new(Inner {
                windows: HashMap::new(),
                fenced: HashSet::new(),
                next_seq: 0,
            }),
            work_tx: work_tx.clone(),
            workers_spawned: AtomicUsize::new(0),
            #[cfg(test)]
            fail_dispatch: AtomicBool::new(false),
        });
        let mut spawned = 0usize;
        for _ in 0..REGION_WORKER_LIMIT {
            let weak = Arc::downgrade(&sys);
            let rx = work_rx.clone();
            let n = WORKER_SEQ.fetch_add(1, Ordering::Relaxed);
            let name = format!("Planor.Region{n}");
            if std::thread::Builder::new()
                .name(name)
                .spawn(move || worker_main(weak, rx))
                .is_ok()
            {
                spawned += 1;
            }
        }
        drop(work_rx);
        sys.workers_spawned.store(spawned, Ordering::Relaxed);
        sys
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Test-only: make the next dispatch fail without sending to a worker.
    #[cfg(test)]
    pub(crate) fn set_fail_dispatch(&self, fail: bool) {
        self.fail_dispatch.store(fail, Ordering::Relaxed);
    }

    /// Test-only: whether the coordinator has an accepted park token for `id`.
    #[cfg(test)]
    pub(crate) fn latest_token_for_test(&self, id: isize) -> Option<RegionToken> {
        let g = self.lock_inner();
        g.windows.get(&id).and_then(|ws| ws.latest_token)
    }

    /// Test-only: worker threads spawned by this system (always at most REGION_WORKER_LIMIT).
    #[cfg(test)]
    pub(crate) fn workers_spawned(&self) -> usize {
        self.workers_spawned.load(Ordering::Relaxed)
    }

    /// Whether an install for `id` is still queued or running in the coordinator (even when its
    /// marker is not visible yet). Restoration must not report success while this is true.
    pub(crate) fn install_pending(&self, id: isize) -> bool {
        let g = self.lock_inner();
        g.windows.get(&id).is_some_and(|ws| {
            ws.desired.as_ref().is_some_and(is_install)
                || ws.in_flight.as_ref().is_some_and(is_install)
        })
    }

    /// Whether the coordinator has no pending/running operation and no retained ownership for
    /// `id`. Restore waits for this before dropping the journal entry.
    pub(crate) fn restore_quiescent(&self, id: isize) -> bool {
        let g = self.lock_inner();
        g.windows.get(&id).is_none_or(|ws| {
            ws.owner.is_none()
                && !ws.unknown
                && ws.latest_token.is_none()
                && ws.preserved_app_token.is_none()
                && ws.desired.is_none()
                && ws.in_flight.is_none()
        })
    }

    fn dispatch(&self, id: isize) {
        #[cfg(test)]
        if self.fail_dispatch.load(Ordering::Relaxed) {
            self.dispatch_failed(id);
            return;
        }
        if self.work_tx.send(id).is_err() {
            self.dispatch_failed(id);
        }
    }

    /// Register a park intent for `id`. Never blocks on a region syscall or on a worker: it only
    /// records the latest desired state and, if needed, queues the HWND for the bounded pool.
    /// `token` is monotonic; a late older install request is ignored so a newer park keeps
    /// ownership. A fenced HWND (restore in progress) never accepts a new install.
    pub(crate) fn request_install(
        self: &Arc<Self>,
        id: isize,
        token: RegionToken,
        shape: RegionShape,
    ) {
        let mut resolves: Vec<(Sender<RegionOutcome>, RegionOutcome)> = Vec::new();
        let mut dispatch_id: Option<isize> = None;
        {
            let mut g = self.lock_inner();
            if g.fenced.contains(&id) {
                return;
            }
            let seq = {
                g.next_seq += 1;
                g.next_seq
            };
            let ws = g.windows.entry(id).or_default();
            if ws.latest_token.is_some_and(|latest| latest > token) {
                return;
            }
            ws.latest_token = Some(token);
            ws.preserved_app_token = None;
            if let Some(old) = ws.desired.take()
                && let Some(waiters) = take_waiters(ws, old.seq)
            {
                for w in waiters {
                    resolves.push((w.tx, RegionOutcome::Superseded));
                }
            }
            ws.desired = Some(Scheduled {
                seq,
                op: Op::Install { token, shape },
            });
            if !ws.running {
                ws.running = true;
                dispatch_id = Some(id);
            }
        }
        for (tx, outcome) in resolves {
            let _ = tx.send(outcome);
        }
        if let Some(id) = dispatch_id {
            self.dispatch(id);
        }
    }

    /// Whether `token` with `shape` is still the pending or installed Planor region for `id`.
    pub(crate) fn park_active(&self, id: isize, token: RegionToken, shape: &RegionShape) -> bool {
        let g = self.lock_inner();
        let Some(ws) = g.windows.get(&id) else {
            return false;
        };
        if ws.latest_token != Some(token) {
            return false;
        }
        let clearing = ws
            .desired
            .as_ref()
            .is_some_and(|s| matches!(s.op, Op::Clear(_)))
            || ws
                .in_flight
                .as_ref()
                .is_some_and(|s| matches!(s.op, Op::Clear(_)));
        if clearing || ws.preserved_app_token == Some(token) {
            return false;
        }
        if ws
            .owner
            .as_ref()
            .is_some_and(|o| o.token == token && &o.shape == shape)
        {
            return true;
        }
        let matches_install = |s: &Scheduled| matches!(&s.op, Op::Install { token: t, shape: sh } if *t == token && sh == shape);
        ws.desired.as_ref().is_some_and(matches_install)
            || ws.in_flight.as_ref().is_some_and(matches_install)
    }

    /// Request a clear for an in-process owned park. `expected` is the ownership token removed
    /// from the `PARKED` entry; a clear whose token differs from `latest_token` is rejected as
    /// stale. There is deliberately no token-less automatic form.
    pub(crate) fn request_clear(
        self: &Arc<Self>,
        id: isize,
        expected: RegionToken,
        want_ticket: bool,
    ) -> Option<ClearTicket> {
        self.request_clear_kind(id, ClearKind::Owned(expected), want_ticket)
    }

    /// User-confirmed repair clear of a marked window without an in-process ownership proof.
    /// Only called by `planor repair-regions --confirm`; never by an automatic path.
    pub(crate) fn request_repair_clear(
        self: &Arc<Self>,
        id: isize,
        want_ticket: bool,
    ) -> Option<ClearTicket> {
        self.request_clear_kind(id, ClearKind::UserConfirmed, want_ticket)
    }

    fn request_clear_kind(
        self: &Arc<Self>,
        id: isize,
        kind: ClearKind,
        want_ticket: bool,
    ) -> Option<ClearTicket> {
        let (mut tx, rx) = if want_ticket {
            let (tx, rx) = unbounded();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let mut resolves: Vec<(Sender<RegionOutcome>, RegionOutcome)> = Vec::new();
        let mut dispatch_id: Option<isize> = None;
        let ticket_seq: u64;
        let mut immediate: Option<RegionOutcome> = None;
        {
            let mut g = self.lock_inner();
            let seq = {
                g.next_seq += 1;
                g.next_seq
            };
            let latest = g.windows.get(&id).and_then(|w| w.latest_token);
            let stale = match &kind {
                ClearKind::Owned(token) => latest.is_some_and(|l| l != *token),
                ClearKind::UserConfirmed => false,
            };
            if stale {
                immediate = Some(RegionOutcome::StaleToken);
                ticket_seq = seq;
            } else {
                let ws = g.windows.entry(id).or_default();
                let same_clear = |op: &Op| match (&kind, op) {
                    (ClearKind::Owned(token), Op::Clear(ClearKind::Owned(e))) => e == token,
                    (ClearKind::UserConfirmed, Op::Clear(ClearKind::UserConfirmed)) => true,
                    _ => false,
                };
                if let Some(s) = ws.in_flight.as_ref().filter(|s| same_clear(&s.op)) {
                    // Coalesce with the clear already running for this HWND: a hung window keeps
                    // one worker (and one syscall), and every waiter observes the same result.
                    ticket_seq = s.seq;
                    if let Some(tx) = tx.take() {
                        ws.waiters.push(Waiter { seq: s.seq, tx });
                    }
                } else if let Some(s) = ws.desired.as_ref().filter(|s| same_clear(&s.op)) {
                    ticket_seq = s.seq;
                    if let Some(tx) = tx.take() {
                        ws.waiters.push(Waiter { seq: s.seq, tx });
                    }
                } else {
                    if let Some(old) = ws.desired.take()
                        && let Some(waiters) = take_waiters(ws, old.seq)
                    {
                        for w in waiters {
                            resolves.push((w.tx, RegionOutcome::Superseded));
                        }
                    }
                    ws.desired = Some(Scheduled {
                        seq,
                        op: Op::Clear(kind),
                    });
                    ticket_seq = seq;
                    if let Some(tx) = tx.take() {
                        ws.waiters.push(Waiter { seq, tx });
                    }
                    if !ws.running {
                        ws.running = true;
                        dispatch_id = Some(id);
                    }
                }
            }
        }
        for (tx, outcome) in resolves {
            let _ = tx.send(outcome);
        }
        if let Some(outcome) = immediate
            && let Some(tx) = tx.take()
        {
            let _ = tx.send(outcome);
        }
        if let Some(id) = dispatch_id {
            self.dispatch(id);
        }
        rx.map(|rx| ClearTicket {
            id,
            seq: ticket_seq,
            rx,
        })
    }

    /// Per-HWND restore fence: no new installs are accepted after this, and queued installs are
    /// cancelled (resolved Superseded). Used together with [`Self::unfence`] after restore.
    pub(crate) fn fence(&self, id: isize) {
        let mut resolves: Vec<Sender<RegionOutcome>> = Vec::new();
        {
            let mut g = self.lock_inner();
            g.fenced.insert(id);
            if let Some(ws) = g.windows.get_mut(&id) {
                if let Some(old) = ws.desired.take() {
                    if let Op::Install { token, .. } = &old.op {
                        if ws.latest_token == Some(*token) {
                            ws.latest_token = None;
                        }
                        ws.owner = None;
                        ws.unknown = false;
                        ws.preserved_app_token = None;
                        if let Some(waiters) = take_waiters(ws, old.seq) {
                            for w in waiters {
                                resolves.push(w.tx);
                            }
                        }
                    } else {
                        ws.desired = Some(old);
                    }
                }
            }
        }
        for tx in resolves {
            let _ = tx.send(RegionOutcome::Superseded);
        }
    }

    pub(crate) fn unfence(&self, id: isize) {
        let mut g = self.lock_inner();
        g.fenced.remove(&id);
    }

    pub(crate) fn is_fenced(&self, id: isize) -> bool {
        let g = self.lock_inner();
        g.fenced.contains(&id)
    }

    fn defer_for_timeout(&self, id: isize) {
        let mut g = self.lock_inner();
        if let Some(ws) = g.windows.get_mut(&id) {
            ws.defer_until = Some(Instant::now() + DEFER_BACKOFF);
        }
    }

    /// Wait until the clear represented by `ticket` is confirmed and the coordinator is quiescent
    /// for the window (no retained ownership, queued or running install). Bounded by `timeout`;
    /// false means the journal must stay.
    pub(crate) fn wait_clear(&self, ticket: ClearTicket, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let confirmed = match ticket.rx.recv_timeout(timeout) {
            Ok(outcome) => outcome.clear_confirmed(),
            Err(_) => false,
        };
        if !confirmed {
            self.defer_for_timeout(ticket.id);
            return false;
        }
        loop {
            if self.restore_quiescent(ticket.id) {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                self.defer_for_timeout(ticket.id);
                return false;
            }
            std::thread::sleep((deadline - now).min(Duration::from_millis(5)));
        }
    }

    /// Restore batch wait: all clear tickets share ONE deadline of `timeout`; returns the set of
    /// HWNDs whose clear confirmed and whose coordinator is quiescent. Never waits per window.
    pub(crate) fn wait_clear_tickets(
        &self,
        tickets: Vec<(isize, ClearTicket)>,
        timeout: Duration,
    ) -> HashSet<isize> {
        let deadline = Instant::now() + timeout;
        let mut pending = tickets;
        let mut confirmed_outcome: HashSet<isize> = HashSet::new();
        let mut failed: HashSet<isize> = HashSet::new();
        loop {
            let mut i = 0;
            while i < pending.len() {
                match pending[i].1.rx.try_recv() {
                    Ok(outcome) => {
                        let (id, _) = pending.swap_remove(i);
                        if outcome.clear_confirmed() {
                            confirmed_outcome.insert(id);
                        } else {
                            failed.insert(id);
                        }
                    }
                    Err(TryRecvError::Empty) => i += 1,
                    Err(TryRecvError::Disconnected) => {
                        let (id, _) = pending.swap_remove(i);
                        failed.insert(id);
                    }
                }
            }
            let now = Instant::now();
            let quiescent = confirmed_outcome
                .iter()
                .all(|id| self.restore_quiescent(*id));
            if pending.is_empty() && (quiescent || now >= deadline) {
                break;
            }
            if now >= deadline {
                break;
            }
            std::thread::sleep((deadline - now).min(Duration::from_millis(3)));
        }
        for (id, _) in pending {
            failed.insert(id);
        }
        for id in failed {
            self.defer_for_timeout(id);
        }
        confirmed_outcome.retain(|id| self.restore_quiescent(*id));
        confirmed_outcome
    }

    fn dispatch_failed(&self, id: isize) {
        let mut resolves = Vec::new();
        {
            let mut g = self.lock_inner();
            if let Some(ws) = g.windows.get_mut(&id) {
                ws.running = false;
                if let Some(old) = ws.desired.take() {
                    match &old.op {
                        Op::Install { token, .. } => {
                            // No worker ran this install, so there is no in-process owner or marker
                            // claim to keep. Leaving `latest_token` behind would reject a later
                            // clear as stale forever.
                            if ws.latest_token == Some(*token) {
                                ws.latest_token = None;
                            }
                            ws.owner = None;
                            ws.unknown = false;
                            ws.preserved_app_token = None;
                        }
                        Op::Clear(ClearKind::Owned(expected)) => {
                            if ws.latest_token == Some(*expected) {
                                ws.latest_token = None;
                            }
                            if ws.owner.is_some() {
                                ws.unknown = true;
                            }
                        }
                        Op::Clear(ClearKind::UserConfirmed) => {}
                    }
                    if let Some(waiters) = take_waiters(ws, old.seq) {
                        for w in waiters {
                            resolves.push(w.tx);
                        }
                    }
                }
            }
        }
        crate::diag::trace(
            "region worker dispatch failed; state retained for explicit repair/retry",
        );
        for tx in resolves {
            let _ = tx.send(RegionOutcome::Failed);
        }
    }

    fn process_window(&self, id: isize) {
        loop {
            let defer = {
                let g = self.lock_inner();
                g.windows
                    .get(&id)
                    .and_then(|ws| ws.defer_until)
                    .map(|t| t.saturating_duration_since(Instant::now()))
                    .filter(|d| !d.is_zero())
            };
            if let Some(d) = defer {
                std::thread::sleep(d.min(Duration::from_millis(500)));
                continue;
            }
            let job = {
                let mut g = self.lock_inner();
                let Some(ws) = g.windows.get_mut(&id) else {
                    return;
                };
                if let Some(job) = ws.desired.take() {
                    ws.defer_until = None;
                    ws.in_flight = Some(job.clone());
                    Some(job)
                } else {
                    ws.running = false;
                    let empty = ws.owner.is_none()
                        && !ws.unknown
                        && ws.latest_token.is_none()
                        && ws.preserved_app_token.is_none()
                        && ws.in_flight.is_none()
                        && ws.waiters.is_empty();
                    if empty {
                        g.windows.remove(&id);
                    }
                    None
                }
            };
            let Some(job) = job else {
                return;
            };
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.execute(id, &job.op)
            }))
            .unwrap_or(RegionOutcome::Failed);
            let mut resolves = Vec::new();
            {
                let mut g = self.lock_inner();
                if let Some(ws) = g.windows.get_mut(&id) {
                    ws.in_flight = None;
                    match &job.op {
                        Op::Install { token, shape } => match outcome {
                            RegionOutcome::Installed => {
                                ws.owner = Some(OwnedRegion {
                                    token: *token,
                                    shape: shape.clone(),
                                });
                                ws.unknown = false;
                                ws.preserved_app_token = None;
                            }
                            RegionOutcome::NoMarker => {
                                // Backend returned PreservedApp/ProbeFailed as NoMarker-like: release
                                // the token and treat the window as unowned/far-away.
                                ws.owner = None;
                                ws.unknown = false;
                                ws.preserved_app_token = None;
                                if ws.latest_token == Some(*token) {
                                    ws.latest_token = None;
                                }
                            }
                            _ => {
                                // Failure or rollback uncertainty: retain ownership in Unknown,
                                // never "no owner". The journal entry stays until clear confirms.
                                ws.owner = Some(OwnedRegion {
                                    token: *token,
                                    shape: shape.clone(),
                                });
                                ws.unknown = true;
                                ws.preserved_app_token = None;
                                if ws.latest_token.is_none() {
                                    ws.latest_token = Some(*token);
                                }
                            }
                        },
                        Op::Clear(ClearKind::Owned(expected)) => {
                            if outcome.clear_confirmed() {
                                ws.owner = None;
                                ws.unknown = false;
                                ws.preserved_app_token = None;
                                if ws.latest_token == Some(*expected) {
                                    ws.latest_token = None;
                                }
                            } else if outcome == RegionOutcome::Superseded {
                                // replaced by a newer request; leave state
                            } else {
                                // Failed / Unknown / StaleToken: retain ownership, never no owner.
                                ws.unknown = true;
                                if ws.owner.is_none() {
                                    ws.latest_token.get_or_insert(*expected);
                                }
                            }
                        }
                        Op::Clear(ClearKind::UserConfirmed) => {
                            if outcome.clear_confirmed() {
                                if let Some(owned) = ws.owner.take()
                                    && ws.latest_token == Some(owned.token)
                                {
                                    ws.latest_token = None;
                                }
                                ws.unknown = false;
                                ws.preserved_app_token = None;
                            } else {
                                ws.unknown = ws.owner.is_some();
                            }
                        }
                    }
                    if let Some(waiters) = take_waiters(ws, job.seq) {
                        for w in waiters {
                            resolves.push((w.tx, outcome));
                        }
                    }
                }
            }
            for (tx, outcome) in resolves {
                let _ = tx.send(outcome);
            }
        }
    }

    fn execute(&self, id: isize, op: &Op) -> RegionOutcome {
        match op {
            Op::Install { token, shape } => match self.backend.install_region(id, *token, shape) {
                InstallOutcome::Installed => RegionOutcome::Installed,
                InstallOutcome::PreservedApp | InstallOutcome::ProbeFailed => {
                    RegionOutcome::NoMarker
                }
                InstallOutcome::Failed => RegionOutcome::Failed,
            },
            Op::Clear(ClearKind::Owned(expected)) => {
                let owner = {
                    let g = self.lock_inner();
                    g.windows.get(&id).and_then(|ws| ws.owner.clone())
                };
                match owner {
                    Some(owned) if owned.token == *expected => {
                        self.backend.clear_region(id, &owned)
                    }
                    // No in-process ownership proof for this token: never touch the window's
                    // region or marker automatically.
                    _ => RegionOutcome::NoMarker,
                }
            }
            Op::Clear(ClearKind::UserConfirmed) => self.backend.clear_marked_region(id),
        }
    }
}

fn is_install(s: &Scheduled) -> bool {
    matches!(&s.op, Op::Install { .. })
}

fn take_waiters(ws: &mut WindowState, seq: u64) -> Option<Vec<Waiter>> {
    let mut found = Vec::new();
    let mut i = 0;
    while i < ws.waiters.len() {
        if ws.waiters[i].seq == seq {
            found.push(ws.waiters.swap_remove(i));
        } else {
            i += 1;
        }
    }
    (!found.is_empty()).then_some(found)
}

fn worker_main<B: RegionBackend>(weak: Weak<RegionSystem<B>>, rx: Receiver<isize>) {
    while let Ok(id) = rx.recv() {
        let Some(sys) = weak.upgrade() else {
            return;
        };
        sys.process_window(id);
    }
}

static WIN32_REGION: OnceLock<Arc<RegionSystem<Win32RegionOps>>> = OnceLock::new();

fn win32_regions() -> &'static Arc<RegionSystem<Win32RegionOps>> {
    WIN32_REGION.get_or_init(|| RegionSystem::new(Win32RegionOps))
}

#[cfg(test)]
static TOUCHED_IDS: OnceLock<Mutex<HashSet<isize>>> = OnceLock::new();

#[cfg(test)]
fn note_touched(id: isize) {
    let m = TOUCHED_IDS.get_or_init(|| Mutex::new(HashSet::new()));
    m.lock().unwrap_or_else(|e| e.into_inner()).insert(id);
}

/// Test-only: whether any region request was ever made for `id` in this process.
#[cfg(test)]
pub(crate) fn coordinator_touched(id: isize) -> bool {
    let m = TOUCHED_IDS.get_or_init(|| Mutex::new(HashSet::new()));
    m.lock().unwrap_or_else(|e| e.into_inner()).contains(&id)
}

pub(crate) fn request_install(id: isize, token: RegionToken, shape: RegionShape) {
    #[cfg(test)]
    note_touched(id);
    win32_regions().request_install(id, token, shape);
}

pub(crate) fn park_active(id: isize, token: RegionToken, shape: &RegionShape) -> bool {
    win32_regions().park_active(id, token, shape)
}

pub(crate) fn request_clear(
    id: isize,
    expected: RegionToken,
    want_ticket: bool,
) -> Option<ClearTicket> {
    #[cfg(test)]
    note_touched(id);
    win32_regions().request_clear(id, expected, want_ticket)
}

/// User-confirmed repair clear of a marked window (only `planor repair-regions --confirm`).
pub(crate) fn request_repair_clear(id: isize, want_ticket: bool) -> Option<ClearTicket> {
    #[cfg(test)]
    note_touched(id);
    win32_regions().request_repair_clear(id, want_ticket)
}

pub(crate) fn install_pending(id: isize) -> bool {
    win32_regions().install_pending(id)
}

pub(crate) fn restore_quiescent(id: isize) -> bool {
    win32_regions().restore_quiescent(id)
}

pub(crate) fn fence(id: isize) {
    win32_regions().fence(id);
}

pub(crate) fn unfence(id: isize) {
    win32_regions().unfence(id);
}

pub(crate) fn is_fenced(id: isize) -> bool {
    win32_regions().is_fenced(id)
}

pub(crate) fn wait_clear(ticket: ClearTicket, timeout: Duration) -> bool {
    win32_regions().wait_clear(ticket, timeout)
}

pub(crate) fn wait_clear_tickets(
    tickets: Vec<(isize, ClearTicket)>,
    timeout: Duration,
) -> HashSet<isize> {
    win32_regions().wait_clear_tickets(tickets, timeout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::Condvar;
    use std::time::Instant;

    #[derive(Default)]
    struct GateState {
        hung: HashSet<isize>,
        entered: HashSet<isize>,
        released: HashSet<isize>,
    }

    #[derive(Default)]
    struct Gate {
        state: Mutex<GateState>,
        cv: Condvar,
    }

    impl Gate {
        fn hang(&self, id: isize) {
            self.state.lock().unwrap().hung.insert(id);
        }
        fn enter(&self, id: isize) {
            let mut g = self.state.lock().unwrap();
            g.entered.insert(id);
            self.cv.notify_all();
            while g.hung.contains(&id) && !g.released.contains(&id) {
                g = self.cv.wait(g).unwrap();
            }
        }
        fn wait_entered(&self, id: isize, timeout: Duration) -> bool {
            let deadline = Instant::now() + timeout;
            let mut g = self.state.lock().unwrap();
            while !g.entered.contains(&id) {
                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                    return false;
                };
                let (next, _) = self.cv.wait_timeout(g, left).unwrap();
                g = next;
            }
            true
        }
        fn wait_entered_count(&self, count: usize, timeout: Duration) -> bool {
            let deadline = Instant::now() + timeout;
            let mut g = self.state.lock().unwrap();
            while g.entered.len() < count {
                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                    return false;
                };
                let (next, _) = self.cv.wait_timeout(g, left).unwrap();
                g = next;
            }
            true
        }
        fn entered_count(&self) -> usize {
            self.state.lock().unwrap().entered.len()
        }
        fn release(&self, id: isize) {
            let mut g = self.state.lock().unwrap();
            g.released.insert(id);
            self.cv.notify_all();
        }
    }

    #[derive(Default)]
    struct FakeState {
        markers: HashMap<isize, RegionToken>,
        hashes: HashMap<isize, u64>,
        regions: HashMap<isize, RegionShape>,
        install_calls: HashMap<isize, usize>,
        clear_calls: HashMap<isize, usize>,
        marked_clear_calls: HashMap<isize, usize>,
        fail_clears: HashMap<isize, usize>,
        crash_steps: HashMap<isize, u8>,
    }

    struct FakeInner {
        state: Mutex<FakeState>,
        gate: Gate,
    }

    #[derive(Clone)]
    struct FakeOps(Arc<FakeInner>);

    fn fake_shape_hash(shape: &RegionShape) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut mix = |v: i32| fnv_mix(&mut h, &v.to_le_bytes());
        mix(shape.outer.x);
        mix(shape.outer.y);
        mix(shape.outer.w);
        mix(shape.outer.h);
        mix(shape.bounds.len() as i32);
        for b in &shape.bounds {
            mix(b.x);
            mix(b.y);
            mix(b.w);
            mix(b.h);
        }
        h.max(1)
    }

    impl FakeOps {
        fn new() -> Self {
            Self(Arc::new(FakeInner {
                state: Mutex::new(FakeState::default()),
                gate: Gate::default(),
            }))
        }
        fn marker(&self, id: isize) -> Option<RegionToken> {
            self.0.state.lock().unwrap().markers.get(&id).copied()
        }
        fn hash(&self, id: isize) -> Option<u64> {
            self.0.state.lock().unwrap().hashes.get(&id).copied()
        }
        fn region(&self, id: isize) -> Option<RegionShape> {
            self.0.state.lock().unwrap().regions.get(&id).cloned()
        }
        fn install_calls(&self, id: isize) -> usize {
            self.0
                .state
                .lock()
                .unwrap()
                .install_calls
                .get(&id)
                .copied()
                .unwrap_or(0)
        }
        fn clear_calls(&self, id: isize) -> usize {
            self.0
                .state
                .lock()
                .unwrap()
                .clear_calls
                .get(&id)
                .copied()
                .unwrap_or(0)
        }
        fn marked_clear_calls(&self, id: isize) -> usize {
            self.0
                .state
                .lock()
                .unwrap()
                .marked_clear_calls
                .get(&id)
                .copied()
                .unwrap_or(0)
        }
        fn replace_region_with_app_shape(&self, id: isize, app: RegionShape) {
            self.0.state.lock().unwrap().regions.insert(id, app);
        }
        fn plant_legacy_marker(&self, id: isize, token: RegionToken, shape: RegionShape) {
            let mut s = self.0.state.lock().unwrap();
            s.markers.insert(id, token);
            s.regions.insert(id, shape);
        }
        fn fail_next_clear(&self, id: isize) {
            *self
                .0
                .state
                .lock()
                .unwrap()
                .fail_clears
                .entry(id)
                .or_default() += 1;
        }
        fn crash_after_step(&self, id: isize, step: u8) {
            self.0.state.lock().unwrap().crash_steps.insert(id, step);
        }
        fn take_crash(&self, id: isize, step: u8) -> bool {
            let mut s = self.0.state.lock().unwrap();
            if s.crash_steps.get(&id) == Some(&step) {
                s.crash_steps.remove(&id);
                true
            } else {
                false
            }
        }
        fn hang(&self, id: isize) {
            self.0.gate.hang(id);
        }
        fn wait_entered(&self, id: isize) -> bool {
            self.0.gate.wait_entered(id, Duration::from_secs(2))
        }
        fn wait_entered_count(&self, count: usize) -> bool {
            self.0
                .gate
                .wait_entered_count(count, Duration::from_secs(2))
        }
        fn entered_count(&self) -> usize {
            self.0.gate.entered_count()
        }
        fn release(&self, id: isize) {
            self.0.gate.release(id);
        }
    }

    impl RegionBackend for FakeOps {
        fn install_region(
            &self,
            id: isize,
            token: RegionToken,
            shape: &RegionShape,
        ) -> InstallOutcome {
            {
                let hung = self.0.gate.state.lock().unwrap().hung.contains(&id);
                if hung {
                    self.0.gate.enter(id);
                }
            }
            *self
                .0
                .state
                .lock()
                .unwrap()
                .install_calls
                .entry(id)
                .or_default() += 1;
            // Mirror Win32RegionOps precheck: legacy/foreign marker, app region, or same-process
            // marker whose current region hash differs -> keep app region, park far away.
            {
                let mut s = self.0.state.lock().unwrap();
                if let Some(&m) = s.markers.get(&id) {
                    if !is_local_token(m) {
                        return InstallOutcome::PreservedApp;
                    }
                    let Some(stored) = s.hashes.get(&id).copied() else {
                        return InstallOutcome::PreservedApp;
                    };
                    let current = s.regions.get(&id).map(fake_shape_hash);
                    if current != Some(stored) {
                        s.markers.remove(&id);
                        s.hashes.remove(&id);
                        return InstallOutcome::PreservedApp;
                    }
                } else if s.regions.contains_key(&id) {
                    return InstallOutcome::PreservedApp;
                } else if let Some(&h) = s.hashes.get(&id) {
                    if h == fake_shape_hash(shape) {
                        s.hashes.remove(&id);
                    }
                }
            }
            let hash = fake_shape_hash(shape);
            {
                let mut s = self.0.state.lock().unwrap();
                s.hashes.insert(id, hash);
            }
            if self.take_crash(id, 1) {
                panic!("fake crash after install step 1 (hash)");
            }
            {
                let mut s = self.0.state.lock().unwrap();
                s.markers.insert(id, token);
            }
            if self.take_crash(id, 2) {
                panic!("fake crash after install step 2 (marker)");
            }
            {
                let mut s = self.0.state.lock().unwrap();
                s.regions.insert(id, shape.clone());
            }
            if self.take_crash(id, 3) {
                panic!("fake crash after install step 3 (region)");
            }
            InstallOutcome::Installed
        }

        fn clear_region(&self, id: isize, owned: &OwnedRegion) -> RegionOutcome {
            {
                let mut s = self.0.state.lock().unwrap();
                *s.clear_calls.entry(id).or_default() += 1;
                if let Some(left) = s.fail_clears.get_mut(&id)
                    && *left > 0
                {
                    *left -= 1;
                    return RegionOutcome::Failed;
                }
            }
            let hung = self.0.gate.state.lock().unwrap().hung.contains(&id);
            if hung {
                self.0.gate.enter(id);
            }
            let expected = fake_shape_hash(&owned.shape);
            let marker = self.marker(id);
            let Some(marker) = marker else {
                let mut s = self.0.state.lock().unwrap();
                if s.hashes.get(&id) == Some(&expected) {
                    s.hashes.remove(&id);
                }
                return RegionOutcome::NoMarker;
            };
            if marker != owned.token {
                return RegionOutcome::StaleToken;
            }
            let Some(stored) = self.hash(id) else {
                return RegionOutcome::Unknown;
            };
            if stored != expected {
                return RegionOutcome::Unknown;
            }
            let current = self.region(id).map(|s| fake_shape_hash(&s));
            match current {
                None => {
                    let mut s = self.0.state.lock().unwrap();
                    s.markers.remove(&id);
                    s.hashes.remove(&id);
                    RegionOutcome::Cleared
                }
                Some(cur) if cur != stored => {
                    let mut s = self.0.state.lock().unwrap();
                    s.markers.remove(&id);
                    s.hashes.remove(&id);
                    RegionOutcome::PreservedApp
                }
                Some(_) => {
                    // Clear order: region, marker, hash.
                    self.0.state.lock().unwrap().regions.remove(&id);
                    if self.take_crash(id, 4) {
                        panic!("fake crash after clear step 1 (region)");
                    }
                    self.0.state.lock().unwrap().markers.remove(&id);
                    if self.take_crash(id, 5) {
                        panic!("fake crash after clear step 2 (marker)");
                    }
                    self.0.state.lock().unwrap().hashes.remove(&id);
                    if self.take_crash(id, 6) {
                        panic!("fake crash after clear step 3 (hash)");
                    }
                    RegionOutcome::Cleared
                }
            }
        }

        fn clear_marked_region(&self, id: isize) -> RegionOutcome {
            *self
                .0
                .state
                .lock()
                .unwrap()
                .marked_clear_calls
                .entry(id)
                .or_default() += 1;
            let hung = self.0.gate.state.lock().unwrap().hung.contains(&id);
            if hung {
                self.0.gate.enter(id);
            }
            if self.marker(id).is_none() {
                let mut s = self.0.state.lock().unwrap();
                s.hashes.remove(&id);
                return RegionOutcome::NoMarker;
            }
            self.0.state.lock().unwrap().regions.remove(&id);
            if self.take_crash(id, 7) {
                panic!("fake crash after repair step 1 (region)");
            }
            self.0.state.lock().unwrap().markers.remove(&id);
            if self.take_crash(id, 8) {
                panic!("fake crash after repair step 3 (marker)");
            }
            self.0.state.lock().unwrap().hashes.remove(&id);
            RegionOutcome::Cleared
        }
    }

    fn shape(x: i32) -> RegionShape {
        RegionShape {
            outer: Rect {
                x,
                y: 0,
                w: 64,
                h: 64,
            },
            bounds: vec![Rect {
                x: x + 10,
                y: 0,
                w: 10,
                h: 64,
            }],
        }
    }

    fn wait_marker(ops: &FakeOps, id: isize, token: Option<RegionToken>) {
        let until = Instant::now() + Duration::from_secs(2);
        while ops.marker(id) != token {
            assert!(
                Instant::now() < until,
                "marker for {id} did not reach {token:?}"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn hung_window_clear_coalesces_to_one_worker_and_never_starves_other_windows() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let hung = 10isize;
        let healthy = 20isize;
        let t1 = next_region_token();
        let t2 = t1 + 1;
        sys.request_install(hung, t1, shape(0));
        sys.request_install(healthy, t2, shape(100));
        wait_marker(&ops, hung, Some(t1));
        wait_marker(&ops, healthy, Some(t2));

        ops.hang(hung);
        let ticket_a = sys.request_clear(hung, t1, true).expect("ticket a");
        let ticket_b = sys.request_clear(hung, t1, true).expect("ticket b");
        assert!(
            ops.wait_entered(hung),
            "the first clear must reach the hung worker"
        );
        assert_eq!(
            ops.clear_calls(hung),
            1,
            "a duplicate clear for one hung HWND must not occupy a second worker"
        );
        assert!(
            matches!(ticket_a.rx.try_recv(), Err(TryRecvError::Empty)),
            "the hung clear stays pending"
        );

        let started = Instant::now();
        let ticket_h = sys
            .request_clear(healthy, t2, true)
            .expect("healthy ticket");
        assert!(
            sys.wait_clear(ticket_h, Duration::from_millis(500)),
            "a healthy window must be cleared promptly while another window is hung"
        );
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "healthy clear waited on the hung window: {:?}",
            started.elapsed()
        );
        assert_eq!(ops.marker(healthy), None);
        assert_eq!(ops.region(healthy), None);
        assert_eq!(
            ops.clear_calls(hung),
            1,
            "the duplicate hung request was coalesced, not executed by another worker"
        );

        ops.release(hung);
        assert!(sys.wait_clear(ticket_a, Duration::from_secs(1)));
        assert!(sys.wait_clear(ticket_b, Duration::from_secs(1)));
        assert_eq!(ops.marker(hung), None);
        assert_eq!(ops.region(hung), None);
        assert_eq!(
            ops.clear_calls(hung),
            1,
            "both waiters observed the one coalesced clear"
        );
    }

    #[test]
    fn stale_clear_from_removed_park_is_rejected_after_repark() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let id = 30isize;
        let first = next_region_token();
        sys.request_install(id, first, shape(0));
        wait_marker(&ops, id, Some(first));

        // A repark starts before the old park's clear request reaches the coordinator.
        let second = next_region_token();
        let second_shape = shape(200);
        sys.request_install(id, second, second_shape.clone());
        wait_marker(&ops, id, Some(second));

        let stale_ticket = sys.request_clear(id, first, true).expect("stale ticket");
        assert!(
            !sys.wait_clear(stale_ticket, Duration::from_millis(100)),
            "a clear for an older park token must not confirm after a repark"
        );
        assert_eq!(
            ops.marker(id),
            Some(second),
            "the newer park keeps its Planor marker"
        );
        assert_eq!(ops.region(id), Some(second_shape));
        assert_eq!(
            ops.clear_calls(id),
            0,
            "the stale clear never reached the region syscall"
        );

        // A late older install request is also ignored while the newer token owns the window.
        let old_shape = shape(400);
        sys.request_install(id, first, old_shape);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(ops.marker(id), Some(second));
        assert_eq!(ops.region(id), Some(shape(200)));

        let clear_ticket = sys.request_clear(id, second, true).expect("clear ticket");
        assert!(sys.wait_clear(clear_ticket, Duration::from_secs(1)));
        assert_eq!(ops.marker(id), None);
        assert_eq!(ops.region(id), None);
    }

    #[test]
    fn unconfirmed_clear_times_out_and_keeps_its_planor_region() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let id = 40isize;
        let token = next_region_token();
        sys.request_install(id, token, shape(0));
        wait_marker(&ops, id, Some(token));

        ops.hang(id);
        let ticket = sys.request_clear(id, token, true).expect("ticket");
        assert!(ops.wait_entered(id));
        let started = Instant::now();
        assert!(
            !sys.wait_clear(ticket, Duration::from_millis(60)),
            "a hung clear must not report success"
        );
        assert!(
            started.elapsed() < Duration::from_millis(400),
            "wait_clear must stay bounded: {:?}",
            started.elapsed()
        );
        assert_eq!(
            ops.marker(id),
            Some(token),
            "the Planor marker stays for recovery while the clear is unconfirmed"
        );

        ops.release(id);
        let retry = sys.request_clear(id, token, true).expect("retry");
        assert!(sys.wait_clear(retry, Duration::from_secs(1)));
        assert_eq!(ops.marker(id), None);
    }

    #[test]
    fn failed_clear_keeps_its_region_retains_unknown_and_retries_with_the_owned_token() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let id = 60isize;
        let token = next_region_token();
        sys.request_install(id, token, shape(0));
        wait_marker(&ops, id, Some(token));
        ops.fail_next_clear(id);
        let first = sys.request_clear(id, token, true).expect("first");
        assert!(!sys.wait_clear(first, Duration::from_secs(1)));
        assert_eq!(
            ops.marker(id),
            Some(token),
            "a failed clear leaves the marker for recovery"
        );
        assert!(
            !sys.restore_quiescent(id),
            "failure retains ownership in Unknown, never no owner"
        );

        let retry = sys.request_clear(id, token, true).expect("retry");
        assert!(
            sys.wait_clear(retry, Duration::from_secs(1)),
            "a retry carrying the owned park token clears the still-marked region"
        );
        assert_eq!(ops.marker(id), None);
        assert_eq!(ops.region(id), None);
        assert!(sys.restore_quiescent(id));
    }

    #[test]
    fn app_region_changed_after_marker_is_preserved_when_clear_runs() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let id = 50isize;
        let token = next_region_token();
        sys.request_install(id, token, shape(0));
        wait_marker(&ops, id, Some(token));
        let app = shape(900);
        ops.replace_region_with_app_shape(id, app.clone());

        let ticket = sys.request_clear(id, token, true).expect("ticket");
        assert!(sys.wait_clear(ticket, Duration::from_secs(1)));
        assert_eq!(
            ops.region(id),
            Some(app),
            "an app-owned region replacing the Planor shape must stay"
        );
        assert_eq!(
            ops.marker(id),
            None,
            "the Planor marker is removed so a later clear cannot remove the app region"
        );
        assert_eq!(ops.hash(id), None, "the Planor hash is removed too");
    }

    #[test]
    fn repark_over_an_app_replaced_region_keeps_the_app_region() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let id = 55isize;
        let first = next_region_token();
        sys.request_install(id, first, shape(0));
        wait_marker(&ops, id, Some(first));
        let app = shape(900);
        ops.replace_region_with_app_shape(id, app.clone());

        let second = next_region_token();
        sys.request_install(id, second, shape(10));
        let until = Instant::now() + Duration::from_secs(2);
        while ops.install_calls(id) < 2 {
            assert!(Instant::now() < until, "repark install did not run");
            std::thread::sleep(Duration::from_millis(2));
        }
        let until = Instant::now() + Duration::from_secs(2);
        while ops.marker(id).is_some() || ops.hash(id).is_some() {
            assert!(Instant::now() < until, "stale Planor properties remain");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            ops.region(id),
            Some(app),
            "repark over an app-replaced region must keep the app region"
        );
        assert!(
            !sys.park_active(id, second, &shape(10)),
            "the preserved app-region park is not an active Planor region park"
        );
    }

    #[test]
    fn automatic_clear_never_touches_a_marker_without_in_process_ownership() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let id = 70isize;
        ops.plant_legacy_marker(id, 1, shape(0));
        let ticket = sys
            .request_clear(id, next_region_token(), true)
            .expect("ticket");
        assert!(
            sys.wait_clear(ticket, Duration::from_secs(1)),
            "no backend clear runs, coordinator settles as no-op"
        );
        assert_eq!(
            ops.clear_calls(id),
            0,
            "the backend clear must not run without an in-process ownership proof"
        );
        assert_eq!(ops.marker(id), Some(1), "the legacy marker stays");
        assert_eq!(ops.region(id), Some(shape(0)), "the legacy region stays");
        assert_eq!(ops.marked_clear_calls(id), 0);
    }

    #[test]
    fn backend_clear_rejects_a_marker_without_hash() {
        let ops = FakeOps::new();
        let token = next_region_token();
        let id = 72isize;
        ops.plant_legacy_marker(id, token, shape(0));
        let owned = OwnedRegion {
            token,
            shape: shape(0),
        };
        let outcome = ops.clear_region(id, &owned);
        assert_eq!(outcome, RegionOutcome::Unknown);
        assert_eq!(ops.marker(id), Some(token), "legacy no-hash marker stays");
        assert_eq!(ops.region(id), Some(shape(0)), "its region stays");
    }

    #[test]
    fn user_confirmed_repair_clear_clears_a_marked_region_without_a_token() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let id = 71isize;
        ops.plant_legacy_marker(id, 1, shape(0));
        let ticket = sys.request_repair_clear(id, true).expect("repair ticket");
        assert!(sys.wait_clear(ticket, Duration::from_secs(1)));
        assert_eq!(ops.marked_clear_calls(id), 1);
        assert_eq!(ops.clear_calls(id), 0, "not an automatic ownership clear");
        assert_eq!(ops.marker(id), None);
        assert_eq!(ops.region(id), None);
    }

    #[test]
    fn install_pending_is_true_before_any_marker_is_visible() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let id = 80isize;
        let token = next_region_token();
        ops.hang(id);
        sys.request_install(id, token, shape(0));
        assert!(
            ops.wait_entered(id),
            "the install worker must reach the blocked backend call"
        );
        assert_eq!(ops.marker(id), None, "no marker is visible yet");
        assert!(
            sys.install_pending(id),
            "a running install is pending even without a marker"
        );
        assert_eq!(sys.latest_token_for_test(id), Some(token));
        assert!(
            !sys.restore_quiescent(id),
            "restore must not report quiescent while an install is pending"
        );
        ops.release(id);
        wait_marker(&ops, id, Some(token));
        let until = Instant::now() + Duration::from_secs(2);
        while sys.install_pending(id) {
            assert!(Instant::now() < until, "install did not finish");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn dispatch_failure_leaves_no_stale_latest_token() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let id = 90isize;
        let failed = next_region_token();
        sys.set_fail_dispatch(true);
        sys.request_install(id, failed, shape(0));
        assert_eq!(
            sys.latest_token_for_test(id),
            None,
            "a dispatch failure must not leak latest_token"
        );
        assert_eq!(ops.install_calls(id), 0);
        assert!(!sys.install_pending(id));

        sys.set_fail_dispatch(false);
        let later = next_region_token();
        let ticket = sys.request_clear(id, later, true).expect("clear ticket");
        assert!(
            sys.wait_clear(ticket, Duration::from_secs(1)),
            "a later clear must not be rejected as stale by a leaked failed-install token"
        );
        assert_eq!(
            ops.clear_calls(id),
            0,
            "no ownership proof exists, so the backend is never touched"
        );
    }

    #[test]
    fn failure_at_every_install_and_clear_step_keeps_no_planor_region_without_marker() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        // Install crash after steps 1 (hash), 2 (marker), 3 (region).
        for (i, step) in [1u8, 2, 3].into_iter().enumerate() {
            let id = 100 + i as isize;
            let token = next_region_token();
            ops.crash_after_step(id, step);
            sys.request_install(id, token, shape(0));
            let until = Instant::now() + Duration::from_secs(2);
            while sys.install_pending(id) {
                assert!(Instant::now() < until, "install crash did not settle");
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(
                ops.region(id).is_none() || (ops.marker(id).is_some() && ops.hash(id).is_some()),
                "step {step}: a Planor region must never exist without marker and hash"
            );
            // Failure retains ownership in Unknown, never "no owner"; a clear with the token
            // resolves it.
            assert!(
                !sys.restore_quiescent(id),
                "failed install retains ownership in Unknown until a confirmed clear"
            );
            let clear = sys.request_clear(id, token, true).expect("clear");
            assert!(sys.wait_clear(clear, Duration::from_secs(1)));
            assert!(ops.region(id).is_none());
            assert!(ops.marker(id).is_none());
            assert!(ops.hash(id).is_none());
        }
        // Clear crash after steps 4 (region), 5 (marker), 6 (hash).
        for (i, step) in [4u8, 5, 6].into_iter().enumerate() {
            let id = 110 + i as isize;
            let token = next_region_token();
            sys.request_install(id, token, shape(0));
            wait_marker(&ops, id, Some(token));
            ops.crash_after_step(id, step);
            let ticket = sys.request_clear(id, token, true).expect("clear");
            assert!(
                !sys.wait_clear(ticket, Duration::from_millis(80)),
                "crash at clear step {step} must not report confirmed"
            );
            assert!(
                ops.region(id).is_none() || (ops.marker(id).is_some() && ops.hash(id).is_some()),
                "clear step {step}: Planor region without marker/hash"
            );
            // Retry with the token (Unknown retained) finishes the clear.
            let retry = sys.request_clear(id, token, true).expect("retry");
            assert!(sys.wait_clear(retry, Duration::from_secs(1)));
            assert!(ops.region(id).is_none() && ops.marker(id).is_none() && ops.hash(id).is_none());
        }
        // Repair (user-confirmed) crash after steps 7 (region) and 8 (marker).
        for (i, step) in [7u8, 8].into_iter().enumerate() {
            let id = 120 + i as isize;
            ops.plant_legacy_marker(id, 1, shape(0));
            ops.crash_after_step(id, step);
            let ticket = sys.request_repair_clear(id, true).expect("repair");
            assert!(
                !sys.wait_clear(ticket, Duration::from_millis(120)),
                "crash at repair step {step} must not report confirmed"
            );
            assert!(
                ops.region(id).is_none() || (ops.marker(id).is_some() && ops.hash(id).is_some()),
                "repair step {step}: Planor region without marker/hash"
            );
            let retry = sys.request_repair_clear(id, true).expect("repair retry");
            assert!(sys.wait_clear(retry, Duration::from_secs(1)));
            assert!(ops.region(id).is_none() && ops.marker(id).is_none());
        }
    }

    #[test]
    fn n_hung_hwnds_never_exceed_the_fixed_worker_pool() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        assert_eq!(sys.workers_spawned(), REGION_WORKER_LIMIT);
        let n = 10usize;
        let mut ids = Vec::new();
        for i in 0..n {
            let id = 200 + i as isize;
            let token = next_region_token();
            sys.request_install(id, token, shape(0));
            wait_marker(&ops, id, Some(token));
            ops.hang(id);
            ids.push((id, token));
        }
        let mut tickets = Vec::new();
        for &(id, token) in &ids {
            tickets.push((
                id,
                sys.request_clear(id, token, true).expect("clear ticket"),
            ));
        }
        assert!(
            ops.wait_entered_count(REGION_WORKER_LIMIT),
            "the bounded pool workers should enter hung clears"
        );
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(
            ops.entered_count(),
            REGION_WORKER_LIMIT,
            "no fifth worker may spawn for additional hung HWNDs"
        );
        assert_eq!(
            sys.workers_spawned(),
            REGION_WORKER_LIMIT,
            "the pool is spawned once with K workers"
        );
        let confirmed = sys.wait_clear_tickets(tickets, Duration::from_millis(120));
        assert!(confirmed.is_empty(), "hung clears cannot confirm");
        for (id, _) in ids {
            ops.release(id);
        }
        // Let the workers finish and exit cleanly.
        std::thread::sleep(Duration::from_millis(250));
    }

    #[test]
    fn restore_with_twenty_hung_windows_is_bounded_by_one_shared_deadline() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let n = 20usize;
        let mut ids = Vec::new();
        for i in 0..n {
            let id = 300 + i as isize;
            let token = next_region_token();
            sys.request_install(id, token, shape(0));
            wait_marker(&ops, id, Some(token));
            ops.hang(id);
            sys.fence(id);
            ids.push((id, token));
        }
        let started = Instant::now();
        let mut tickets = Vec::new();
        for &(id, token) in &ids {
            tickets.push((
                id,
                sys.request_clear(id, token, true).expect("clear ticket"),
            ));
        }
        let confirmed = sys.wait_clear_tickets(tickets, Duration::from_millis(160));
        let elapsed = started.elapsed();
        assert!(confirmed.is_empty(), "hung windows must not confirm");
        assert!(
            elapsed < Duration::from_millis(700),
            "20 hung windows must share one deadline, not 20 waits: {:?}",
            elapsed
        );
        assert_eq!(sys.workers_spawned(), REGION_WORKER_LIMIT);
        for (id, _) in ids {
            ops.release(id);
        }
        std::thread::sleep(Duration::from_millis(250));
    }

    #[test]
    fn fence_blocks_new_installs_and_cancels_queued_ones() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let id = 400isize;
        let first = next_region_token();
        sys.fence(id);
        sys.request_install(id, first, shape(0));
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(ops.install_calls(id), 0, "fenced HWND gets no install");
        assert_eq!(sys.latest_token_for_test(id), None);
        assert!(!sys.park_active(id, first, &shape(0)));
        sys.unfence(id);
        let second = next_region_token();
        sys.request_install(id, second, shape(0));
        wait_marker(&ops, id, Some(second));
    }

    #[test]
    fn fence_cancels_a_queued_install_before_it_runs() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        // Occupy all K workers with hung clears so the install stays queued in desired.
        let mut blockers = Vec::new();
        for i in 0..REGION_WORKER_LIMIT {
            let id = 500 + i as isize;
            let token = next_region_token();
            sys.request_install(id, token, shape(0));
            wait_marker(&ops, id, Some(token));
            ops.hang(id);
            let _ = sys.request_clear(id, token, true);
            blockers.push((id, token));
        }
        assert!(
            ops.wait_entered_count(REGION_WORKER_LIMIT),
            "all workers should be occupied"
        );
        let id = 550isize;
        let token = next_region_token();
        sys.request_install(id, token, shape(0));
        assert!(
            sys.install_pending(id),
            "install is queued while pool is busy"
        );
        sys.fence(id);
        assert!(
            !sys.install_pending(id),
            "fence cancels the queued install before it can run"
        );
        for (id, _) in blockers {
            ops.release(id);
        }
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(ops.install_calls(id), 0, "cancelled install never ran");
    }
}
