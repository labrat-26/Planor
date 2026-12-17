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
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use windows_sys::Win32::{
    Foundation::{CloseHandle, FILETIME, HANDLE, RECT as WinRect, STILL_ACTIVE},
    Graphics::Gdi::{
        CombineRgn, CreateRectRgn, DeleteObject, GetRegionData, GetWindowRgn, RDH_RECTANGLES,
        RGN_DIFF, RGNDATA, RGNDATAHEADER, SetWindowRgn,
    },
    System::Threading::{
        GetCurrentProcess, GetExitCodeProcess, GetProcessTimes, OpenProcess,
        PROCESS_QUERY_LIMITED_INFORMATION,
    },
    UI::{
        HiDpi::GetDpiForWindow,
        WindowsAndMessaging::{
            GetPropW, GetWindowRect, GetWindowThreadProcessId, IsWindow, RemovePropW, SetPropW,
        },
    },
};

pub(crate) type RegionToken = u64;
const PARKED_REGION_PROP: &str = "Planor.Parked.HidingRegion";
const PARKED_REGION_HASH_PROP: &str = "Planor.Parked.RegionHash";
const PARKED_REGION_OWNER_PID_PROP: &str = "Planor.Parked.OwnerPid";

// Window properties are pointer-sized and RegionToken packs the 32-bit process identity into
// the high half and a 32-bit sequence into the low half. This code only supports x64 Windows.
const _: () = assert!(std::mem::size_of::<usize>() == 8);
const _: () = assert!(std::mem::size_of::<RegionToken>() == 8);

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

fn parked_region_owner_pid_tag() -> Vec<u16> {
    crate::wide(PARKED_REGION_OWNER_PID_PROP)
}

static REGION_TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

fn mix_process_identity(pid: u32, created: u64) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in pid.to_le_bytes().into_iter().chain(created.to_le_bytes()) {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    if h == 0 { 0x9e37_79b9 } else { h }
}

fn process_creation_time_handle(handle: HANDLE) -> Option<u64> {
    let mut creation = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut exit = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut kernel = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut user = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let ok =
        unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) } != 0;
    ok.then(|| ((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64)
}

/// Per-process identity mixed from PID and process creation time. A reused PID gets a different
/// identity, so a dead process's marker never looks local.
fn process_identity() -> u32 {
    static IDENTITY: OnceLock<u32> = OnceLock::new();
    *IDENTITY.get_or_init(|| {
        let created = process_creation_time_handle(unsafe { GetCurrentProcess() }).unwrap_or(0);
        mix_process_identity(std::process::id(), created)
    })
}

/// Next ownership token. High 32 bits are the process identity (PID + creation time hash); low
/// 32 bits are a monotonic sequence. Marker ownership compares this identity AND the stored
/// OwnerPid property, so a reused PID cannot make a dead process's marker look local.
pub(crate) fn next_region_token() -> RegionToken {
    let seq = REGION_TOKEN_SEQ.fetch_add(1, Ordering::Relaxed) & 0xFFFF_FFFF;
    ((process_identity() as u64) << 32) | seq.max(1)
}

fn is_local_token(token: RegionToken) -> bool {
    (token >> 32) as u32 == process_identity()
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

fn owner_pid_value(id: isize) -> Option<u32> {
    unsafe {
        let p = GetPropW(id as _, parked_region_owner_pid_tag().as_ptr());
        (!p.is_null()).then_some(p as usize as u32)
    }
}

/// An in-process ownership proof requires BOTH the process identity in the marker token AND the
/// OwnerPid property equal to this process's PID.
fn marker_is_local(id: isize, token: RegionToken) -> bool {
    is_local_token(token) && owner_pid_value(id) == Some(std::process::id())
}

/// Whether `pid` is a live process with `expected_identity` (PID + process creation time). An
/// exited process whose handle is still open has a non-STILL_ACTIVE exit code; a reused PID has a
/// different creation time and therefore a different identity.
fn process_alive_with_identity(pid: u32, expected_identity: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return process_identity() == expected_identity;
    }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return false;
        }
        let mut code = 0u32;
        let still_active = GetExitCodeProcess(h, &mut code) != 0 && code == STILL_ACTIVE as u32;
        let alive = still_active
            && process_creation_time_handle(h)
                .is_some_and(|created| mix_process_identity(pid, created) == expected_identity);
        CloseHandle(h);
        alive
    }
}

/// Legacy/old-format liveness (no identity stored in the marker): check STILL_ACTIVE so an exited
/// process object that is still open does not look alive.
fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return false;
        }
        let mut code = 0u32;
        let alive = GetExitCodeProcess(h, &mut code) != 0 && code == STILL_ACTIVE as u32;
        CloseHandle(h);
        alive
    }
}

fn token_owner_alive(id: isize, token: RegionToken) -> bool {
    if let Some(pid) = owner_pid_value(id) {
        return process_alive_with_identity(pid, (token >> 32) as u32);
    }
    // Legacy markers have no OwnerPid property: a token generated by this live process (same
    // identity) is live, and an old-format token whose high 32 bits name a running PID is treated
    // as live conservatively so repair skips a running daemon's marker.
    if is_local_token(token) {
        return true;
    }
    let pid = (token >> 32) as u32;
    pid != 0 && process_alive(pid)
}

/// Whether the marked window belongs to a still-running Planor process (repair must skip it).
pub(crate) fn marker_owner_alive(id: isize) -> bool {
    marker_value(id).is_some_and(|token| token_owner_alive(id, token))
}

#[cfg(test)]
pub(crate) fn owner_pid_prop_for_test(id: isize) -> Option<u32> {
    owner_pid_value(id)
}

#[cfg(test)]
pub(crate) fn owner_pid_tag_for_test() -> Vec<u16> {
    parked_region_owner_pid_tag()
}

#[cfg(test)]
pub(crate) fn process_identity_for_test() -> u32 {
    process_identity()
}

#[cfg(test)]
pub(crate) fn process_identity_with_for_test(pid: u32, created: u64) -> u32 {
    mix_process_identity(pid, created)
}

#[cfg(test)]
pub(crate) fn process_creation_time_for_handle_test(handle: isize) -> Option<u64> {
    process_creation_time_handle(handle as HANDLE)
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
    /// Canonical rect list that `GetWindowRgn` returned right after this install applied the
    /// region (falls back to the shape's canonical rects). A DPI-virtualized target or a GDI
    /// decomposition difference can make the read-back differ from the built shape; the
    /// recorded applied rects still identify our region tolerantly, without relying on a hash.
    pub applied: RegionRects,
}

pub(crate) type RegionRect = (i32, i32, i32, i32);

/// Canonical, decomposition-independent rectangle list of a GDI region (rows merged vertically).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(crate) struct RegionRects(pub Vec<RegionRect>);

impl RegionRects {
    pub(crate) fn from_rects(rects: impl IntoIterator<Item = RegionRect>) -> Self {
        Self(canonicalize_rects(rects))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Canonicalize a rect list into maximal horizontal bands with merged x intervals, so two
/// decompositions of the same geometric region compare equal.
fn canonicalize_rects(rects: impl IntoIterator<Item = RegionRect>) -> Vec<RegionRect> {
    let rects: Vec<RegionRect> = rects
        .into_iter()
        .filter(|&(l, t, r, b)| r > l && b > t)
        .collect();
    if rects.is_empty() {
        return Vec::new();
    }
    let mut ys: Vec<i32> = rects.iter().flat_map(|r| [r.1, r.3]).collect();
    ys.sort_unstable();
    ys.dedup();
    let mut bands: Vec<(i32, i32, Vec<(i32, i32)>)> = Vec::new();
    for pair in ys.windows(2) {
        let (y0, y1) = (pair[0], pair[1]);
        if y1 <= y0 {
            continue;
        }
        let mut ints: Vec<(i32, i32)> = rects
            .iter()
            .filter(|r| r.1 <= y0 && r.3 >= y1)
            .map(|r| (r.0, r.2))
            .collect();
        if ints.is_empty() {
            continue;
        }
        ints.sort_unstable();
        let mut merged: Vec<(i32, i32)> = Vec::new();
        for (l, r) in ints {
            if let Some(last) = merged.last_mut()
                && l <= last.1
            {
                if r > last.1 {
                    last.1 = r;
                }
            } else {
                merged.push((l, r));
            }
        }
        if let Some(prev) = bands.last_mut()
            && prev.1 == y0
            && prev.2 == merged
        {
            prev.1 = y1;
        } else {
            bands.push((y0, y1, merged));
        }
    }
    let mut out = Vec::new();
    for (y0, y1, ints) in bands {
        for (l, r) in ints {
            out.push((l, y0, r, y1));
        }
    }
    out
}

/// Canonical rect list of the region a [`RegionShape`] builds (window minus every cut rect),
/// computed purely from the geometry so it works for every backend.
pub(crate) fn shape_rects(shape: &RegionShape) -> RegionRects {
    let w = shape.outer.w.max(1);
    let h = shape.outer.h.max(1);
    let cuts: Vec<RegionRect> = shape
        .bounds
        .iter()
        .map(|m| {
            (
                m.x - shape.outer.x,
                m.y - shape.outer.y,
                m.x + m.w - shape.outer.x,
                m.y + m.h - shape.outer.y,
            )
        })
        .filter(|&(l, t, r, b)| r > l && b > t)
        .collect();
    if cuts.is_empty() {
        return RegionRects::from_rects([(0, 0, w, h)]);
    }
    let mut xs = vec![0, w];
    let mut ys = vec![0, h];
    for &(l, t, r, b) in &cuts {
        for x in [l, r] {
            if x > 0 && x < w {
                xs.push(x);
            }
        }
        for y in [t, b] {
            if y > 0 && y < h {
                ys.push(y);
            }
        }
    }
    xs.sort_unstable();
    xs.dedup();
    ys.sort_unstable();
    ys.dedup();
    let mut cells = Vec::new();
    for yw in ys.windows(2) {
        for xw in xs.windows(2) {
            let (x0, x1, y0, y1) = (xw[0], xw[1], yw[0], yw[1]);
            if x1 <= x0 || y1 <= y0 {
                continue;
            }
            let covered = cuts
                .iter()
                .any(|&(l, t, r, b)| x0 >= l && x0 < r && y0 >= t && y0 < b);
            if !covered {
                cells.push((x0, y0, x1, y1));
            }
        }
    }
    RegionRects::from_rects(cells)
}

/// Window process identity (pid + creation time), used to bind a persisted ownership row to the
/// exact window process and reject a reused HWND.
fn window_process_identity(id: isize) -> Option<(u32, u64)> {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(id as _, &mut pid);
        if pid == 0 {
            return None;
        }
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return Some((pid, 0));
        }
        let created = process_creation_time_handle(h).unwrap_or(0);
        CloseHandle(h);
        Some((pid, created))
    }
}

fn window_rect_and_dpi(id: isize) -> (Option<(i32, i32, i32, i32)>, Option<u32>) {
    unsafe {
        let mut r = WinRect::default();
        let rect =
            (GetWindowRect(id as _, &mut r) != 0).then_some((r.left, r.top, r.right, r.bottom));
        let dpi = GetDpiForWindow(id as _);
        (rect, (dpi > 0).then_some(dpi))
    }
}

fn ownership_row(
    id: isize,
    rects: &RegionRects,
    state: &str,
) -> Option<crate::db::RegionOwnershipRow> {
    let (pid, process_created) = window_process_identity(id)?;
    let (window_rect, dpi) = window_rect_and_dpi(id);
    Some(crate::db::RegionOwnershipRow {
        hwnd: id,
        pid,
        process_created,
        rects: rects.0.clone(),
        window_rect,
        dpi,
        app_version: crate::db::APP_VERSION.to_string(),
        build_commit: crate::db::BUILD_COMMIT.to_string(),
        state: state.to_string(),
    })
}

/// Persist an ownership row before a foreign-window region write. Returns false when the row
/// could not be stored (the install must not proceed without persisted proof).
fn persist_ownership_row(id: isize, rects: &RegionRects, state: &str) -> bool {
    let Some(row) = ownership_row(id, rects, state) else {
        crate::diag::trace(format!(
            "region ownership: cannot read window identity for hwnd {id:#x}"
        ));
        return false;
    };
    match crate::db::region_ownership_upsert(&row) {
        Ok(()) => true,
        Err(e) => {
            crate::diag::trace(format!(
                "region ownership: row write failed for hwnd {id:#x}: {e}"
            ));
            false
        }
    }
}

fn persist_ownership_applied(id: isize, rects: &RegionRects, state: &str) {
    let (window_rect, dpi) = window_rect_and_dpi(id);
    if let Err(e) =
        crate::db::region_ownership_update_applied(id, &rects.0, window_rect, dpi, state)
        && !persist_ownership_row(id, rects, state)
    {
        crate::diag::trace(format!(
            "region ownership: applied row update failed for hwnd {id:#x}: {e}"
        ));
    }
}

fn persist_ownership_state(id: isize, state: &str) {
    if let Err(e) = crate::db::region_ownership_set_state(id, state) {
        crate::diag::trace(format!(
            "region ownership: state {state} update failed for hwnd {id:#x}: {e}"
        ));
    }
}

fn restore_ownership_row_after_failed_install(
    id: isize,
    previous: Option<crate::db::RegionOwnershipRow>,
) {
    match previous {
        Some(row) => {
            if let Err(e) = crate::db::region_ownership_upsert(&row) {
                crate::diag::trace(format!(
                    "region ownership: previous row restore failed for hwnd {id:#x}: {e}"
                ));
            }
        }
        None => {
            if let Err(e) = crate::db::region_ownership_delete(id) {
                crate::diag::trace(format!(
                    "region ownership: row cleanup failed for hwnd {id:#x}: {e}"
                ));
            }
        }
    }
}

fn persisted_row_rects(row: &crate::db::RegionOwnershipRow) -> RegionRects {
    RegionRects::from_rects(row.rects.iter().copied())
}

fn persisted_row_identity_matches(id: isize, row: &crate::db::RegionOwnershipRow) -> bool {
    window_process_identity(id).is_some_and(|(pid, created)| {
        pid == row.pid && (row.process_created == 0 || created == row.process_created)
    })
}

/// True when the active persisted row for `id` matches the window identity and `cur` rect list.
fn persisted_row_proves_current(id: isize, cur: &RegionRects) -> bool {
    let Ok(Some(row)) = crate::db::region_ownership_get(id) else {
        return false;
    };
    if row.state == crate::db::REGION_STATE_CLEARED {
        return false;
    }
    persisted_row_identity_matches(id, &row) && persisted_row_rects(&row) == *cur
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
    /// The bounded install probe failed (hung/starting window): install dropped.
    ProbeFailed,
    /// The marker belongs to a still-running Planor process; user repair must skip it.
    LiveOwner,
    /// A newer request replaced this one before a worker ran it.
    Superseded,
}

impl RegionOutcome {
    fn clear_confirmed(self) -> bool {
        matches!(self, Self::Cleared | Self::PreservedApp | Self::NoMarker)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum InstallOutcome {
    /// Installed successfully; carries the exact canonical rect list read back from
    /// `GetWindowRgn` immediately after `SetWindowRgn` (the effective ownership proof).
    Installed(RegionRects),
    /// Existing app/foreign region (or a same-process marker whose current region hash no longer
    /// matches) was kept; the window must park far away and gets no Planor region.
    PreservedApp,
    /// The bounded responsiveness probe failed (hung/starting window): install dropped.
    ProbeFailed,
    /// Install failed or rollback was uncertain; the coordinator keeps ownership in Unknown.
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RegionReadNow {
    NoRegion,
    Rects(RegionRects),
    Error,
}

pub(crate) trait RegionBackend: Send + Sync + 'static {
    fn install_region(
        &self,
        id: isize,
        token: RegionToken,
        shape: &RegionShape,
        known_owner: Option<&OwnedRegion>,
    ) -> InstallOutcome;
    /// Clear a hiding region owned by this process. `owner` is the coordinator's proof; the
    /// backend verifies marker token, stored hash and current region against the recorded
    /// applied rects / shape before changing anything.
    fn clear_region(&self, id: isize, owner: &OwnedRegion) -> RegionOutcome;
    /// Clear a Planor-marked region without an ownership proof. ONLY the user-confirmed
    /// `planor repair-regions --confirm` command calls this; no automatic path may call it.
    fn clear_marked_region(&self, id: isize) -> RegionOutcome;
    /// Clear a region proven by a persisted `planor.db` ownership row: the window identity and
    /// current region rect list are re-verified against the row before any change.
    fn clear_adopted_region(
        &self,
        id: isize,
        expected: &RegionRects,
        pid: u32,
        process_created: u64,
    ) -> RegionOutcome;
    fn window_present(&self, id: isize) -> bool;
    fn identity_matches(&self, id: isize, pid: u32, process_created: u64) -> bool;
    fn read_region_rects(&self, id: isize) -> RegionReadNow;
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

/// Canonical rect list of a GDI region, read from `GetRegionData`.
fn region_rects_from_rgn(rgn: windows_sys::Win32::Graphics::Gdi::HRGN) -> Option<RegionRects> {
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
        let mut rects: Vec<RegionRect> = Vec::with_capacity(count);
        for i in 0..count {
            let r = *rects_ptr.add(i);
            if r.right > r.left && r.bottom > r.top {
                rects.push((r.left, r.top, r.right, r.bottom));
            }
        }
        Some(RegionRects::from_rects(rects))
    }
}

fn hash_region_rects(rects: &RegionRects) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    fnv_mix(&mut h, &(rects.0.len() as u32).to_le_bytes());
    for &(l, t, r, b) in &rects.0 {
        fnv_mix(&mut h, &l.to_le_bytes());
        fnv_mix(&mut h, &t.to_le_bytes());
        fnv_mix(&mut h, &r.to_le_bytes());
        fnv_mix(&mut h, &b.to_le_bytes());
    }
    h.max(1)
}

/// 64-bit FNV-1a hash of the normalized (canonical) rectangles of a GDI region.
fn region_hash_from_rgn(rgn: windows_sys::Win32::Graphics::Gdi::HRGN) -> Option<u64> {
    region_rects_from_rgn(rgn).map(|r| hash_region_rects(&r))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CurrentRegion {
    NoRegion,
    Hash(u64),
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CurrentRects {
    NoRegion,
    Rects(RegionRects),
    Error,
}

fn current_region_rects(id: isize) -> CurrentRects {
    unsafe {
        let probe = CreateRectRgn(0, 0, 1, 1);
        if probe.is_null() {
            return CurrentRects::Error;
        }
        let kind = GetWindowRgn(id as _, probe);
        // ERROR (0): no region; NULLREGION (1): empty region, nothing to clear.
        if kind == 0 || kind == 1 {
            DeleteObject(probe as _);
            return CurrentRects::NoRegion;
        }
        let rects = region_rects_from_rgn(probe);
        DeleteObject(probe as _);
        match rects {
            Some(r) => CurrentRects::Rects(r),
            None => CurrentRects::Error,
        }
    }
}

fn current_region_hash(id: isize) -> CurrentRegion {
    match current_region_rects(id) {
        CurrentRects::NoRegion => CurrentRegion::NoRegion,
        CurrentRects::Rects(r) => CurrentRegion::Hash(hash_region_rects(&r)),
        CurrentRects::Error => CurrentRegion::Error,
    }
}

/// Clear the window region and verify the region we meant to clear is gone. Windows can return
/// success for the first cross-thread `SetWindowRgn(NULL)` while the previous region is still
/// reported on the window; a bounded retry makes the clear deterministic. A different region
/// appearing (for example the system's default rounded-corner region) means our region is gone.
fn clear_window_region(id: isize, still_ours: impl Fn(&RegionRects) -> bool) -> bool {
    for _ in 0..2 {
        if unsafe { SetWindowRgn(id as _, std::ptr::null_mut(), 1) } == 0 {
            return false;
        }
        match current_region_rects(id) {
            CurrentRects::NoRegion => return true,
            CurrentRects::Rects(r) if !still_ours(&r) => return true,
            CurrentRects::Rects(_) => continue,
            CurrentRects::Error => return false,
        }
    }
    false
}

#[cfg(test)]
pub(crate) fn current_rects_for_test(id: isize) -> Option<Vec<RegionRect>> {
    current_window_region_rects(id).map(|r| r.0)
}

/// Current canonical window-region rect list, or None when the window has no region / read error.
pub(crate) fn current_window_region_rects(id: isize) -> Option<RegionRects> {
    match current_region_rects(id) {
        CurrentRects::Rects(r) => Some(r),
        _ => None,
    }
}

/// Canonical rects of `window_w x window_h` (window-relative, origin 0,0) that are NOT covered by
/// `region`. Used by the detector to tell a caption/edge strip clip from a small rounded corner.
pub(crate) fn region_uncovered(window_w: i32, window_h: i32, region: &RegionRects) -> RegionRects {
    if window_w <= 0 || window_h <= 0 {
        return RegionRects::default();
    }
    let inside: Vec<RegionRect> = region
        .0
        .iter()
        .filter_map(|&(l, t, r, b)| {
            let (l, t, r, b) = (l.max(0), t.max(0), r.min(window_w), b.min(window_h));
            (r > l && b > t).then_some((l, t, r, b))
        })
        .collect();
    let mut xs = vec![0, window_w];
    let mut ys = vec![0, window_h];
    for &(l, t, r, b) in &inside {
        xs.push(l);
        xs.push(r);
        ys.push(t);
        ys.push(b);
    }
    xs.sort_unstable();
    xs.dedup();
    ys.sort_unstable();
    ys.dedup();
    let mut cells = Vec::new();
    for yw in ys.windows(2) {
        for xw in xs.windows(2) {
            let (x0, x1, y0, y1) = (xw[0], xw[1], yw[0], yw[1]);
            if x1 <= x0 || y1 <= y0 {
                continue;
            }
            let covered = inside
                .iter()
                .any(|&(l, t, r, b)| x0 >= l && x1 <= r && y0 >= t && y1 <= b);
            if !covered {
                cells.push((x0, y0, x1, y1));
            }
        }
    }
    RegionRects::from_rects(cells)
}

/// Window identity for repair/adoption listings (pid + process creation time).
pub(crate) fn window_identity_for_repair(id: isize) -> Option<(u32, u64)> {
    window_process_identity(id)
}

/// User-confirmed clear of an unmarked region whose current rect list equals `expected` (the
/// listed rects). Used only by `planor repair-regions --confirm`; never by an automatic path.
pub(crate) fn clear_user_confirmed_unmarked_region(id: isize, expected: &RegionRects) -> bool {
    if !crate::win32::responds_within(id, INSTALL_PROBE_MS) {
        return false;
    }
    if !matches!(current_region_rects(id), CurrentRects::Rects(ref r) if *r == *expected) {
        return false;
    }
    persist_ownership_state(id, crate::db::REGION_STATE_CLEARING);
    if !clear_window_region(id, |r| r == expected) {
        return false;
    }
    remove_planor_props_after_adoption(id);
    persist_ownership_state(id, crate::db::REGION_STATE_CLEARED);
    true
}

#[cfg(test)]
pub(crate) fn shape_rects_for_test(shape: &RegionShape) -> Vec<RegionRect> {
    shape_rects(shape).0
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

fn remove_owner_pid_if_value(id: isize, pid: u32) -> bool {
    if owner_pid_value(id) != Some(pid) {
        return false;
    }
    remove_prop_checked(id, &parked_region_owner_pid_tag())
}

/// Roll back our install properties after a failed install, only while they still hold our
/// token/hash/pid (an app that replaced them keeps its own). If `previous` holds an owned park's
/// marker/hash/pid (a failed repark whose SetWindowRgn left the old region in place), restore
/// those properties instead so a Planor region never remains without its marker/hash.
fn rollback_install_props(
    id: isize,
    token: RegionToken,
    hash: u64,
    pid: u32,
    previous: Option<(RegionToken, u64, u32)>,
) -> bool {
    if marker_value(id) != Some(token) {
        return true;
    }
    let hash_tag = parked_region_hash_tag();
    let marker_tag = parked_region_tag();
    let pid_tag = parked_region_owner_pid_tag();
    match previous {
        Some((old_marker, old_hash, old_pid)) => {
            let hash_ok = set_prop(id, &hash_tag, old_hash as usize)
                || stored_hash_value(id) == Some(old_hash);
            let pid_ok =
                set_prop(id, &pid_tag, old_pid as usize) || owner_pid_value(id) == Some(old_pid);
            let marker_ok = set_prop(id, &marker_tag, old_marker as usize)
                || marker_value(id) == Some(old_marker);
            hash_ok && pid_ok && marker_ok
        }
        None => {
            let marker_ok = remove_marker_if_token(id, token);
            let pid_ok = remove_owner_pid_if_value(id, pid);
            let hash_ok = remove_hash_if_value(id, hash);
            marker_ok && pid_ok && hash_ok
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

fn precheck_existing_region(
    id: isize,
    cleanup_own_mismatch: bool,
    known_owner: Option<&OwnedRegion>,
) -> ExistingRegion {
    if let Some(m) = marker_value(id) {
        if !marker_is_local(id, m) {
            // Legacy marker value, another Planor process, or a reused PID (identity or OwnerPid
            // mismatch): NEVER cleared or overwritten automatically.
            return ExistingRegion::Preserve;
        }
        let Some(stored) = stored_hash_value(id) else {
            // Marker without hash (legacy): never cleared or overwritten automatically.
            return ExistingRegion::Preserve;
        };
        let pid = std::process::id();
        match current_region_rects(id) {
            CurrentRects::Error => ExistingRegion::Fail,
            CurrentRects::NoRegion => {
                // Marker+hash but no region: stale partial state from this process. Remove only our
                // properties and park far away.
                if cleanup_own_mismatch
                    && (!remove_marker_if_token(id, m)
                        || !remove_owner_pid_if_value(id, pid)
                        || !remove_hash_if_value(id, stored))
                {
                    return ExistingRegion::Fail;
                }
                ExistingRegion::Preserve
            }
            CurrentRects::Rects(cur) => {
                let hash_matches = hash_region_rects(&cur) == stored;
                // Tolerant ownership: the same geometry Planor recorded for this owner (or built
                // from its shape) is ours even when the hash property disagrees or GetWindowRgn
                // returns scaled rects for a DPI-virtualized target window.
                let owner_matches = known_owner.is_some_and(|o| {
                    o.token == m && (cur == o.applied || cur == shape_rects(&o.shape))
                });
                if hash_matches || owner_matches {
                    ExistingRegion::Installable
                } else {
                    // Another process/app replaced the region after our marker: remove only our
                    // marker, OwnerPid and hash, keep the app region, park far away.
                    if cleanup_own_mismatch
                        && (!remove_marker_if_token(id, m)
                            || !remove_owner_pid_if_value(id, pid)
                            || !remove_hash_if_value(id, stored))
                    {
                        return ExistingRegion::Fail;
                    }
                    ExistingRegion::Preserve
                }
            }
        }
    } else {
        match current_region_rects(id) {
            CurrentRects::Error => ExistingRegion::Fail,
            CurrentRects::NoRegion => {
                if cleanup_own_mismatch {
                    if stored_hash_value(id).is_some()
                        && !remove_prop_checked(id, &parked_region_hash_tag())
                    {
                        return ExistingRegion::Fail;
                    }
                    if owner_pid_value(id).is_some()
                        && !remove_prop_checked(id, &parked_region_owner_pid_tag())
                    {
                        return ExistingRegion::Fail;
                    }
                }
                ExistingRegion::Installable
            }
            CurrentRects::Rects(cur) => {
                // Unmarked region: only install over it when the coordinator's own confirmed owner
                // matches the current geometry (Planor's region lost its marker); otherwise it is
                // the application's region and stays untouched.
                let owner_matches =
                    known_owner.is_some_and(|o| cur == o.applied || cur == shape_rects(&o.shape));
                if owner_matches {
                    if cleanup_own_mismatch {
                        if stored_hash_value(id).is_some()
                            && !remove_prop_checked(id, &parked_region_hash_tag())
                        {
                            return ExistingRegion::Fail;
                        }
                        if owner_pid_value(id).is_some()
                            && !remove_prop_checked(id, &parked_region_owner_pid_tag())
                        {
                            return ExistingRegion::Fail;
                        }
                    }
                    ExistingRegion::Installable
                } else {
                    ExistingRegion::Preserve
                }
            }
        }
    }
}

/// Read-only preflight for `prepare_move_inner`. A window that is hung, already has an
/// unmarked/foreign region, or carries a legacy marker is not installable and parks far away.
///
/// This runs on the render and daemon threads, so it NEVER mutates marker/hash properties and
/// never performs the blocking 100 ms install probe. It is also skipped while the coordinator has
/// a queued or running operation for the HWND; all property cleanup and the bounded probe happen
/// only on the region worker (`Win32RegionOps::install_region`).
fn preflight_region_park(id: isize) -> bool {
    if is_fenced(id) || coordinator_busy(id) || coordinator_unknown(id) {
        return false;
    }
    if crate::win32::is_hung(id) {
        return false;
    }
    matches!(
        precheck_existing_region(id, false, None),
        ExistingRegion::Installable
    )
}

pub(crate) fn can_region_park(id: isize) -> bool {
    preflight_region_park(id)
}

pub(crate) struct Win32RegionOps;

/// Test-only: an isolated real-region coordinator so hung-window tests cannot occupy the shared
/// global worker pool or be starved by other tests using it.
#[cfg(test)]
pub(crate) fn new_win32_region_system() -> Arc<RegionSystem<Win32RegionOps>> {
    RegionSystem::new(Win32RegionOps)
}

impl RegionBackend for Win32RegionOps {
    fn install_region(
        &self,
        id: isize,
        token: RegionToken,
        shape: &RegionShape,
        known_owner: Option<&OwnedRegion>,
    ) -> InstallOutcome {
        #[cfg(test)]
        if let Some(outcome) = test_hooks::take_forced_install(id) {
            return outcome;
        }
        // A hung window never gets a new region: bounded probe right before any property change.
        // This is the ONLY place the blocking 100 ms probe runs (on the region worker).
        if !crate::win32::responds_within(id, INSTALL_PROBE_MS) {
            return InstallOutcome::ProbeFailed;
        }
        // Precheck: keep an unmarked app region, a legacy/foreign marker, or a same-process marker
        // whose current region hash differs from its stored hash and from our recorded region;
        // park far away instead.
        match precheck_existing_region(id, true, known_owner) {
            ExistingRegion::Fail => return InstallOutcome::Failed,
            ExistingRegion::Preserve => {
                if let Ok(Some(row)) = crate::db::region_ownership_get(id)
                    && persisted_row_identity_matches(id, &row)
                {
                    match current_region_rects(id) {
                        CurrentRects::NoRegion => {
                            persist_ownership_state(id, crate::db::REGION_STATE_CLEARED);
                        }
                        CurrentRects::Rects(cur) if cur != persisted_row_rects(&row) => {
                            let _ = crate::db::region_ownership_delete(id);
                        }
                        _ => {}
                    }
                }
                return InstallOutcome::PreservedApp;
            }
            ExistingRegion::Installable => {}
        }
        let Some(hash) = shape_hash(shape) else {
            return InstallOutcome::Failed;
        };
        // Persistent ownership proof BEFORE any property or SetWindowRgn write: even a crash
        // between this row and SetWindowRgn leaves the exact rect list recorded in planor.db.
        let planned = shape_rects(shape);
        let previous_row = crate::db::region_ownership_get(id).ok().flatten();
        if !persist_ownership_row(id, &planned, crate::db::REGION_STATE_INSTALLING) {
            return InstallOutcome::Failed;
        }
        #[cfg(test)]
        test_hooks::crash_if_armed_after_row_write(id);
        // Remember an owned park's marker/hash/pid (repark) so a failed install can restore them
        // instead of leaving the old Planor region without properties.
        let previous = marker_value(id)
            .filter(|m| marker_is_local(id, *m))
            .and_then(|m| {
                stored_hash_value(id).and_then(|h| owner_pid_value(id).map(|p| (m, h, p)))
            });
        let pid = std::process::id();
        let hash_tag = parked_region_hash_tag();
        let pid_tag = parked_region_owner_pid_tag();
        let marker_tag = parked_region_tag();
        // Install order: hash property, OwnerPid property, marker property, then SetWindowRgn. A
        // crash at any step leaves no Planor region without its marker.
        if !set_prop(id, &hash_tag, hash as usize) {
            let rolled_back = match previous {
                Some((_, old_hash, _)) => {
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
            restore_ownership_row_after_failed_install(id, previous_row);
            return InstallOutcome::Failed;
        }
        if !set_prop(id, &pid_tag, pid as usize) {
            let rolled_back = match previous {
                Some((_, old_hash, old_pid)) => {
                    let hash_ok = set_prop(id, &hash_tag, old_hash as usize)
                        || stored_hash_value(id) == Some(old_hash);
                    let pid_ok = set_prop(id, &pid_tag, old_pid as usize)
                        || owner_pid_value(id) == Some(old_pid);
                    hash_ok && pid_ok
                }
                None => {
                    let hash_ok = remove_prop_checked(id, &hash_tag);
                    let pid_ok = remove_prop_checked(id, &pid_tag);
                    hash_ok && pid_ok
                }
            };
            if !rolled_back {
                crate::diag::trace(format!(
                    "region install: OwnerPid SetProp failed and rollback failed for hwnd {id:#x}"
                ));
            }
            restore_ownership_row_after_failed_install(id, previous_row);
            return InstallOutcome::Failed;
        }
        if !set_prop(id, &marker_tag, token as usize) {
            let rolled_back = match previous {
                Some((_, old_hash, old_pid)) => {
                    let hash_ok = set_prop(id, &hash_tag, old_hash as usize)
                        || stored_hash_value(id) == Some(old_hash);
                    let pid_ok = set_prop(id, &pid_tag, old_pid as usize)
                        || owner_pid_value(id) == Some(old_pid);
                    hash_ok && pid_ok
                }
                None => {
                    let hash_ok = remove_hash_if_value(id, hash);
                    let pid_ok = remove_owner_pid_if_value(id, pid);
                    hash_ok && pid_ok
                }
            };
            if !rolled_back {
                crate::diag::trace(format!(
                    "region install: marker SetProp failed and rollback failed for hwnd {id:#x}"
                ));
            }
            restore_ownership_row_after_failed_install(id, previous_row);
            return InstallOutcome::Failed;
        }
        #[cfg(test)]
        test_hooks::install_pause_if_armed(id);
        let rgn = build_region(shape);
        if rgn.is_null() {
            let rolled_back = rollback_install_props(id, token, hash, pid, previous);
            if !rolled_back {
                crate::diag::trace(format!(
                    "region install: region build failed and property rollback incomplete for hwnd {id:#x}"
                ));
            }
            restore_ownership_row_after_failed_install(id, previous_row);
            return InstallOutcome::Failed;
        }
        if unsafe { SetWindowRgn(id as _, rgn, 0) } == 0 {
            unsafe { DeleteObject(rgn as _) };
            // SetWindowRgn failure removes only our properties, and only if they still hold our
            // token/hash/pid (an app that replaced them keeps its own); a failed repark restores
            // the previous owned properties because the old region is still in place.
            let rolled_back = rollback_install_props(id, token, hash, pid, previous);
            if !rolled_back {
                crate::diag::trace(format!(
                    "region install: SetWindowRgn failed and property rollback incomplete for hwnd {id:#x}"
                ));
            }
            restore_ownership_row_after_failed_install(id, previous_row);
            return InstallOutcome::Failed;
        }
        #[cfg(test)]
        test_hooks::crash_if_armed_after_set_rgn(id);
        // Record the exact applied rect list read back from GetWindowRgn (a DPI-virtualized target
        // yields scaled rects here; they are still the effective ownership proof).
        let applied = match current_region_rects(id) {
            CurrentRects::Rects(r) => r,
            _ => planned,
        };
        persist_ownership_applied(id, &applied, crate::db::REGION_STATE_INSTALLED);
        InstallOutcome::Installed(applied)
    }

    fn clear_region(&self, id: isize, owned: &OwnedRegion) -> RegionOutcome {
        #[cfg(test)]
        if let Some(outcome) = test_hooks::take_forced_clear(id) {
            return outcome;
        }
        // A bounded probe before the owned clear keeps a hung window from pinning a worker.
        // This runs on the region worker; failure defers the clear with backoff.
        if !crate::win32::responds_within(id, INSTALL_PROBE_MS) {
            return RegionOutcome::ProbeFailed;
        }
        let pid = std::process::id();
        let live = current_region_rects(id);
        let expected_shape = shape_rects(&owned.shape);
        let matches_owned = |cur: &RegionRects| {
            (!owned.applied.is_empty() && cur == &owned.applied) || cur == &expected_shape
        };
        let Some(marker) = marker_value(id) else {
            // No marker. If the coordinator's confirmed owner still proves the current region is
            // exactly what Planor installed (its marker was removed by a hash-mismatch cleanup
            // while the region stayed), clear it. Otherwise remove only an orphan hash/OwnerPid
            // of ours and never touch the region.
            if let CurrentRects::Rects(cur) = &live
                && (matches_owned(cur) || persisted_row_proves_current(id, cur))
            {
                persist_ownership_state(id, crate::db::REGION_STATE_CLEARING);
                if !clear_window_region(id, |r| r == cur || matches_owned(r)) {
                    return RegionOutcome::Failed;
                }
                if let Some(h) = stored_hash_value(id) {
                    if Some(h) == shape_hash(&owned.shape)
                        && !remove_prop_checked(id, &parked_region_hash_tag())
                    {
                        return RegionOutcome::Failed;
                    }
                }
                if owner_pid_value(id) == Some(pid)
                    && !remove_prop_checked(id, &parked_region_owner_pid_tag())
                {
                    return RegionOutcome::Failed;
                }
                persist_ownership_state(id, crate::db::REGION_STATE_CLEARED);
                return RegionOutcome::Cleared;
            }
            // The current region (if any) does not match our recorded geometry: the app changed
            // it or it is already absent. Drop a stale ownership row without touching the region.
            if let Ok(Some(row)) = crate::db::region_ownership_get(id) {
                if persisted_row_identity_matches(id, &row) {
                    if matches!(live, CurrentRects::NoRegion) {
                        persist_ownership_state(id, crate::db::REGION_STATE_CLEARED);
                    } else if matches!(live, CurrentRects::Rects(_)) {
                        let _ = crate::db::region_ownership_delete(id);
                    }
                }
            }
            if let Some(h) = stored_hash_value(id) {
                if Some(h) == shape_hash(&owned.shape)
                    && !remove_prop_checked(id, &parked_region_hash_tag())
                {
                    return RegionOutcome::Failed;
                }
            }
            if owner_pid_value(id) == Some(pid)
                && !remove_prop_checked(id, &parked_region_owner_pid_tag())
            {
                return RegionOutcome::Failed;
            }
            return RegionOutcome::NoMarker;
        };
        if marker != owned.token || owner_pid_value(id) != Some(pid) {
            // Another park/process owns the marker (including legacy tokens or a reused PID):
            // never touch it.
            return RegionOutcome::StaleToken;
        }
        let Some(stored) = stored_hash_value(id) else {
            // Legacy/no-proof marker: never cleared automatically.
            return RegionOutcome::Unknown;
        };
        match live {
            CurrentRects::Error => RegionOutcome::Unknown,
            CurrentRects::NoRegion => {
                // Region already gone (partial clear/crash): remove our properties marker-last.
                if !remove_marker_if_token(id, owned.token) {
                    return RegionOutcome::Failed;
                }
                if !remove_owner_pid_if_value(id, pid) {
                    return RegionOutcome::Failed;
                }
                if !remove_hash_if_value(id, stored) {
                    return RegionOutcome::Failed;
                }
                persist_ownership_state(id, crate::db::REGION_STATE_CLEARED);
                RegionOutcome::Cleared
            }
            CurrentRects::Rects(cur) => {
                let ours = hash_region_rects(&cur) == stored
                    || matches_owned(&cur)
                    || persisted_row_proves_current(id, &cur);
                if !ours {
                    // The app replaced our hiding region after we marked it: remove only our
                    // properties and keep the app region.
                    if !remove_marker_if_token(id, owned.token) {
                        return RegionOutcome::Failed;
                    }
                    if !remove_owner_pid_if_value(id, pid) {
                        return RegionOutcome::Failed;
                    }
                    if !remove_hash_if_value(id, stored) {
                        return RegionOutcome::Failed;
                    }
                    if let Ok(Some(row)) = crate::db::region_ownership_get(id)
                        && persisted_row_identity_matches(id, &row)
                    {
                        let _ = crate::db::region_ownership_delete(id);
                    }
                    return RegionOutcome::PreservedApp;
                }
                // Clear order: SetWindowRgn(NULL), then marker, OwnerPid, hash.
                persist_ownership_state(id, crate::db::REGION_STATE_CLEARING);
                if !clear_window_region(id, |r| r == &cur || matches_owned(r)) {
                    // Keep properties for a retry: a region without its marker must not be left.
                    return RegionOutcome::Failed;
                }
                if !remove_marker_if_token(id, owned.token) {
                    return RegionOutcome::Failed;
                }
                if !remove_owner_pid_if_value(id, pid) {
                    return RegionOutcome::Failed;
                }
                if !remove_hash_if_value(id, stored) {
                    return RegionOutcome::Failed;
                }
                persist_ownership_state(id, crate::db::REGION_STATE_CLEARED);
                RegionOutcome::Cleared
            }
        }
    }

    fn clear_marked_region(&self, id: isize) -> RegionOutcome {
        let Some(marker) = marker_value(id) else {
            // A hash property without a marker can be a live daemon between its two install
            // writes; never touch properties that do not have a marker to prove dead ownership.
            return RegionOutcome::NoMarker;
        };
        if token_owner_alive(id, marker) {
            // The marker belongs to a still-running Planor daemon: user repair must skip it.
            return RegionOutcome::LiveOwner;
        }
        let pid = owner_pid_value(id);
        if let Some(stored) = stored_hash_value(id) {
            match current_region_hash(id) {
                CurrentRegion::Error => return RegionOutcome::Unknown,
                CurrentRegion::NoRegion => {
                    if !remove_marker_if_token(id, marker) {
                        return RegionOutcome::Failed;
                    }
                    if pid.is_some() && !remove_prop_checked(id, &parked_region_owner_pid_tag()) {
                        return RegionOutcome::Failed;
                    }
                    if !remove_hash_if_value(id, stored) {
                        return RegionOutcome::Failed;
                    }
                    persist_ownership_state(id, crate::db::REGION_STATE_CLEARED);
                    return RegionOutcome::Cleared;
                }
                CurrentRegion::Hash(cur) if cur != stored => {
                    // The app replaced Planor's region after the marker was set: keep the app
                    // region and remove only Planor's marker, OwnerPid and hash.
                    if !remove_marker_if_token(id, marker) {
                        return RegionOutcome::Failed;
                    }
                    if pid.is_some() && !remove_prop_checked(id, &parked_region_owner_pid_tag()) {
                        return RegionOutcome::Failed;
                    }
                    if !remove_hash_if_value(id, stored) {
                        return RegionOutcome::Failed;
                    }
                    let _ = crate::db::region_ownership_delete(id);
                    return RegionOutcome::PreservedApp;
                }
                CurrentRegion::Hash(_) => {
                    persist_ownership_state(id, crate::db::REGION_STATE_CLEARING);
                    if unsafe { SetWindowRgn(id as _, std::ptr::null_mut(), 1) } == 0 {
                        return RegionOutcome::Failed;
                    }
                    if !remove_marker_if_token(id, marker) {
                        return RegionOutcome::Failed;
                    }
                    if pid.is_some() && !remove_prop_checked(id, &parked_region_owner_pid_tag()) {
                        return RegionOutcome::Failed;
                    }
                    if !remove_hash_if_value(id, stored) {
                        return RegionOutcome::Failed;
                    }
                    persist_ownership_state(id, crate::db::REGION_STATE_CLEARED);
                    return RegionOutcome::Cleared;
                }
            }
        }
        // Legacy marker (no hash) from a dead Planor process: clear order is SetWindowRgn(NULL),
        // marker, hash.
        persist_ownership_state(id, crate::db::REGION_STATE_CLEARING);
        if unsafe { SetWindowRgn(id as _, std::ptr::null_mut(), 1) } == 0 {
            return RegionOutcome::Failed;
        }
        if !remove_marker_if_token(id, marker) {
            return RegionOutcome::Failed;
        }
        if pid.is_some() && !remove_prop_checked(id, &parked_region_owner_pid_tag()) {
            return RegionOutcome::Failed;
        }
        if stored_hash_value(id).is_some() && !remove_prop_checked(id, &parked_region_hash_tag()) {
            return RegionOutcome::Failed;
        }
        persist_ownership_state(id, crate::db::REGION_STATE_CLEARED);
        RegionOutcome::Cleared
    }

    fn clear_adopted_region(
        &self,
        id: isize,
        expected: &RegionRects,
        pid: u32,
        process_created: u64,
    ) -> RegionOutcome {
        if !crate::win32::responds_within(id, INSTALL_PROBE_MS) {
            return RegionOutcome::ProbeFailed;
        }
        if unsafe { IsWindow(id as _) } == 0
            || !persisted_row_identity_matches(
                id,
                &crate::db::RegionOwnershipRow {
                    hwnd: id,
                    pid,
                    process_created,
                    rects: expected.0.clone(),
                    window_rect: None,
                    dpi: None,
                    app_version: String::new(),
                    build_commit: String::new(),
                    state: String::new(),
                },
            )
        {
            let _ = crate::db::region_ownership_delete(id);
            return RegionOutcome::PreservedApp;
        }
        if let Some(marker) = marker_value(id)
            && token_owner_alive(id, marker)
        {
            // A live Planor daemon owns the marker: never clear it by adoption.
            return RegionOutcome::LiveOwner;
        }
        match current_region_rects(id) {
            CurrentRects::Error => RegionOutcome::Unknown,
            CurrentRects::NoRegion => {
                remove_planor_props_after_adoption(id);
                persist_ownership_state(id, crate::db::REGION_STATE_CLEARED);
                RegionOutcome::NoMarker
            }
            CurrentRects::Rects(cur) => {
                if cur != *expected {
                    // The app changed the region: keep it and delete the stale row.
                    let _ = crate::db::region_ownership_delete(id);
                    return RegionOutcome::PreservedApp;
                }
                persist_ownership_state(id, crate::db::REGION_STATE_CLEARING);
                if !clear_window_region(id, |r| r == expected || r == &cur) {
                    return RegionOutcome::Failed;
                }
                remove_planor_props_after_adoption(id);
                persist_ownership_state(id, crate::db::REGION_STATE_CLEARED);
                RegionOutcome::Cleared
            }
        }
    }

    fn window_present(&self, id: isize) -> bool {
        unsafe { IsWindow(id as _) != 0 }
    }

    fn identity_matches(&self, id: isize, pid: u32, process_created: u64) -> bool {
        window_process_identity(id).is_some_and(|(p, created)| {
            p == pid && (process_created == 0 || created == process_created)
        })
    }

    fn read_region_rects(&self, id: isize) -> RegionReadNow {
        match current_region_rects(id) {
            CurrentRects::NoRegion => RegionReadNow::NoRegion,
            CurrentRects::Rects(r) => RegionReadNow::Rects(r),
            CurrentRects::Error => RegionReadNow::Error,
        }
    }
}

fn remove_planor_props_after_adoption(id: isize) {
    if let Some(marker) = marker_value(id)
        && token_owner_alive(id, marker)
    {
        return;
    }
    let _ = remove_prop_checked(id, &parked_region_tag());
    let _ = remove_prop_checked(id, &parked_region_owner_pid_tag());
    let _ = remove_prop_checked(id, &parked_region_hash_tag());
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
    /// Clear a region proven by a persisted `planor.db` ownership row (verified again by the
    /// backend against the window identity and current rect list).
    Adopted {
        expected: RegionRects,
        pid: u32,
        process_created: u64,
    },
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
    /// Newest requested park token. Older clear requests are rejected as stale once it moves.
    latest_token: Option<RegionToken>,
    /// LAST CONFIRMED owner (marker token + shape actually installed), kept separately from
    /// `latest_token` through repark probe failures, install failures and restore fences.
    owner: Option<OwnedRegion>,
    /// Ownership uncertain (failure/legacy mismatch): retain ownership and the journal entry.
    unknown: bool,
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
    wake: Condvar,
    work_tx: Sender<isize>,
    workers_spawned: AtomicUsize,
    defer_backoff: Duration,
    #[cfg(test)]
    fail_dispatch: AtomicBool,
}

static WORKER_SEQ: AtomicUsize = AtomicUsize::new(1);

impl<B: RegionBackend> RegionSystem<B> {
    pub(crate) fn new(backend: B) -> Arc<Self> {
        Self::new_with_backoff_inner(backend, DEFER_BACKOFF)
    }

    #[cfg(test)]
    pub(crate) fn new_with_backoff(backend: B, defer_backoff: Duration) -> Arc<Self> {
        Self::new_with_backoff_inner(backend, defer_backoff)
    }

    fn new_with_backoff_inner(backend: B, defer_backoff: Duration) -> Arc<Self> {
        let (work_tx, work_rx) = unbounded::<isize>();
        let sys = Arc::new(Self {
            backend,
            inner: Mutex::new(Inner {
                windows: HashMap::new(),
                fenced: HashSet::new(),
                next_seq: 0,
            }),
            wake: Condvar::new(),
            work_tx: work_tx.clone(),
            workers_spawned: AtomicUsize::new(0),
            defer_backoff,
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
        // One lightweight timer wakes deferred retries/operations without a worker sleeping.
        let timer_weak = Arc::downgrade(&sys);
        let _ = std::thread::Builder::new()
            .name("Planor.DeferredTimer".into())
            .spawn(move || timer_main(timer_weak));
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

    /// Test-only: make a deferred retry for `id` due immediately so the timer dispatches it.
    #[cfg(test)]
    pub(crate) fn expedite_deferred_for_test(&self, id: isize) {
        {
            let mut g = self.lock_inner();
            if let Some(ws) = g.windows.get_mut(&id) {
                ws.defer_until = Some(Instant::now());
            }
        }
        self.wake.notify_all();
    }

    /// Test-only: whether a deferred retry for `id` is waiting on the timer again.
    #[cfg(test)]
    pub(crate) fn deferred_waiting_for_test(&self, id: isize) -> bool {
        let g = self.lock_inner();
        g.windows.get(&id).is_some_and(|ws| {
            ws.desired.is_some()
                && ws.in_flight.is_none()
                && !ws.running
                && ws.defer_until.is_some()
        })
    }

    /// Test-only: the last confirmed owner token for `id`.
    #[cfg(test)]
    pub(crate) fn owner_token_for_test(&self, id: isize) -> Option<RegionToken> {
        let g = self.lock_inner();
        g.windows
            .get(&id)
            .and_then(|ws| ws.owner.as_ref().map(|o| o.token))
    }

    /// Whether the coordinator has a queued or running operation for `id` (placement preflight
    /// must skip all property work while true).
    pub(crate) fn coordinator_busy(&self, id: isize) -> bool {
        let g = self.lock_inner();
        g.windows
            .get(&id)
            .is_some_and(|ws| ws.running || ws.desired.is_some() || ws.in_flight.is_some())
    }

    /// Whether ownership for `id` is in the Unknown state after a failure.
    pub(crate) fn coordinator_unknown(&self, id: isize) -> bool {
        let g = self.lock_inner();
        g.windows.get(&id).is_some_and(|ws| ws.unknown)
    }

    /// Token a restore clear should use: the newest requested token (which can clear the last
    /// confirmed owner), or the confirmed owner token when no newer request exists.
    pub(crate) fn restore_clear_token(&self, id: isize) -> Option<RegionToken> {
        let g = self.lock_inner();
        let ws = g.windows.get(&id)?;
        ws.latest_token
            .or_else(|| ws.owner.as_ref().map(|o| o.token))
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
            ws.defer_until = None;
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
    /// Unknown ownership is never active: after a failed install the window parks far away.
    pub(crate) fn park_active(&self, id: isize, token: RegionToken, shape: &RegionShape) -> bool {
        let g = self.lock_inner();
        let Some(ws) = g.windows.get(&id) else {
            return false;
        };
        if ws.latest_token != Some(token) || ws.unknown {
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
        if clearing {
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

    /// Clear a region proven by a persisted ownership row (startup adoption / stop / restore).
    pub(crate) fn request_adopted_clear(
        self: &Arc<Self>,
        id: isize,
        expected: RegionRects,
        pid: u32,
        process_created: u64,
        want_ticket: bool,
    ) -> Option<ClearTicket> {
        self.request_clear_kind(
            id,
            ClearKind::Adopted {
                expected,
                pid,
                process_created,
            },
            want_ticket,
        )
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
                ClearKind::UserConfirmed | ClearKind::Adopted { .. } => false,
            };
            if stale {
                immediate = Some(RegionOutcome::StaleToken);
                ticket_seq = seq;
            } else {
                let ws = g.windows.entry(id).or_default();
                let same_clear = |op: &Op| match (&kind, op) {
                    (ClearKind::Owned(token), Op::Clear(ClearKind::Owned(e))) => e == token,
                    (ClearKind::UserConfirmed, Op::Clear(ClearKind::UserConfirmed)) => true,
                    (
                        ClearKind::Adopted {
                            expected,
                            pid,
                            process_created,
                        },
                        Op::Clear(ClearKind::Adopted {
                            expected: e,
                            pid: p,
                            process_created: c,
                        }),
                    ) => e == expected && p == pid && c == process_created,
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
                    ws.defer_until = None;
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
    /// cancelled (resolved Superseded). The last confirmed owner, latest token and Unknown state
    /// are KEPT through the fence so restore can clear the confirmed owner. Used together with
    /// [`Self::unfence`] after restore.
    pub(crate) fn fence(&self, id: isize) {
        let mut resolves: Vec<Sender<RegionOutcome>> = Vec::new();
        {
            let mut g = self.lock_inner();
            g.fenced.insert(id);
            if let Some(ws) = g.windows.get_mut(&id) {
                if let Some(old) = ws.desired.take() {
                    if is_install(&old) {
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
            return false;
        }
        loop {
            if self.restore_quiescent(ticket.id) {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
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
        let _ = failed;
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
                            if ws.owner.is_some() {
                                // A repark failed to dispatch: keep the last confirmed owner and
                                // the newest requested token so a newest-token clear clears it.
                            } else {
                                // No worker ran this install, so there is no in-process owner or
                                // marker claim to keep. Leaving `latest_token` behind would reject
                                // a later clear as stale forever.
                                if ws.latest_token == Some(*token) {
                                    ws.latest_token = None;
                                }
                                ws.unknown = false;
                            }
                        }
                        Op::Clear(ClearKind::Owned(expected)) => {
                            if ws.latest_token == Some(*expected) {
                                ws.latest_token = None;
                            }
                            if ws.owner.is_some() {
                                ws.unknown = true;
                            }
                        }
                        Op::Clear(ClearKind::UserConfirmed)
                        | Op::Clear(ClearKind::Adopted { .. }) => {}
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
            let job = {
                let mut g = self.lock_inner();
                let Some(ws) = g.windows.get_mut(&id) else {
                    return;
                };
                if ws.desired.is_some() {
                    if ws.defer_until.is_some_and(|t| t > Instant::now()) {
                        // Deferred retry: the timer will re-dispatch this HWND when due. Never
                        // sleep on a worker; other (healthy) windows must keep the pool.
                        ws.running = false;
                        None
                    } else {
                        ws.defer_until = None;
                        let job = ws.desired.take().expect("desired checked");
                        ws.in_flight = Some(job.clone());
                        Some(job)
                    }
                } else {
                    ws.running = false;
                    let empty = ws.owner.is_none()
                        && !ws.unknown
                        && ws.latest_token.is_none()
                        && ws.in_flight.is_none()
                        && ws.waiters.is_empty();
                    if empty {
                        g.windows.remove(&id);
                    }
                    None
                }
            };
            let Some(job) = job else {
                self.wake.notify_all();
                return;
            };
            let (outcome, install_applied) =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    self.execute(id, &job.op)
                }))
                .unwrap_or((RegionOutcome::Failed, None));
            let mut resolves = Vec::new();
            let mut retry_scheduled = false;
            {
                let mut g = self.lock_inner();
                let retry_seq = {
                    g.next_seq += 1;
                    g.next_seq
                };
                let mut keep_waiters = false;
                if let Some(ws) = g.windows.get_mut(&id) {
                    ws.in_flight = None;
                    match &job.op {
                        Op::Install { token, shape } => match outcome {
                            RegionOutcome::Installed => {
                                // Confirmed install becomes the last confirmed owner (apart from
                                // the newest requested token). Record the rect list the system
                                // actually applied (read back from GetWindowRgn) so clears decide
                                // ownership by geometry, not by a hash that can differ for the
                                // same region (DPI-virtualized target, GDI normalization).
                                let applied = install_applied.unwrap_or_else(|| shape_rects(shape));
                                ws.owner = Some(OwnedRegion {
                                    token: *token,
                                    shape: shape.clone(),
                                    applied,
                                });
                                ws.unknown = false;
                            }
                            RegionOutcome::PreservedApp | RegionOutcome::ProbeFailed => {
                                // Probe failure / preserved app region: KEEP the last confirmed
                                // owner if there was one (repark failure must not lose it). With no
                                // confirmed owner release the newest token.
                                if ws.owner.is_none() {
                                    if ws.latest_token == Some(*token) {
                                        ws.latest_token = None;
                                    }
                                    ws.unknown = false;
                                }
                            }
                            _ => {
                                // Failure or rollback uncertainty: keep the LAST CONFIRMED owner;
                                // if there was none retain the requested ownership in Unknown,
                                // never "no owner". Journal stays until clear confirms.
                                if ws.owner.is_none() {
                                    ws.owner = Some(OwnedRegion {
                                        token: *token,
                                        shape: shape.clone(),
                                        applied: install_applied
                                            .unwrap_or_else(|| shape_rects(shape)),
                                    });
                                }
                                ws.unknown = true;
                                if ws.latest_token.is_none() {
                                    ws.latest_token = Some(*token);
                                }
                            }
                        },
                        Op::Clear(ClearKind::Owned(expected)) => {
                            if outcome.clear_confirmed() {
                                ws.owner = None;
                                ws.unknown = false;
                                if ws.latest_token == Some(*expected) {
                                    ws.latest_token = None;
                                }
                            } else if outcome == RegionOutcome::Superseded {
                                // replaced by a newer request; leave state
                            } else if outcome == RegionOutcome::ProbeFailed {
                                // Hung/unresponsive clear probe: retain the owner and journal,
                                // requeue the same owned clear with backoff while ownership/unknown
                                // remains and no newer operation exists. Waiters stay attached to the
                                // retry so a restore deadline can see it confirm inside the deadline.
                                ws.unknown = true;
                                if (ws.owner.is_some() || ws.unknown) && ws.desired.is_none() {
                                    ws.desired = Some(Scheduled {
                                        seq: retry_seq,
                                        op: Op::Clear(ClearKind::Owned(*expected)),
                                    });
                                    for w in ws.waiters.iter_mut() {
                                        if w.seq == job.seq {
                                            w.seq = retry_seq;
                                        }
                                    }
                                    ws.defer_until = Some(Instant::now() + self.defer_backoff);
                                    keep_waiters = true;
                                    retry_scheduled = true;
                                }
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
                            } else {
                                ws.unknown = ws.owner.is_some();
                            }
                        }
                        Op::Clear(ClearKind::Adopted { .. }) => {
                            if outcome.clear_confirmed() {
                                ws.unknown = false;
                                if ws.owner.is_none() {
                                    ws.latest_token = None;
                                }
                            } else {
                                ws.unknown = ws.owner.is_some();
                            }
                        }
                    }
                    if !keep_waiters && let Some(waiters) = take_waiters(ws, job.seq) {
                        for w in waiters {
                            resolves.push((w.tx, outcome));
                        }
                    }
                }
            }
            for (tx, outcome) in resolves {
                let _ = tx.send(outcome);
            }
            if retry_scheduled {
                self.wake.notify_all();
            }
        }
    }

    fn execute(&self, id: isize, op: &Op) -> (RegionOutcome, Option<RegionRects>) {
        match op {
            Op::Install { token, shape } => {
                let known_owner = {
                    let g = self.lock_inner();
                    g.windows.get(&id).and_then(|ws| ws.owner.clone())
                };
                match self
                    .backend
                    .install_region(id, *token, shape, known_owner.as_ref())
                {
                    InstallOutcome::Installed(applied) => (
                        RegionOutcome::Installed,
                        Some(if applied.is_empty() {
                            shape_rects(shape)
                        } else {
                            applied
                        }),
                    ),
                    InstallOutcome::PreservedApp => (RegionOutcome::PreservedApp, None),
                    InstallOutcome::ProbeFailed => (RegionOutcome::ProbeFailed, None),
                    InstallOutcome::Failed => (RegionOutcome::Failed, None),
                }
            }
            Op::Clear(ClearKind::Owned(_expected)) => {
                // An accepted owned clear clears the LAST CONFIRMED owner, including a newest
                // token requested by a failed/canceled repark. The stale-token guard in
                // `request_clear_kind` already rejected older tokens.
                let owner = {
                    let g = self.lock_inner();
                    g.windows.get(&id).and_then(|ws| ws.owner.clone())
                };
                let outcome = match owner {
                    Some(owned) => self.backend.clear_region(id, &owned),
                    None => RegionOutcome::NoMarker,
                };
                (outcome, None)
            }
            Op::Clear(ClearKind::UserConfirmed) => (self.backend.clear_marked_region(id), None),
            Op::Clear(ClearKind::Adopted {
                expected,
                pid,
                process_created,
            }) => (
                self.backend
                    .clear_adopted_region(id, expected, *pid, *process_created),
                None,
            ),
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

/// Timer for deferred retries/operations. It wakes the coordinator when backoff expires and
/// dispatches at most `REGION_WORKER_LIMIT - running` deferred HWNDs at a time, so a crowd of hung
/// windows cannot crowd healthy clears out of the worker pool. Workers never sleep for backoff.
fn timer_main<B: RegionBackend>(weak: Weak<RegionSystem<B>>) {
    loop {
        let Some(sys) = weak.upgrade() else {
            return;
        };
        let (ids, wait) = {
            let mut g = sys.lock_inner();
            let now = Instant::now();
            let running = g.windows.values().filter(|ws| ws.running).count();
            let mut budget = REGION_WORKER_LIMIT.saturating_sub(running);
            let mut due: Vec<isize> = Vec::new();
            let mut next: Option<Instant> = None;
            for (&id, ws) in g.windows.iter() {
                if ws.running || ws.desired.is_none() {
                    continue;
                }
                if g.fenced.contains(&id) && ws.desired.as_ref().is_some_and(is_install) {
                    continue;
                }
                let at = ws.defer_until.unwrap_or(now);
                if at <= now {
                    due.push(id);
                } else {
                    next = Some(next.map_or(at, |d| d.min(at)));
                }
            }
            due.sort_unstable();
            let mut ids = Vec::new();
            let mut deferred_left = false;
            for id in due {
                if budget == 0 {
                    deferred_left = true;
                    break;
                }
                if let Some(ws) = g.windows.get_mut(&id) {
                    ws.defer_until = None;
                    ws.running = true;
                    ids.push(id);
                    budget -= 1;
                }
            }
            let wait = if deferred_left {
                Duration::from_millis(10)
            } else {
                match next {
                    Some(d) => d
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(50)),
                    None => Duration::from_millis(50),
                }
            };
            (ids, wait.max(Duration::from_millis(1)))
        };
        for id in ids {
            sys.dispatch(id);
        }
        let g = sys.lock_inner();
        let _ = sys.wake.wait_timeout(g, wait);
    }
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

pub(crate) fn coordinator_busy(id: isize) -> bool {
    win32_regions().coordinator_busy(id)
}

pub(crate) fn coordinator_unknown(id: isize) -> bool {
    win32_regions().coordinator_unknown(id)
}

pub(crate) fn restore_clear_token(id: isize) -> Option<RegionToken> {
    win32_regions().restore_clear_token(id)
}

/// Ask for an owned clear whenever the coordinator still owns `id` (owner or Unknown), using the
/// newest requested token or the confirmed owner token. Used by far-away parking when no PARKED
/// entry exists any more.
pub(crate) fn request_owned_clear(id: isize, want_ticket: bool) -> Option<ClearTicket> {
    let sys = WIN32_REGION.get()?;
    let token = {
        let g = sys.lock_inner();
        let ws = g.windows.get(&id)?;
        if ws.owner.is_none() && !ws.unknown {
            return None;
        }
        ws.latest_token
            .or_else(|| ws.owner.as_ref().map(|o| o.token))?
    };
    #[cfg(test)]
    note_touched(id);
    sys.request_clear(id, token, want_ticket)
}

#[cfg(test)]
pub(crate) fn coordinator_owns_for_test(id: isize) -> bool {
    let Some(sys) = WIN32_REGION.get() else {
        return false;
    };
    let g = sys.lock_inner();
    g.windows
        .get(&id)
        .is_some_and(|ws| ws.owner.is_some() || ws.unknown)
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

/// Startup adoption: decide ownership of every active persisted region row by comparing the
/// window identity and current `GetWindowRgn` rect list with the recorded rects. Equal -> queue a
/// verified clear on the region workers; different -> the app changed it, keep the region and
/// delete the row. Never blocks the daemon on a region syscall.
pub(crate) fn adopt_persisted_region_ownership_with<B: RegionBackend>(
    sys: &Arc<RegionSystem<B>>,
    rows: Vec<crate::db::RegionOwnershipRow>,
) {
    for row in rows {
        let id = row.hwnd;
        if row.state == crate::db::REGION_STATE_CLEARED {
            continue;
        }
        if !sys.backend.window_present(id)
            || !sys
                .backend
                .identity_matches(id, row.pid, row.process_created)
        {
            let _ = crate::db::region_ownership_delete(id);
            continue;
        }
        let expected = persisted_row_rects(&row);
        match sys.backend.read_region_rects(id) {
            RegionReadNow::NoRegion => {
                let _ = crate::db::region_ownership_set_state(id, crate::db::REGION_STATE_CLEARED);
            }
            RegionReadNow::Error => {}
            RegionReadNow::Rects(cur) => {
                if cur != expected {
                    let _ = crate::db::region_ownership_delete(id);
                    continue;
                }
                let _ = crate::db::region_ownership_set_state(id, crate::db::REGION_STATE_CLEARING);
                let _ =
                    sys.request_adopted_clear(id, expected, row.pid, row.process_created, false);
            }
        }
    }
}

pub(crate) fn adopt_persisted_region_ownership() {
    // Unit tests use the explicit per-row helper with their own backend/window; never let a
    // concurrently running test daemon touch another test's rows.
    if cfg!(test) {
        return;
    }
    let Ok(rows) = crate::db::region_ownership_list() else {
        return;
    };
    if rows.is_empty() {
        return;
    }
    adopt_persisted_region_ownership_with(win32_regions(), rows);
}

/// If `id` has an active persisted ownership row whose identity and current region rects match,
/// queue a verified adopted clear (returns its ticket when requested).
pub(crate) fn request_persisted_clear_if_matches(
    id: isize,
    want_ticket: bool,
) -> Option<ClearTicket> {
    let row = crate::db::region_ownership_get(id).ok().flatten()?;
    if row.state == crate::db::REGION_STATE_CLEARED {
        return None;
    }
    let sys = win32_regions();
    if !sys.backend.window_present(id)
        || !sys
            .backend
            .identity_matches(id, row.pid, row.process_created)
    {
        let _ = crate::db::region_ownership_delete(id);
        return None;
    }
    let expected = persisted_row_rects(&row);
    match sys.backend.read_region_rects(id) {
        RegionReadNow::NoRegion => {
            let _ = crate::db::region_ownership_set_state(id, crate::db::REGION_STATE_CLEARED);
            None
        }
        RegionReadNow::Error => None,
        RegionReadNow::Rects(cur) if cur != expected => {
            let _ = crate::db::region_ownership_delete(id);
            None
        }
        RegionReadNow::Rects(_) => {
            let _ = crate::db::region_ownership_set_state(id, crate::db::REGION_STATE_CLEARING);
            sys.request_adopted_clear(id, expected, row.pid, row.process_created, want_ticket)
        }
    }
}

/// Stop/exit sweep: clear active persisted rows whose identity and current rects match, bounded by
/// one shared deadline. Returns the number of rows still active (kept for the next start).
pub(crate) fn clear_persisted_region_ownership_for_shutdown(timeout: Duration) -> usize {
    if cfg!(test) {
        let _ = timeout;
        return 0;
    }
    let Ok(rows) = crate::db::region_ownership_list() else {
        return 0;
    };
    let sys = win32_regions();
    let mut tickets: Vec<(isize, ClearTicket)> = Vec::new();
    for row in &rows {
        if row.state == crate::db::REGION_STATE_CLEARED {
            continue;
        }
        let id = row.hwnd;
        if !sys.backend.window_present(id)
            || !sys
                .backend
                .identity_matches(id, row.pid, row.process_created)
        {
            let _ = crate::db::region_ownership_delete(id);
            continue;
        }
        let expected = persisted_row_rects(row);
        match sys.backend.read_region_rects(id) {
            RegionReadNow::NoRegion => {
                let _ = crate::db::region_ownership_set_state(id, crate::db::REGION_STATE_CLEARED);
            }
            RegionReadNow::Error => {}
            RegionReadNow::Rects(cur) if cur != expected => {
                let _ = crate::db::region_ownership_delete(id);
            }
            RegionReadNow::Rects(_) => {
                let _ = crate::db::region_ownership_set_state(id, crate::db::REGION_STATE_CLEARING);
                if let Some(t) =
                    sys.request_adopted_clear(id, expected, row.pid, row.process_created, true)
                {
                    tickets.push((id, t));
                }
            }
        }
    }
    if !tickets.is_empty() {
        let _ = sys.wait_clear_tickets(tickets, timeout);
    }
    crate::db::region_ownership_list()
        .map(|r| r.len())
        .unwrap_or(0)
}

#[cfg(test)]
pub(crate) mod test_hooks {
    use super::*;
    use std::sync::Condvar;

    struct HookState {
        forced_installs: HashMap<isize, Vec<InstallOutcome>>,
        forced_clears: HashMap<isize, Vec<RegionOutcome>>,
        pauses: HashMap<isize, (bool, bool)>,
        crash_after_row_write: HashSet<isize>,
        crash_after_set_rgn: HashSet<isize>,
    }

    fn hooks() -> &'static (Mutex<HookState>, Condvar) {
        static HOOKS: OnceLock<(Mutex<HookState>, Condvar)> = OnceLock::new();
        HOOKS.get_or_init(|| {
            (
                Mutex::new(HookState {
                    forced_installs: HashMap::new(),
                    forced_clears: HashMap::new(),
                    pauses: HashMap::new(),
                    crash_after_row_write: HashSet::new(),
                    crash_after_set_rgn: HashSet::new(),
                }),
                Condvar::new(),
            )
        })
    }

    pub(crate) fn force_install_outcome(id: isize, outcome: InstallOutcome) {
        hooks()
            .0
            .lock()
            .unwrap()
            .forced_installs
            .entry(id)
            .or_default()
            .push(outcome);
    }

    pub(crate) fn take_forced_install(id: isize) -> Option<InstallOutcome> {
        hooks()
            .0
            .lock()
            .unwrap()
            .forced_installs
            .get_mut(&id)
            .and_then(|v| v.pop())
    }

    pub(crate) fn force_clear_outcome(id: isize, outcome: RegionOutcome) {
        hooks()
            .0
            .lock()
            .unwrap()
            .forced_clears
            .entry(id)
            .or_default()
            .push(outcome);
    }

    pub(crate) fn take_forced_clear(id: isize) -> Option<RegionOutcome> {
        hooks()
            .0
            .lock()
            .unwrap()
            .forced_clears
            .get_mut(&id)
            .and_then(|v| v.pop())
    }

    /// Test-only: simulate a crash/panic right after the persisted row is written and before
    /// SetWindowRgn (the coordinator's catch_unwind records the install as failed).
    pub(crate) fn arm_crash_after_row_write(id: isize) {
        hooks().0.lock().unwrap().crash_after_row_write.insert(id);
    }

    pub(crate) fn crash_if_armed_after_row_write(id: isize) {
        if hooks().0.lock().unwrap().crash_after_row_write.remove(&id) {
            panic!("simulated crash after ownership row write, before SetWindowRgn");
        }
    }

    /// Test-only: simulate a crash/panic right after SetWindowRgn succeeds and before the applied
    /// rect list is written back to the ownership row.
    pub(crate) fn arm_crash_after_set_rgn(id: isize) {
        hooks().0.lock().unwrap().crash_after_set_rgn.insert(id);
    }

    pub(crate) fn crash_if_armed_after_set_rgn(id: isize) {
        if hooks().0.lock().unwrap().crash_after_set_rgn.remove(&id) {
            panic!("simulated crash after SetWindowRgn, before ownership row update");
        }
    }

    pub(crate) fn arm_install_pause(id: isize) {
        hooks().0.lock().unwrap().pauses.insert(id, (false, false));
    }

    pub(crate) fn install_pause_if_armed(id: isize) {
        let (lock, cv) = hooks();
        let mut g = lock.lock().unwrap();
        if !g.pauses.contains_key(&id) {
            return;
        }
        g.pauses.get_mut(&id).unwrap().0 = true;
        cv.notify_all();
        while g.pauses.get(&id).is_some_and(|p| !p.1) {
            g = cv.wait(g).unwrap();
        }
    }

    pub(crate) fn wait_install_paused(id: isize, timeout: Duration) -> bool {
        let (lock, cv) = hooks();
        let deadline = Instant::now() + timeout;
        let mut g = lock.lock().unwrap();
        while !g.pauses.get(&id).is_some_and(|p| p.0) {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (next, _) = cv.wait_timeout(g, left).unwrap();
            g = next;
        }
        true
    }

    pub(crate) fn release_install_pause(id: isize) {
        let (lock, cv) = hooks();
        let mut g = lock.lock().unwrap();
        if let Some(p) = g.pauses.get_mut(&id) {
            p.1 = true;
        }
        cv.notify_all();
    }

    pub(crate) fn clear_pause(id: isize) {
        let (lock, cv) = hooks();
        let mut g = lock.lock().unwrap();
        g.pauses.remove(&id);
        cv.notify_all();
    }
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
        forced_installs: HashMap<isize, Vec<InstallOutcome>>,
        forced_clears: HashMap<isize, Vec<RegionOutcome>>,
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
        fn drop_marker_and_hash(&self, id: isize) {
            let mut s = self.0.state.lock().unwrap();
            s.markers.remove(&id);
            s.hashes.remove(&id);
        }
        fn overwrite_hash(&self, id: isize, hash: u64) {
            self.0.state.lock().unwrap().hashes.insert(id, hash);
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
        fn force_install_outcome(&self, id: isize, outcome: InstallOutcome) {
            self.0
                .state
                .lock()
                .unwrap()
                .forced_installs
                .entry(id)
                .or_default()
                .push(outcome);
        }
        fn force_clear_outcome(&self, id: isize, outcome: RegionOutcome) {
            self.0
                .state
                .lock()
                .unwrap()
                .forced_clears
                .entry(id)
                .or_default()
                .push(outcome);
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

    fn persist_fake_ownership(id: isize, rects: &RegionRects, state: &str) -> bool {
        let row = crate::db::RegionOwnershipRow {
            hwnd: id,
            pid: std::process::id(),
            process_created: 1,
            rects: rects.0.clone(),
            window_rect: None,
            dpi: None,
            app_version: crate::db::APP_VERSION.to_string(),
            build_commit: crate::db::BUILD_COMMIT.to_string(),
            state: state.to_string(),
        };
        crate::db::region_ownership_upsert(&row).is_ok()
    }

    impl RegionBackend for FakeOps {
        fn install_region(
            &self,
            id: isize,
            token: RegionToken,
            shape: &RegionShape,
            known_owner: Option<&OwnedRegion>,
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
            if let Some(outcome) = self
                .0
                .state
                .lock()
                .unwrap()
                .forced_installs
                .get_mut(&id)
                .and_then(|v| v.pop())
            {
                return outcome;
            }
            // Mirror Win32RegionOps precheck: legacy/foreign marker, app region, or same-process
            // marker whose current region differs from both its recorded hash and our confirmed
            // owner geometry -> keep app region, park far away.
            {
                let mut s = self.0.state.lock().unwrap();
                let geometry_matches = |cur: &RegionShape| {
                    known_owner.is_some_and(|o| {
                        let cur_rects = shape_rects(cur);
                        cur_rects == o.applied || cur_rects == shape_rects(&o.shape)
                    })
                };
                let owner_matches = |m: RegionToken, cur: &RegionShape| {
                    known_owner.is_some_and(|o| o.token == m) && geometry_matches(cur)
                };
                if let Some(&m) = s.markers.get(&id) {
                    if !is_local_token(m) {
                        return InstallOutcome::PreservedApp;
                    }
                    let Some(stored) = s.hashes.get(&id).copied() else {
                        return InstallOutcome::PreservedApp;
                    };
                    let current_shape = s.regions.get(&id).cloned();
                    let hash_matches = current_shape.as_ref().map(fake_shape_hash) == Some(stored);
                    let geo_matches = current_shape
                        .as_ref()
                        .is_some_and(|cur| owner_matches(m, cur));
                    if !hash_matches && !geo_matches {
                        s.markers.remove(&id);
                        s.hashes.remove(&id);
                        return InstallOutcome::PreservedApp;
                    }
                } else if let Some(cur) = s.regions.get(&id).cloned() {
                    if !geometry_matches(&cur) {
                        return InstallOutcome::PreservedApp;
                    }
                    s.hashes.remove(&id);
                } else if let Some(&h) = s.hashes.get(&id) {
                    if h == fake_shape_hash(shape) {
                        s.hashes.remove(&id);
                    }
                }
            }
            let planned = shape_rects(shape);
            let previous_row = crate::db::region_ownership_get(id).ok().flatten();
            if !persist_fake_ownership(id, &planned, crate::db::REGION_STATE_INSTALLING) {
                return InstallOutcome::Failed;
            }
            let hash = fake_shape_hash(shape);
            {
                let mut s = self.0.state.lock().unwrap();
                s.hashes.insert(id, hash);
            }
            if self.take_crash(id, 1) {
                persist_fake_ownership(id, &planned, crate::db::REGION_STATE_INSTALLING);
                let _ = previous_row;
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
            persist_fake_ownership(id, &planned, crate::db::REGION_STATE_INSTALLED);
            InstallOutcome::Installed(planned)
        }

        fn window_present(&self, _id: isize) -> bool {
            true
        }

        fn identity_matches(&self, _id: isize, _pid: u32, _process_created: u64) -> bool {
            true
        }

        fn read_region_rects(&self, id: isize) -> RegionReadNow {
            match self.region(id) {
                Some(shape) => RegionReadNow::Rects(shape_rects(&shape)),
                None => RegionReadNow::NoRegion,
            }
        }

        fn clear_adopted_region(
            &self,
            id: isize,
            expected: &RegionRects,
            _pid: u32,
            _process_created: u64,
        ) -> RegionOutcome {
            let cur = self.region(id).map(|s| shape_rects(&s));
            match cur {
                None => {
                    let _ =
                        crate::db::region_ownership_set_state(id, crate::db::REGION_STATE_CLEARED);
                    RegionOutcome::NoMarker
                }
                Some(cur) if cur != *expected => {
                    let _ = crate::db::region_ownership_delete(id);
                    RegionOutcome::PreservedApp
                }
                Some(_) => {
                    let mut s = self.0.state.lock().unwrap();
                    s.regions.remove(&id);
                    s.markers.remove(&id);
                    s.hashes.remove(&id);
                    drop(s);
                    let _ =
                        crate::db::region_ownership_set_state(id, crate::db::REGION_STATE_CLEARED);
                    RegionOutcome::Cleared
                }
            }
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
                if let Some(outcome) = s.forced_clears.get_mut(&id).and_then(|v| v.pop()) {
                    return outcome;
                }
            }
            let hung = self.0.gate.state.lock().unwrap().hung.contains(&id);
            if hung {
                self.0.gate.enter(id);
            }
            let expected = fake_shape_hash(&owned.shape);
            let expected_rects = shape_rects(&owned.shape);
            let matches_owned = |cur: &RegionShape| {
                let cur_rects = shape_rects(cur);
                cur_rects == owned.applied || cur_rects == expected_rects
            };
            let marker = self.marker(id);
            let Some(marker) = marker else {
                let mut s = self.0.state.lock().unwrap();
                if let Some(cur) = s.regions.get(&id).cloned()
                    && matches_owned(&cur)
                {
                    s.regions.remove(&id);
                    if s.hashes.get(&id) == Some(&expected) {
                        s.hashes.remove(&id);
                    }
                    drop(s);
                    let _ =
                        crate::db::region_ownership_set_state(id, crate::db::REGION_STATE_CLEARED);
                    return RegionOutcome::Cleared;
                }
                if s.hashes.get(&id) == Some(&expected) {
                    s.hashes.remove(&id);
                }
                if let Ok(Some(row)) = crate::db::region_ownership_get(id) {
                    if row.state != crate::db::REGION_STATE_CLEARED {
                        if s.regions.contains_key(&id) {
                            let _ = crate::db::region_ownership_delete(id);
                        } else {
                            let _ = crate::db::region_ownership_set_state(
                                id,
                                crate::db::REGION_STATE_CLEARED,
                            );
                        }
                    }
                }
                return RegionOutcome::NoMarker;
            };
            if marker != owned.token {
                return RegionOutcome::StaleToken;
            }
            let Some(stored) = self.hash(id) else {
                return RegionOutcome::Unknown;
            };
            let current_shape = self.region(id);
            match current_shape {
                None => {
                    let mut s = self.0.state.lock().unwrap();
                    s.markers.remove(&id);
                    s.hashes.remove(&id);
                    drop(s);
                    let _ =
                        crate::db::region_ownership_set_state(id, crate::db::REGION_STATE_CLEARED);
                    RegionOutcome::Cleared
                }
                Some(cur) => {
                    let hash_matches = fake_shape_hash(&cur) == stored;
                    if !hash_matches && !matches_owned(&cur) {
                        let mut s = self.0.state.lock().unwrap();
                        s.markers.remove(&id);
                        s.hashes.remove(&id);
                        drop(s);
                        let _ = crate::db::region_ownership_delete(id);
                        return RegionOutcome::PreservedApp;
                    }
                    let _ =
                        crate::db::region_ownership_set_state(id, crate::db::REGION_STATE_CLEARING);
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
                    let _ =
                        crate::db::region_ownership_set_state(id, crate::db::REGION_STATE_CLEARED);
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

    fn app_shape(x: i32) -> RegionShape {
        RegionShape {
            outer: Rect {
                x,
                y: 0,
                w: 64,
                h: 64,
            },
            bounds: vec![Rect {
                x,
                y: 0,
                w: 30,
                h: 64,
            }],
        }
    }

    fn wait_marker(ops: &FakeOps, id: isize, token: Option<RegionToken>) {
        let until = Instant::now() + Duration::from_secs(10);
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
        wait_installed(&ops, hung, t1, &shape(0));
        wait_installed(&ops, healthy, t2, &shape(100));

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
        wait_installed(&ops, id, first, &shape(0));

        // A repark starts before the old park's clear request reaches the coordinator.
        let second = next_region_token();
        let second_shape = shape(200);
        sys.request_install(id, second, second_shape.clone());
        wait_installed(&ops, id, second, &second_shape);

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
        assert_eq!(sys.latest_token_for_test(id), Some(second));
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
        wait_installed(&ops, id, token, &shape(0));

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
        wait_installed(&ops, id, token, &shape(0));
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
        wait_installed(&ops, id, token, &shape(0));
        let app = app_shape(0);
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
        wait_installed(&ops, id, first, &shape(0));
        let app = app_shape(0);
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
            applied: RegionRects::default(),
        };
        let outcome = ops.clear_region(id, &owned);
        assert_eq!(outcome, RegionOutcome::Unknown);
        assert_eq!(ops.marker(id), Some(token), "legacy no-hash marker stays");
        assert_eq!(ops.region(id), Some(shape(0)), "its region stays");
    }

    /// The marker/hash can be removed by a mismatched-hash cleanup while the region stays; the
    /// coordinator's recorded geometry still proves the region is Planor's, so unpark clears it.
    #[test]
    fn marker_removed_region_with_recorded_rects_clears_on_unpark() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let id = 73isize;
        let token = next_region_token();
        sys.request_install(id, token, shape(0));
        wait_installed(&ops, id, token, &shape(0));
        ops.drop_marker_and_hash(id);
        assert_eq!(ops.marker(id), None);
        assert!(ops.region(id).is_some(), "region is still installed");

        let ticket = sys.request_clear(id, token, true).expect("ticket");
        assert!(
            sys.wait_clear(ticket, Duration::from_secs(10)),
            "the recorded geometry proves the unmarked region is ours"
        );
        assert_eq!(ops.region(id), None, "Planor's region is cleared");
        assert_eq!(ops.marker(id), None);
        assert_eq!(ops.hash(id), None);
    }

    /// A hash mismatch over the same recorded geometry no longer blocks the clear: the recorded
    /// rects decide ownership.
    #[test]
    fn hash_mismatch_with_same_recorded_rects_clears_on_unpark() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let id = 74isize;
        let token = next_region_token();
        sys.request_install(id, token, shape(0));
        wait_installed(&ops, id, token, &shape(0));
        ops.overwrite_hash(id, 0xdead_beef);

        let ticket = sys.request_clear(id, token, true).expect("ticket");
        assert!(
            sys.wait_clear(ticket, Duration::from_secs(10)),
            "same recorded rects decide ownership despite a changed hash"
        );
        assert_eq!(ops.region(id), None);
        assert_eq!(ops.marker(id), None);
        assert_eq!(ops.hash(id), None);
    }

    /// A repark whose stored hash disagrees but whose current region equals the coordinator's
    /// recorded owner geometry is installable (never treated as an app region).
    #[test]
    fn repark_with_hash_mismatch_and_same_owner_geometry_installs() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let id = 75isize;
        let first = next_region_token();
        sys.request_install(id, first, shape(0));
        wait_installed(&ops, id, first, &shape(0));
        ops.overwrite_hash(id, 0xdead_beef);
        let second = next_region_token();
        sys.request_install(id, second, shape(0));
        wait_marker(&ops, id, Some(second));
        let until = Instant::now() + Duration::from_secs(10);
        while sys.owner_token_for_test(id) != Some(second) {
            assert!(
                Instant::now() < until,
                "second install did not become the owner"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            ops.region(id),
            Some(shape(0)),
            "the recorded geometry stays ours across a repark"
        );
        assert_eq!(sys.owner_token_for_test(id), Some(second));
    }

    /// Daemon restart with a persisted ownership row and a region whose marker was lost: a fresh
    /// coordinator adopts the row, compares the current rect list with the recorded rects, and
    /// clears the region on the worker.
    #[test]
    fn persisted_row_restart_adoption_clears_markerless_region_with_fake_backend() {
        let ops = FakeOps::new();
        let sys1 = RegionSystem::new(ops.clone());
        let id = 76isize;
        let token = next_region_token();
        sys1.request_install(id, token, shape(0));
        wait_installed(&ops, id, token, &shape(0));
        ops.drop_marker_and_hash(id);
        let row = crate::db::region_ownership_get(id)
            .expect("test db")
            .expect("persisted ownership row from install");
        assert_eq!(row.state, crate::db::REGION_STATE_INSTALLED);
        assert_eq!(
            RegionRects::from_rects(row.rects.iter().copied()),
            shape_rects(&shape(0))
        );
        let sys2 = RegionSystem::new(ops.clone());
        adopt_persisted_region_ownership_with(&sys2, vec![row]);
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let cleared = ops.region(id).is_none()
                && crate::db::region_ownership_get(id)
                    .ok()
                    .flatten()
                    .is_some_and(|r| r.state == crate::db::REGION_STATE_CLEARED);
            if cleared {
                break;
            }
            assert!(
                Instant::now() < until,
                "restart adoption did not clear the recorded region (region {:?})",
                ops.region(id)
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(ops.marker(id), None);
        assert_eq!(ops.hash(id), None);
    }

    /// Two builds with different park geometry: a persisted row from one geometry must not clear a
    /// region whose current rect list differs (the app changed it): keep the region, drop the row.
    #[test]
    fn persisted_row_with_different_geometry_keeps_region_and_deletes_row() {
        let ops = FakeOps::new();
        let sys1 = RegionSystem::new(ops.clone());
        let id = 77isize;
        let token = next_region_token();
        sys1.request_install(id, token, shape(0));
        wait_installed(&ops, id, token, &shape(0));
        let changed = app_shape(0);
        ops.replace_region_with_app_shape(id, changed.clone());
        let row = crate::db::region_ownership_get(id)
            .expect("test db")
            .expect("persisted row");
        let sys2 = RegionSystem::new(ops.clone());
        adopt_persisted_region_ownership_with(&sys2, vec![row]);
        assert_eq!(
            ops.region(id),
            Some(changed),
            "a different current rect list is not cleared"
        );
        assert!(
            crate::db::region_ownership_get(id)
                .expect("test db")
                .is_none(),
            "the stale row is deleted when the app changed the region"
        );
    }

    /// Crash between the persisted row write and SetWindowRgn: the row exists in state installing,
    /// no region was applied, and restart adoption marks the row cleared without touching anything.
    #[test]
    fn persisted_row_crash_before_set_window_rgn_recovers() {
        let win = crate::win32::test_windows::PumpWindow::spawn_framed(
            "Chrome_WidgetWin_PlanorRegionTest",
            "planor-row-crash-before-rgn",
            (-32000, -32000, 973, 1148),
        );
        let id = win.id;
        let (_, _, bounds) = crate::win32::monitors()[0];
        let shape = RegionShape {
            outer: Rect {
                x: bounds.x - 8,
                y: bounds.y + bounds.h - 61,
                w: 973,
                h: 1148,
            },
            bounds: vec![bounds],
        };
        let planned = shape_rects(&shape);
        let token = next_region_token();
        test_hooks::arm_crash_after_row_write(id);
        let sys = RegionSystem::new(Win32RegionOps);
        sys.request_install(id, token, shape);
        let until = Instant::now() + Duration::from_secs(10);
        while sys.owner_token_for_test(id) != Some(token) || sys.install_pending(id) {
            assert!(Instant::now() < until, "crashed install did not settle");
            std::thread::sleep(Duration::from_millis(2));
        }
        let row = crate::db::region_ownership_get(id)
            .expect("test db")
            .expect("row written before SetWindowRgn");
        assert_eq!(row.state, crate::db::REGION_STATE_INSTALLING);
        assert_eq!(RegionRects::from_rects(row.rects.clone()), planned);
        assert_eq!(
            current_rects_for_test(id),
            None,
            "no region was applied before the crash"
        );
        let sys2 = RegionSystem::new(Win32RegionOps);
        adopt_persisted_region_ownership_with(&sys2, vec![row]);
        assert_eq!(
            crate::db::region_ownership_get(id).unwrap().unwrap().state,
            crate::db::REGION_STATE_CLEARED
        );
    }

    /// Crash between SetWindowRgn and the row update: the region is installed, the row still says
    /// installing with the planned rects, and restart adoption clears it by matching the current
    /// rect list.
    #[test]
    fn persisted_row_crash_after_set_window_rgn_recovers_on_restart() {
        let win = crate::win32::test_windows::PumpWindow::spawn_framed(
            "Chrome_WidgetWin_PlanorRegionTest",
            "planor-row-crash-after-rgn",
            (-32000, -32000, 973, 1148),
        );
        let id = win.id;
        let (_, _, bounds) = crate::win32::monitors()[0];
        let shape = RegionShape {
            outer: Rect {
                x: bounds.x - 8,
                y: bounds.y + bounds.h - 61,
                w: 973,
                h: 1148,
            },
            bounds: vec![bounds],
        };
        let planned = shape_rects(&shape);
        let token = next_region_token();
        test_hooks::arm_crash_after_set_rgn(id);
        let sys = RegionSystem::new(Win32RegionOps);
        sys.request_install(id, token, shape);
        let until = Instant::now() + Duration::from_secs(10);
        while sys.owner_token_for_test(id) != Some(token) || sys.install_pending(id) {
            assert!(Instant::now() < until, "crashed install did not settle");
            std::thread::sleep(Duration::from_millis(2));
        }
        let row = crate::db::region_ownership_get(id)
            .expect("test db")
            .expect("row still installing");
        assert_eq!(row.state, crate::db::REGION_STATE_INSTALLING);
        assert_eq!(RegionRects::from_rects(row.rects.clone()), planned);
        assert_eq!(current_rects_for_test(id), Some(planned.0.clone()));
        // Simulate the dead process's marker/hash: the new process sees them as foreign/dead; remove
        // them here as if the old process died before the row update.
        let tag = parked_region_tag();
        let hash_tag = parked_region_hash_tag();
        let pid_tag = parked_region_owner_pid_tag();
        unsafe {
            RemovePropW(id as _, tag.as_ptr());
            RemovePropW(id as _, hash_tag.as_ptr());
            RemovePropW(id as _, pid_tag.as_ptr());
        }
        let sys2 = RegionSystem::new(Win32RegionOps);
        adopt_persisted_region_ownership_with(&sys2, vec![row]);
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let cleared = current_rects_for_test(id) != Some(planned.0.clone())
                && crate::db::region_ownership_get(id)
                    .ok()
                    .flatten()
                    .is_some_and(|r| r.state == crate::db::REGION_STATE_CLEARED);
            if cleared {
                break;
            }
            assert!(
                Instant::now() < until,
                "restart adoption did not clear the installed region (rects {:?})",
                current_rects_for_test(id)
            );
            std::thread::sleep(Duration::from_millis(2));
        }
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
            wait_installed(&ops, id, token, &shape(0));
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
            wait_installed(&ops, id, token, &shape(0));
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
        let observe_until = Instant::now() + Duration::from_millis(60);
        while Instant::now() < observe_until {
            assert_eq!(
                ops.entered_count(),
                REGION_WORKER_LIMIT,
                "no fifth worker may enter for additional hung HWNDs"
            );
            assert_eq!(
                sys.workers_spawned(),
                REGION_WORKER_LIMIT,
                "the pool is spawned once with K workers"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let confirmed = sys.wait_clear_tickets(tickets, Duration::from_millis(120));
        assert!(confirmed.is_empty(), "hung clears cannot confirm");
        let ids_only: Vec<isize> = ids.iter().map(|(id, _)| *id).collect();
        for id in &ids_only {
            ops.release(*id);
        }
        let until = Instant::now() + Duration::from_secs(2);
        while ids_only.iter().any(|id| ops.marker(*id).is_some()) {
            assert!(
                Instant::now() < until,
                "released hung clears did not finish"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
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
            wait_installed(&ops, id, token, &shape(0));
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
        let ids_only: Vec<isize> = ids.iter().map(|(id, _)| *id).collect();
        for id in &ids_only {
            ops.release(*id);
        }
        let until = Instant::now() + Duration::from_secs(2);
        while ids_only.iter().any(|id| ops.marker(*id).is_some()) {
            assert!(
                Instant::now() < until,
                "released hung clears did not finish"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn fence_blocks_new_installs_and_cancels_queued_ones() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let id = 400isize;
        let first = next_region_token();
        sys.fence(id);
        sys.request_install(id, first, shape(0));
        let observe_until = Instant::now() + Duration::from_millis(30);
        while Instant::now() < observe_until {
            assert_eq!(ops.install_calls(id), 0, "fenced HWND gets no install");
            assert_eq!(sys.latest_token_for_test(id), None);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!sys.park_active(id, first, &shape(0)));
        sys.unfence(id);
        let second = next_region_token();
        sys.request_install(id, second, shape(0));
        wait_installed(&ops, id, second, &shape(0));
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
            wait_installed(&ops, id, token, &shape(0));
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
        let until = Instant::now() + Duration::from_secs(2);
        while sys.coordinator_busy(id) {
            assert!(
                Instant::now() < until,
                "cancelled install queue did not drain"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(ops.install_calls(id), 0, "cancelled install never ran");
    }

    /// Occupy all K workers with hung clears on distinct HWNDs so another HWND's request stays
    /// queued in `desired` until the blockers are released.
    fn occupy_pool(ops: &FakeOps, sys: &Arc<RegionSystem<FakeOps>>, base: isize) -> Vec<isize> {
        let mut blockers = Vec::new();
        for i in 0..REGION_WORKER_LIMIT {
            let id = base + i as isize;
            let token = next_region_token();
            sys.request_install(id, token, shape(0));
            wait_installed(ops, id, token, &shape(0));
            ops.hang(id);
            let _ = sys.request_clear(id, token, true);
            blockers.push(id);
        }
        assert!(
            ops.wait_entered_count(REGION_WORKER_LIMIT),
            "all workers should be occupied"
        );
        blockers
    }

    fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
        let until = Instant::now() + Duration::from_secs(10);
        while !cond() {
            assert!(Instant::now() < until, "{what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn wait_installed(ops: &FakeOps, id: isize, token: RegionToken, expected: &RegionShape) {
        let until = Instant::now() + Duration::from_secs(10);
        while ops.marker(id) != Some(token) || ops.region(id).as_ref() != Some(expected) {
            assert!(
                Instant::now() < until,
                "install for {id} did not reach marker {token:#x} + expected region (marker {:?}, region {:?})",
                ops.marker(id),
                ops.region(id)
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn repark_probe_failure_keeps_confirmed_owner_until_newest_clear() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let id = 600isize;
        let old = next_region_token();
        sys.request_install(id, old, shape(0));
        wait_installed(&ops, id, old, &shape(0));
        let new = next_region_token();
        ops.force_install_outcome(id, InstallOutcome::ProbeFailed);
        sys.request_install(id, new, shape(20));
        let until = Instant::now() + Duration::from_secs(2);
        while sys.install_pending(id) {
            assert!(Instant::now() < until, "probe-failed repark did not settle");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            sys.owner_token_for_test(id),
            Some(old),
            "probe failure on repark keeps the last confirmed owner"
        );
        assert_eq!(ops.marker(id), Some(old));
        let ticket = sys.request_clear(id, new, true).expect("newest clear");
        assert!(
            sys.wait_clear(ticket, Duration::from_secs(1)),
            "a clear for the newest token clears the confirmed owner"
        );
        assert_eq!(ops.marker(id), None);
        assert_eq!(ops.region(id), None);
        assert!(sys.restore_quiescent(id));
    }

    #[test]
    fn repark_install_failure_keeps_confirmed_owner_until_newest_clear() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let id = 610isize;
        let old = next_region_token();
        sys.request_install(id, old, shape(0));
        wait_installed(&ops, id, old, &shape(0));
        let new = next_region_token();
        ops.force_install_outcome(id, InstallOutcome::Failed);
        sys.request_install(id, new, shape(20));
        let until = Instant::now() + Duration::from_secs(2);
        while sys.install_pending(id) {
            assert!(Instant::now() < until, "failed repark did not settle");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            sys.owner_token_for_test(id),
            Some(old),
            "install failure on repark keeps the last confirmed owner, not the new token"
        );
        assert!(sys.coordinator_unknown(id));
        assert_eq!(ops.marker(id), Some(old));
        let ticket = sys.request_clear(id, new, true).expect("newest clear");
        assert!(
            sys.wait_clear(ticket, Duration::from_secs(1)),
            "clear for newest token clears the old confirmed region"
        );
        assert_eq!(ops.marker(id), None);
        assert_eq!(ops.region(id), None);
        assert!(sys.restore_quiescent(id));
    }

    #[test]
    fn fence_keeps_confirmed_owner_after_canceling_queued_repark() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let id = 620isize;
        let old = next_region_token();
        sys.request_install(id, old, shape(0));
        wait_installed(&ops, id, old, &shape(0));
        let blockers = occupy_pool(&ops, &sys, 630);
        let new = next_region_token();
        sys.request_install(id, new, shape(20));
        assert!(sys.install_pending(id), "repark is queued");
        sys.fence(id);
        assert!(!sys.install_pending(id), "fence cancels queued repark");
        assert_eq!(
            sys.owner_token_for_test(id),
            Some(old),
            "fence keeps the last confirmed owner"
        );
        let ticket = sys.request_clear(id, new, true).expect("clear ticket");
        for b in blockers {
            ops.release(b);
        }
        assert!(
            sys.wait_clear(ticket, Duration::from_secs(1)),
            "clear after fence removes the confirmed owner"
        );
        assert_eq!(ops.marker(id), None);
        assert_eq!(ops.region(id), None);
    }

    #[test]
    fn clear_replacing_queued_repark_clears_confirmed_owner() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let id = 640isize;
        let old = next_region_token();
        sys.request_install(id, old, shape(0));
        wait_installed(&ops, id, old, &shape(0));
        let blockers = occupy_pool(&ops, &sys, 650);
        let new = next_region_token();
        sys.request_install(id, new, shape(20));
        let ticket = sys.request_clear(id, new, true).expect("clear ticket");
        assert!(!sys.install_pending(id), "clear replaced queued repark");
        for b in blockers {
            ops.release(b);
        }
        assert!(
            sys.wait_clear(ticket, Duration::from_secs(1)),
            "clear replacing repark clears the confirmed old owner"
        );
        assert_eq!(
            ops.marker(id),
            None,
            "the old confirmed region is cleared, not left with NoMarker"
        );
        assert_eq!(ops.region(id), None);
        assert!(sys.restore_quiescent(id));
    }

    #[test]
    fn install_replacing_queued_clear_installs_new_owner() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let id = 660isize;
        let old = next_region_token();
        sys.request_install(id, old, shape(0));
        wait_installed(&ops, id, old, &shape(0));
        let blockers = occupy_pool(&ops, &sys, 670);
        let clear_ticket = sys.request_clear(id, old, true).expect("clear ticket");
        let new = next_region_token();
        sys.request_install(id, new, shape(20));
        for b in blockers {
            ops.release(b);
        }
        assert!(
            !sys.wait_clear(clear_ticket, Duration::from_millis(200)),
            "superseded clear must not report confirmed"
        );
        let until = Instant::now() + Duration::from_secs(2);
        while sys.owner_token_for_test(id) != Some(new) {
            assert!(Instant::now() < until, "replacement install did not finish");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(ops.marker(id), Some(new));
        assert_eq!(ops.region(id), Some(shape(20)));
        let clear = sys.request_clear(id, new, true).expect("clear new");
        assert!(sys.wait_clear(clear, Duration::from_secs(1)));
        assert_eq!(ops.region(id), None);
    }

    #[test]
    fn repark_during_in_flight_clear_keeps_new_region_and_stale_completion_does_not_remove_it() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let id = 680isize;
        let old = next_region_token();
        sys.request_install(id, old, shape(0));
        wait_installed(&ops, id, old, &shape(0));
        ops.hang(id);
        let clear_ticket = sys.request_clear(id, old, true).expect("clear ticket");
        assert!(ops.wait_entered(id), "old clear is in flight");
        let new = next_region_token();
        sys.request_install(id, new, shape(20));
        ops.release(id);
        let until = Instant::now() + Duration::from_secs(2);
        while sys.owner_token_for_test(id) != Some(new) {
            assert!(Instant::now() < until, "repark install did not finish");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(ops.marker(id), Some(new));
        assert_eq!(ops.region(id), Some(shape(20)));
        assert!(
            !sys.wait_clear(clear_ticket, Duration::from_millis(50)),
            "stale clear completion must not confirm against the new park"
        );
        assert_eq!(
            ops.marker(id),
            Some(new),
            "the old clear completion must not remove the new region"
        );
        let clear = sys.request_clear(id, new, true).expect("clear new");
        assert!(sys.wait_clear(clear, Duration::from_secs(1)));
        assert_eq!(ops.region(id), None);
    }

    #[test]
    fn repark_dispatch_failure_keeps_confirmed_owner_until_newest_clear() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let id = 695isize;
        let old = next_region_token();
        sys.request_install(id, old, shape(0));
        wait_installed(&ops, id, old, &shape(0));
        let until = Instant::now() + Duration::from_secs(10);
        while sys.owner_token_for_test(id) != Some(old) || sys.install_pending(id) {
            assert!(
                Instant::now() < until,
                "initial install did not record the confirmed owner"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        let new = next_region_token();
        sys.set_fail_dispatch(true);
        sys.request_install(id, new, shape(20));
        assert_eq!(
            sys.owner_token_for_test(id),
            Some(old),
            "dispatch failure on repark keeps the last confirmed owner"
        );
        assert_eq!(sys.latest_token_for_test(id), Some(new));
        sys.set_fail_dispatch(false);
        let clear = sys.request_clear(id, new, true).expect("clear new");
        assert!(sys.wait_clear(clear, Duration::from_secs(10)));
        assert_eq!(ops.marker(id), None);
        assert_eq!(ops.region(id), None);
        assert!(sys.restore_quiescent(id));
    }

    #[test]
    fn stale_clear_for_reused_hwnd_token_keeps_new_window_region() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let id = 690isize;
        let first = next_region_token();
        sys.request_install(id, first, shape(0));
        wait_installed(&ops, id, first, &shape(0));
        let t = sys.request_clear(id, first, true).expect("clear first");
        assert!(sys.wait_clear(t, Duration::from_secs(1)));
        let second = next_region_token();
        sys.request_install(id, second, shape(20));
        wait_installed(&ops, id, second, &shape(20));
        let stale = sys.request_clear(id, first, true).expect("stale clear");
        assert!(!sys.wait_clear(stale, Duration::from_millis(100)));
        assert_eq!(ops.marker(id), Some(second));
        assert_eq!(ops.region(id), Some(shape(20)));
        let clear = sys.request_clear(id, second, true).expect("clear second");
        assert!(sys.wait_clear(clear, Duration::from_secs(1)));
        assert_eq!(ops.region(id), None);
    }

    #[test]
    fn owned_clear_probe_failure_once_then_success_is_retried_and_confirms() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let id = 700isize;
        let token = next_region_token();
        sys.request_install(id, token, shape(0));
        wait_installed(&ops, id, token, &shape(0));
        ops.force_clear_outcome(id, RegionOutcome::ProbeFailed);
        let ticket = sys
            .request_clear(id, token, true)
            .expect("probe-fail clear");
        assert!(
            sys.wait_clear(ticket, Duration::from_secs(10)),
            "a probe failure once must be retried and confirmed"
        );
        assert_eq!(ops.clear_calls(id), 2, "first probe failed, retry cleared");
        assert!(!sys.coordinator_unknown(id));
        assert_eq!(sys.owner_token_for_test(id), None);
        assert_eq!(ops.marker(id), None);
        assert_eq!(ops.region(id), None);
        assert!(sys.restore_quiescent(id));
    }

    #[test]
    fn owned_clear_repeated_probe_failures_keep_owner_until_a_retry_confirms() {
        let ops = FakeOps::new();
        // Long backoff lets the test observe each failed attempt without racing the next retry.
        let sys = RegionSystem::new_with_backoff(ops.clone(), Duration::from_secs(60));
        let id = 701isize;
        let token = next_region_token();
        sys.request_install(id, token, shape(0));
        wait_installed(&ops, id, token, &shape(0));
        for _ in 0..2 {
            ops.force_clear_outcome(id, RegionOutcome::ProbeFailed);
        }
        let ticket = sys
            .request_clear(id, token, true)
            .expect("probe-fail clear");
        wait_until("first ProbeFailed was processed and deferred", || {
            ops.clear_calls(id) >= 1 && sys.deferred_waiting_for_test(id)
        });
        assert_eq!(sys.owner_token_for_test(id), Some(token));
        assert!(sys.coordinator_unknown(id));
        assert_eq!(ops.marker(id), Some(token));
        assert_eq!(ops.region(id), Some(shape(0)));
        sys.expedite_deferred_for_test(id);
        wait_until("second ProbeFailed was processed and deferred", || {
            ops.clear_calls(id) >= 2 && sys.deferred_waiting_for_test(id)
        });
        assert_eq!(sys.owner_token_for_test(id), Some(token));
        assert!(sys.coordinator_unknown(id));
        assert_eq!(ops.marker(id), Some(token));
        assert_eq!(ops.region(id), Some(shape(0)));
        sys.expedite_deferred_for_test(id);
        assert!(
            sys.wait_clear(ticket, Duration::from_secs(10)),
            "a later retry confirms and resolves the original clear ticket"
        );
        assert_eq!(ops.marker(id), None);
        assert_eq!(ops.region(id), None);
        assert!(!sys.coordinator_unknown(id));
        assert!(sys.restore_quiescent(id));
    }

    #[test]
    fn many_hung_probe_failures_do_not_delay_a_healthy_clear() {
        let ops = FakeOps::new();
        // With a long backoff, a worker that slept for deferred retries would stay blocked for
        // the whole window; the healthy window must still complete on the free workers.
        let sys = RegionSystem::new_with_backoff(ops.clone(), Duration::from_secs(60));
        let mut hung = Vec::new();
        for i in 0..12isize {
            let id = 900 + i;
            let token = next_region_token();
            sys.request_install(id, token, shape(0));
            wait_installed(&ops, id, token, &shape(0));
            ops.force_clear_outcome(id, RegionOutcome::ProbeFailed);
            let _ = sys.request_clear(id, token, true);
            hung.push((id, token));
        }
        let healthy = 950isize;
        let htoken = next_region_token();
        sys.request_install(healthy, htoken, shape(0));
        wait_installed(&ops, healthy, htoken, &shape(0));
        let ticket = sys
            .request_clear(healthy, htoken, true)
            .expect("healthy clear");
        assert!(
            sys.wait_clear(ticket, Duration::from_secs(10)),
            "healthy clear must confirm beside 12 hung windows"
        );
        assert_eq!(ops.marker(healthy), None);
        wait_until("all hung clears fail once and defer", || {
            hung.iter()
                .all(|(id, _)| ops.clear_calls(*id) == 1 && sys.deferred_waiting_for_test(*id))
        });
        for (id, token) in &hung {
            assert_eq!(ops.clear_calls(*id), 1, "no deferred retry ran yet");
            assert_eq!(
                ops.marker(*id),
                Some(*token),
                "hung marker kept while deferred"
            );
            assert_eq!(ops.region(*id), Some(shape(0)));
            assert!(sys.coordinator_unknown(*id));
            assert!(sys.deferred_waiting_for_test(*id));
        }
    }

    #[test]
    fn park_active_is_false_after_failed_install_unknown() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let id = 710isize;
        let token = next_region_token();
        let sh = shape(0);
        ops.force_install_outcome(id, InstallOutcome::Failed);
        sys.request_install(id, token, sh.clone());
        let until = Instant::now() + Duration::from_secs(2);
        while sys.install_pending(id) {
            assert!(Instant::now() < until, "failed install did not settle");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(sys.coordinator_unknown(id));
        assert!(
            !sys.park_active(id, token, &sh),
            "unknown ownership is never active: window must park far away"
        );
        let clear = sys.request_clear(id, token, true).expect("clear");
        assert!(sys.wait_clear(clear, Duration::from_secs(1)));
        assert!(sys.restore_quiescent(id));
    }

    #[test]
    fn fence_during_in_flight_install_lets_install_finish_then_clears() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let id = 720isize;
        let token = next_region_token();
        ops.hang(id);
        sys.request_install(id, token, shape(0));
        assert!(ops.wait_entered(id), "install is in flight");
        sys.fence(id);
        assert!(
            sys.install_pending(id),
            "fence does not pretend an in-flight install ended"
        );
        let ticket = sys.request_clear(id, token, true).expect("clear ticket");
        ops.release(id);
        assert!(
            sys.wait_clear(ticket, Duration::from_secs(1)),
            "queued clear runs after the fenced in-flight install finishes"
        );
        assert_eq!(ops.region(id), None);
        assert_eq!(ops.marker(id), None);
        assert!(sys.restore_quiescent(id));
        sys.unfence(id);
    }

    #[test]
    fn coalesced_queued_installs_only_install_the_latest_request() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let blockers = occupy_pool(&ops, &sys, 730);
        let id = 740isize;
        let first = next_region_token();
        let second = next_region_token();
        sys.request_install(id, first, shape(0));
        sys.request_install(id, second, shape(20));
        assert_eq!(sys.latest_token_for_test(id), Some(second));
        for b in blockers {
            ops.release(b);
        }
        wait_installed(&ops, id, second, &shape(20));
        assert_eq!(
            ops.install_calls(id),
            1,
            "coalesced installs execute once with the latest request"
        );
        assert_eq!(ops.region(id), Some(shape(20)));
        let clear = sys.request_clear(id, second, true).expect("clear");
        assert!(sys.wait_clear(clear, Duration::from_secs(1)));
        assert_eq!(ops.region(id), None);
    }

    #[test]
    fn restore_batch_shared_deadline_with_hung_destroyed_and_healthy_windows() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let mut entries = Vec::new();
        for i in 0..20isize {
            let id = 800 + i;
            let token = next_region_token();
            sys.request_install(id, token, shape(0));
            wait_installed(&ops, id, token, &shape(0));
            sys.fence(id);
            if i < 6 {
                // N1: a ProbeFailed clear is retried with backoff inside the shared deadline;
                // keep these six persistently busy past the 250 ms wait to verify the deadline
                // still bounds the batch while healthy/destroyed windows confirm.
                for _ in 0..5 {
                    ops.force_clear_outcome(id, RegionOutcome::ProbeFailed);
                }
            } else if i < 12 {
                ops.force_clear_outcome(id, RegionOutcome::NoMarker);
            }
            entries.push((id, token));
        }
        let started = Instant::now();
        let mut tickets = Vec::new();
        for (id, token) in &entries {
            tickets.push((*id, sys.request_clear(*id, *token, true).expect("ticket")));
        }
        let confirmed = sys.wait_clear_tickets(tickets, Duration::from_millis(250));
        assert!(
            started.elapsed() < Duration::from_millis(700),
            "20 mixed windows share one deadline: {:?}",
            started.elapsed()
        );
        for (i, (id, _)) in entries.iter().enumerate() {
            if i < 6 {
                assert!(
                    !confirmed.contains(id),
                    "hung/deferred window not confirmed"
                );
            } else {
                assert!(confirmed.contains(id), "healthy/destroyed window confirmed");
            }
        }
        assert_eq!(sys.workers_spawned(), REGION_WORKER_LIMIT);
        for (id, _) in &entries {
            sys.unfence(*id);
        }
    }
}
