//! Off-thread parked-window hiding-region operations.
//!
//! `SetWindowRgn` sends a cross-thread message and blocks until the target window's UI thread
//! pumps messages. A hung app therefore blocks any thread that calls it. The render and daemon
//! paths only enqueue an intent here; worker threads own every region syscall, one worker per HWND
//! at a time, so a hung window can pin only its own worker. Requests for one HWND coalesce to the
//! latest intent and never wait for a mutex held across a syscall. Ownership is carried as a
//! monotonic token stored in the window's marker property: a clear queued for an old park is
//! rejected once a newer park token exists, and a region the app changed after the marker was set
//! is preserved.
use crossbeam_channel::{Receiver, Sender, unbounded};
use planor::Rect;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use windows_sys::Win32::{
    Graphics::Gdi::{
        CombineRgn, CreateRectRgn, DeleteObject, EqualRgn, GetWindowRgn, RGN_DIFF, SetWindowRgn,
    },
    UI::WindowsAndMessaging::{GetPropW, RemovePropW, SetPropW},
};

pub(crate) type RegionToken = u64;
const PARKED_REGION_PROP: &str = "Planor.Parked.HidingRegion";

/// Window property name marking a hiding region Planor set as a parked-window region.
/// A new Planor process cannot see the old process's `PARKED` map, so a non-zero property lets it
/// clear a region the dead process left behind instead of leaving the window clipped invisible (#177).
pub(crate) fn parked_region_tag() -> Vec<u16> {
    crate::wide(PARKED_REGION_PROP)
}

static REGION_TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

/// Next ownership token. The process id in the high bits keeps a token from a previous Planor
/// process (or a plain legacy marker value) from matching a token of this process.
pub(crate) fn next_region_token() -> RegionToken {
    let seq = REGION_TOKEN_SEQ.fetch_add(1, Ordering::Relaxed) & 0xFFFF_FFFF;
    ((std::process::id() as u64) << 32) | seq
}

/// Whether `id` currently carries Planor's parked-hiding-region marker. A property read, not a
/// cross-thread message, so an unmarked application region is never queued for clearing.
pub(crate) fn has_parked_region(id: isize) -> bool {
    unsafe { !GetPropW(id as _, parked_region_tag().as_ptr()).is_null() }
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
    /// app replaced it after the marker was set). The app region stays; the Planor marker is gone.
    PreservedApp,
    /// No Planor marker was present; there was nothing to clear.
    NoMarker,
    /// The marker belongs to a different token; nothing was changed.
    StaleToken,
    /// A syscall or property operation failed; state was kept for a retry.
    Failed,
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
    /// The window already owns an unmarked region (app shape): keep it and do not hide the park
    /// with a Planor region.
    PreservedApp,
    Failed,
}

pub(crate) trait RegionBackend: Send + Sync + 'static {
    fn install_region(&self, id: isize, token: RegionToken, shape: &RegionShape) -> InstallOutcome;
    fn clear_region(&self, id: isize, owner: Option<&OwnedRegion>) -> RegionOutcome;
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

/// Whether the window's current region is exactly the Planor shape `shape`.
fn region_matches_shape(id: isize, shape: &RegionShape) -> bool {
    unsafe {
        let expected = build_region(shape);
        if expected.is_null() {
            return false;
        }
        let actual = CreateRectRgn(0, 0, 1, 1);
        if actual.is_null() {
            DeleteObject(expected as _);
            return false;
        }
        let kind = GetWindowRgn(id as _, actual);
        let matches = kind != 0 && EqualRgn(actual, expected) != 0;
        DeleteObject(actual as _);
        DeleteObject(expected as _);
        matches
    }
}

struct Win32RegionOps;

impl RegionBackend for Win32RegionOps {
    fn install_region(&self, id: isize, token: RegionToken, shape: &RegionShape) -> InstallOutcome {
        unsafe {
            let tag = parked_region_tag();
            if GetPropW(id as _, tag.as_ptr()).is_null() {
                let probe = CreateRectRgn(0, 0, 1, 1);
                if probe.is_null() {
                    return InstallOutcome::Failed;
                }
                let has_app_region = GetWindowRgn(id as _, probe) != 0;
                DeleteObject(probe as _);
                if has_app_region {
                    // An unmarked region belongs to the application: never replace it with a
                    // Planor hiding region. The physical park rect still hides the window except
                    // for its 1 px strip.
                    return InstallOutcome::PreservedApp;
                }
            }
            let rgn = build_region(shape);
            if rgn.is_null() {
                return InstallOutcome::Failed;
            }
            if SetWindowRgn(id as _, rgn, 0) == 0 {
                DeleteObject(rgn as _);
                return InstallOutcome::Failed;
            }
            if SetPropW(id as _, tag.as_ptr(), token as usize as _) == 0 {
                // Never leave an unmarked Planor region behind: remove it so no clipped window
                // lacks a recovery claim.
                SetWindowRgn(id as _, std::ptr::null_mut(), 0);
                return InstallOutcome::Failed;
            }
            InstallOutcome::Installed
        }
    }

    fn clear_region(&self, id: isize, owner: Option<&OwnedRegion>) -> RegionOutcome {
        unsafe {
            let tag = parked_region_tag();
            let marker = GetPropW(id as _, tag.as_ptr());
            if marker.is_null() {
                return RegionOutcome::NoMarker;
            }
            let marker_token = marker as usize as RegionToken;
            match owner {
                Some(owned) => {
                    if marker_token != owned.token {
                        return RegionOutcome::StaleToken;
                    }
                    if region_matches_shape(id, &owned.shape) {
                        if SetWindowRgn(id as _, std::ptr::null_mut(), 1) == 0 {
                            return RegionOutcome::Failed;
                        }
                        if RemovePropW(id as _, tag.as_ptr()).is_null() {
                            return RegionOutcome::Failed;
                        }
                        RegionOutcome::Cleared
                    } else {
                        // The app replaced our hiding region after we marked it: preserve the
                        // app-owned shape and release Planor's claim so a later clear cannot
                        // remove the app's region.
                        if RemovePropW(id as _, tag.as_ptr()).is_null() {
                            return RegionOutcome::Failed;
                        }
                        RegionOutcome::PreservedApp
                    }
                }
                None => {
                    // Marker left by a previous Planor process (or a failed install): the marker
                    // is Planor's claim, so clearing it preserves every unmarked app region.
                    if SetWindowRgn(id as _, std::ptr::null_mut(), 1) == 0 {
                        return RegionOutcome::Failed;
                    }
                    if RemovePropW(id as _, tag.as_ptr()).is_null() {
                        return RegionOutcome::Failed;
                    }
                    RegionOutcome::Cleared
                }
            }
        }
    }
}

#[derive(Clone)]
struct Scheduled {
    seq: u64,
    op: Op,
}

#[derive(Clone)]
enum Op {
    Install {
        token: RegionToken,
        shape: RegionShape,
    },
    /// `expected: Some(token)` clears the park token carried from a removed `PARKED` entry;
    /// `None` clears a stale Planor marker left by a previous process.
    Clear { expected: Option<RegionToken> },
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
    /// Park token whose hiding region was skipped to preserve an unmarked app-owned region.
    preserved_app_token: Option<RegionToken>,
    desired: Option<Scheduled>,
    in_flight: Option<Scheduled>,
    running: bool,
    waiters: Vec<Waiter>,
}

struct Inner {
    windows: HashMap<isize, WindowState>,
    idle: Vec<Sender<isize>>,
    next_seq: u64,
}

enum Dispatch {
    Reuse(Sender<isize>, isize),
    Spawn(isize),
}

fn dispatch_for(inner: &mut Inner, id: isize) -> Dispatch {
    match inner.idle.pop() {
        Some(tx) => Dispatch::Reuse(tx, id),
        None => Dispatch::Spawn(id),
    }
}

/// Completion handle for one confirmed region clear. Wait with [`RegionSystem::wait_clear`].
pub(crate) struct ClearTicket {
    id: isize,
    #[allow(dead_code)]
    seq: u64,
    rx: Receiver<RegionOutcome>,
}

/// A region operation system over a [`RegionBackend`]. Generic so tests can exercise the worker
/// scheduling, coalescing and token rules without real windows.
pub(crate) struct RegionSystem<B: RegionBackend> {
    backend: B,
    inner: Mutex<Inner>,
}

static WORKER_SEQ: AtomicUsize = AtomicUsize::new(1);

impl<B: RegionBackend> RegionSystem<B> {
    pub(crate) fn new(backend: B) -> Arc<Self> {
        Arc::new(Self {
            backend,
            inner: Mutex::new(Inner {
                windows: HashMap::new(),
                idle: Vec::new(),
                next_seq: 0,
            }),
        })
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Register a park intent for `id`. Never blocks on a region syscall or on a worker: it only
    /// records the latest desired state and, if needed, starts/assigns a worker. `token` is
    /// monotonic; a late older install request is ignored so a newer park keeps ownership.
    pub(crate) fn request_install(
        self: &Arc<Self>,
        id: isize,
        token: RegionToken,
        shape: RegionShape,
    ) {
        let mut resolves: Vec<(Sender<RegionOutcome>, RegionOutcome)> = Vec::new();
        let mut action: Option<Dispatch> = None;
        {
            let mut g = self.lock_inner();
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
                action = Some(dispatch_for(&mut g, id));
            }
        }
        for (tx, outcome) in resolves {
            let _ = tx.send(outcome);
        }
        if let Some(action) = action {
            self.perform_dispatch(action);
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
            .is_some_and(|s| matches!(s.op, Op::Clear { .. }))
            || ws
                .in_flight
                .as_ref()
                .is_some_and(|s| matches!(s.op, Op::Clear { .. }));
        if clearing {
            return false;
        }
        if ws.preserved_app_token == Some(token) {
            return true;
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

    /// Request a clear for `id`. `expected: Some(token)` carries the ownership token removed from
    /// the `PARKED` entry; a clear whose token is older than `latest_token` is rejected as stale.
    /// `None` clears a stale Planor marker left by a previous process. Never waits for a syscall.
    /// When `want_ticket` is true, returns a completion ticket (resolved immediately when stale).
    pub(crate) fn request_clear(
        self: &Arc<Self>,
        id: isize,
        expected: Option<RegionToken>,
        want_ticket: bool,
    ) -> Option<ClearTicket> {
        let (mut tx, rx) = if want_ticket {
            let (tx, rx) = unbounded();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let mut resolves: Vec<(Sender<RegionOutcome>, RegionOutcome)> = Vec::new();
        let mut action: Option<Dispatch> = None;
        let ticket_seq: u64;
        let mut immediate: Option<RegionOutcome> = None;
        {
            let mut g = self.lock_inner();
            let seq = {
                g.next_seq += 1;
                g.next_seq
            };
            let latest = g.windows.get(&id).and_then(|w| w.latest_token);
            let stale = match expected {
                Some(token) => latest.is_some_and(|l| l != token),
                None => latest.is_some(),
            };
            if stale {
                immediate = Some(RegionOutcome::StaleToken);
                ticket_seq = seq;
            } else {
                let ws = g.windows.entry(id).or_default();
                let same_clear =
                    |op: &Op| matches!(op, Op::Clear { expected: e } if *e == expected);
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
                        op: Op::Clear { expected },
                    });
                    ticket_seq = seq;
                    if let Some(tx) = tx.take() {
                        ws.waiters.push(Waiter { seq, tx });
                    }
                    if !ws.running {
                        ws.running = true;
                        action = Some(dispatch_for(&mut g, id));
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
        if let Some(action) = action {
            self.perform_dispatch(action);
        }
        rx.map(|rx| ClearTicket {
            id,
            seq: ticket_seq,
            rx,
        })
    }

    /// Wait until the clear represented by `ticket` is confirmed and no Planor region or pending
    /// install remains on the window. Bounded by `timeout`; false means the journal must stay.
    pub(crate) fn wait_clear(&self, ticket: ClearTicket, timeout: Duration) -> bool {
        let confirmed = match ticket.rx.recv_timeout(timeout) {
            Ok(outcome) => outcome.clear_confirmed(),
            Err(_) => false,
        };
        if !confirmed {
            return false;
        }
        let g = self.lock_inner();
        g.windows.get(&ticket.id).is_none_or(|ws| {
            ws.owner.is_none()
                && ws.latest_token.is_none()
                && !ws.desired.as_ref().is_some_and(is_install)
                && !ws.in_flight.as_ref().is_some_and(is_install)
        })
    }

    fn perform_dispatch(self: &Arc<Self>, action: Dispatch) {
        match action {
            Dispatch::Reuse(tx, id) => {
                if tx.send(id).is_err() && !self.spawn_worker(id) {
                    self.dispatch_failed(id);
                }
            }
            Dispatch::Spawn(id) => {
                if !self.spawn_worker(id) {
                    self.dispatch_failed(id);
                }
            }
        }
    }

    fn spawn_worker(self: &Arc<Self>, initial: isize) -> bool {
        let (tx, rx) = unbounded::<isize>();
        let sys = self.clone();
        let n = WORKER_SEQ.fetch_add(1, Ordering::Relaxed);
        std::thread::Builder::new()
            .name(format!("Planor.Region{n}"))
            .spawn(move || worker_main(sys, initial, tx, rx))
            .is_ok()
    }

    fn dispatch_failed(self: &Arc<Self>, id: isize) {
        let mut resolves = Vec::new();
        {
            let mut g = self.lock_inner();
            if let Some(ws) = g.windows.get_mut(&id) {
                ws.running = false;
                if let Some(old) = ws.desired.take()
                    && let Some(waiters) = take_waiters(ws, old.seq)
                {
                    for w in waiters {
                        resolves.push(w.tx);
                    }
                }
            }
        }
        crate::diag::trace("region worker unavailable; hiding region left for adoption");
        for tx in resolves {
            let _ = tx.send(RegionOutcome::Failed);
        }
    }

    fn process_window(self: &Arc<Self>, id: isize, idle_tx: &Sender<isize>) {
        loop {
            let job = {
                let mut g = self.lock_inner();
                let Some(ws) = g.windows.get_mut(&id) else {
                    return;
                };
                if let Some(job) = ws.desired.take() {
                    ws.in_flight = Some(job.clone());
                    Some(job)
                } else {
                    ws.running = false;
                    let empty = ws.owner.is_none()
                        && ws.latest_token.is_none()
                        && ws.preserved_app_token.is_none()
                        && ws.in_flight.is_none()
                        && ws.waiters.is_empty();
                    if empty {
                        g.windows.remove(&id);
                    }
                    g.idle.push(idle_tx.clone());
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
                                ws.preserved_app_token = None;
                            }
                            RegionOutcome::PreservedApp => {
                                ws.owner = None;
                                ws.preserved_app_token = Some(*token);
                            }
                            _ => {
                                // The replaced region's ownership is no longer reliable; a later
                                // clear with no tracked owner still clears a Planor marker.
                                ws.owner = None;
                                ws.preserved_app_token = None;
                            }
                        },
                        Op::Clear { expected } => {
                            if outcome.clear_confirmed() {
                                ws.owner = None;
                                ws.preserved_app_token = None;
                                if *expected == ws.latest_token {
                                    ws.latest_token = None;
                                }
                            } else if outcome == RegionOutcome::Failed
                                && *expected == ws.latest_token
                            {
                                // No newer park superseded the failed clear. Drop the latest-token
                                // guard (keeping the owned shape) so a retry without the removed
                                // park token can clear the still-marked Planor region.
                                ws.latest_token = None;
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
                InstallOutcome::PreservedApp => RegionOutcome::PreservedApp,
                InstallOutcome::Failed => RegionOutcome::Failed,
            },
            Op::Clear { .. } => {
                let owner = {
                    let g = self.lock_inner();
                    g.windows.get(&id).and_then(|ws| ws.owner.clone())
                };
                self.backend.clear_region(id, owner.as_ref())
            }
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

fn worker_main<B: RegionBackend>(
    sys: Arc<RegionSystem<B>>,
    mut id: isize,
    idle_tx: Sender<isize>,
    rx: Receiver<isize>,
) {
    loop {
        sys.process_window(id, &idle_tx);
        match rx.recv() {
            Ok(next) => id = next,
            Err(_) => return,
        }
    }
}

static WIN32_REGION: OnceLock<Arc<RegionSystem<Win32RegionOps>>> = OnceLock::new();

fn win32_regions() -> &'static Arc<RegionSystem<Win32RegionOps>> {
    WIN32_REGION.get_or_init(|| RegionSystem::new(Win32RegionOps))
}

pub(crate) fn request_install(id: isize, token: RegionToken, shape: RegionShape) {
    win32_regions().request_install(id, token, shape);
}

pub(crate) fn park_active(id: isize, token: RegionToken, shape: &RegionShape) -> bool {
    win32_regions().park_active(id, token, shape)
}

pub(crate) fn request_clear(
    id: isize,
    expected: Option<RegionToken>,
    want_ticket: bool,
) -> Option<ClearTicket> {
    win32_regions().request_clear(id, expected, want_ticket)
}

pub(crate) fn wait_clear(ticket: ClearTicket, timeout: Duration) -> bool {
    win32_regions().wait_clear(ticket, timeout)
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
        fn release(&self, id: isize) {
            let mut g = self.state.lock().unwrap();
            g.released.insert(id);
            self.cv.notify_all();
        }
    }

    #[derive(Default)]
    struct FakeState {
        markers: HashMap<isize, RegionToken>,
        regions: HashMap<isize, RegionShape>,
        clear_calls: HashMap<isize, usize>,
        fail_clears: HashMap<isize, usize>,
    }

    struct FakeInner {
        state: Mutex<FakeState>,
        gate: Gate,
    }

    #[derive(Clone)]
    struct FakeOps(Arc<FakeInner>);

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
        fn region(&self, id: isize) -> Option<RegionShape> {
            self.0.state.lock().unwrap().regions.get(&id).cloned()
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
        fn replace_region_with_app_shape(&self, id: isize, app: RegionShape) {
            self.0.state.lock().unwrap().regions.insert(id, app);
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
        fn hang(&self, id: isize) {
            self.0.gate.hang(id);
        }
        fn wait_entered(&self, id: isize) -> bool {
            self.0.gate.wait_entered(id, Duration::from_secs(2))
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
            let mut s = self.0.state.lock().unwrap();
            s.markers.insert(id, token);
            s.regions.insert(id, shape.clone());
            InstallOutcome::Installed
        }

        fn clear_region(&self, id: isize, owner: Option<&OwnedRegion>) -> RegionOutcome {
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
            let mut s = self.0.state.lock().unwrap();
            let Some(marker) = s.markers.get(&id).copied() else {
                return RegionOutcome::NoMarker;
            };
            match owner {
                Some(owned) => {
                    if marker != owned.token {
                        return RegionOutcome::StaleToken;
                    }
                    if s.regions.get(&id) == Some(&owned.shape) {
                        s.regions.remove(&id);
                        s.markers.remove(&id);
                        RegionOutcome::Cleared
                    } else {
                        // Keep the app-shaped region; only release Planor's claim.
                        s.markers.remove(&id);
                        RegionOutcome::PreservedApp
                    }
                }
                None => {
                    s.regions.remove(&id);
                    s.markers.remove(&id);
                    RegionOutcome::Cleared
                }
            }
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
        let ticket_a = sys.request_clear(hung, Some(t1), true).expect("ticket a");
        let ticket_b = sys.request_clear(hung, Some(t1), true).expect("ticket b");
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
            matches!(
                ticket_a.rx.try_recv(),
                Err(crossbeam_channel::TryRecvError::Empty)
            ),
            "the hung clear stays pending"
        );

        let started = Instant::now();
        let ticket_h = sys
            .request_clear(healthy, Some(t2), true)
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

        // A repark starts before the old park's clear request reaches the coordinator (the removed
        // PARKED entry carried `first` as its token).
        let second = next_region_token();
        let second_shape = shape(200);
        sys.request_install(id, second, second_shape.clone());
        wait_marker(&ops, id, Some(second));

        let stale_ticket = sys
            .request_clear(id, Some(first), true)
            .expect("stale ticket");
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

        let clear_ticket = sys
            .request_clear(id, Some(second), true)
            .expect("clear ticket");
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
        let ticket = sys.request_clear(id, Some(token), true).expect("ticket");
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
        let retry = sys.request_clear(id, Some(token), true).expect("retry");
        assert!(sys.wait_clear(retry, Duration::from_secs(1)));
        assert_eq!(ops.marker(id), None);
    }

    #[test]
    fn failed_clear_keeps_its_region_and_retries_without_the_removed_park_token() {
        let ops = FakeOps::new();
        let sys = RegionSystem::new(ops.clone());
        let id = 60isize;
        let token = next_region_token();
        sys.request_install(id, token, shape(0));
        wait_marker(&ops, id, Some(token));
        ops.fail_next_clear(id);
        let first = sys.request_clear(id, Some(token), true).expect("first");
        assert!(!sys.wait_clear(first, Duration::from_secs(1)));
        assert_eq!(
            ops.marker(id),
            Some(token),
            "a failed clear leaves the marker for recovery"
        );

        let retry = sys.request_clear(id, None, true).expect("retry");
        assert!(
            sys.wait_clear(retry, Duration::from_secs(1)),
            "a stale clear without a park token retries an owned region after a failed clear"
        );
        assert_eq!(ops.marker(id), None);
        assert_eq!(ops.region(id), None);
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

        let ticket = sys.request_clear(id, Some(token), true).expect("ticket");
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
    }
}
