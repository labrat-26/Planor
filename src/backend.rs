use crate::daemon::Saved;
use crate::win32;
use crate::{Result, config, folder, instance, wide};
use planor::Rect;
use std::io;
use windows_sys::Win32::{
    Foundation::*, UI::Input::KeyboardAndMouse::GetAsyncKeyState, UI::WindowsAndMessaging::*,
};

#[derive(Clone, Debug)]
pub(crate) struct WindowPlacementInfo {
    pub pid: u32,
    pub flags: u32,
    pub show: u32,
    pub min: [i32; 2],
    pub max: [i32; 2],
    pub normal: [i32; 4],
    pub rect: [i32; 4],
    pub topmost: bool,
}

/// Abstraction over Win32/DWM/VirtualDesktop OS queries and mutations so `Engine` and `Journal`
/// can run identically against either the real desktop (`Win32Backend`) or a deterministic
/// simulated desktop (`FakeBackend` in tests).
pub(crate) trait WindowBackend {
    fn get_recovery_cookie(&self, id: isize) -> usize;
    fn set_recovery_cookie(&self, id: isize, cookie: usize) -> Result<()>;
    fn remove_recovery_cookie(&self, id: isize);
    fn get_window_pid(&self, id: isize) -> Option<u32>;
    fn get_window_placement(&self, id: isize) -> Option<WindowPlacementInfo>;
    fn restore_window_placement(&self, id: isize, saved: &Saved) -> bool;
    /// Restore a batch of saved placements. The default restores each window singly; the Win32
    /// backend fences all windows, requests all clears at once and waits once with a shared
    /// deadline before restoring placement only for confirmed windows.
    fn restore_window_batch(&self, items: &[(isize, &Saved)]) -> Vec<bool> {
        items
            .iter()
            .map(|(id, saved)| self.restore_window_placement(*id, saved))
            .collect()
    }

    fn monitors(&self) -> Vec<(String, Rect, Rect)>;
    fn current_desktop(&self) -> Option<u128>;
    fn on_current_desktop(&self, id: isize) -> bool;

    fn windows(&self) -> Vec<isize>;
    fn eligible(&self, id: isize, cfg: &toml::Value) -> bool;
    fn external(&self, id: isize) -> bool;
    fn overlay_occluder(&self, id: isize) -> bool;
    fn class_of(&self, id: isize) -> String;
    fn frame(&self, id: isize) -> Option<Rect>;
    fn window_rect(&self, id: isize) -> Option<Rect>;
    fn minimum(&self, id: isize, horizontal: bool) -> i32;
    fn minimum_size(&self, id: isize) -> (i32, i32) {
        (self.minimum(id, true), self.minimum(id, false))
    }
    /// The app's maximum size (`i32::MAX` = none).
    fn maximum_size(&self, _id: isize) -> (i32, i32) {
        (i32::MAX, i32::MAX)
    }
    /// How far the visible top-level windows owned by `id` (tool palettes such as the Android
    /// emulator's side toolbar) stick out past `main`'s right and bottom edges, in pixels. The tile
    /// reserves this space so a neighbour never covers the palette; `(0, 0)` when there is none.
    fn owned_extent(&self, _id: isize, _main: Rect) -> (i32, i32) {
        (0, 0)
    }
    fn owner(&self, id: isize) -> isize;
    fn root_owner(&self, id: isize) -> isize;
    fn foreground(&self) -> isize;
    fn is_window(&self, id: isize) -> bool;
    fn is_visible(&self, id: isize) -> bool;
    fn is_iconic(&self, id: isize) -> bool;
    fn is_cloaked(&self, id: isize) -> bool;
    fn is_zoomed(&self, id: isize) -> bool;
    fn in_movesize(&self, id: isize) -> Option<bool>;
    fn has_caption(&self, id: isize) -> bool;
    fn window_at_point(&self, x: i32, y: i32) -> isize;

    fn activate(&self, id: isize);
    fn place(&self, items: &[(isize, Rect)]) -> Result<()>;
    fn place_async(&self, items: &[(isize, Rect)]) -> Result<()> {
        self.place(items)
    }
    fn show_no_activate(&self, id: isize);
    fn minimize_no_activate(&self, id: isize);
    fn restore_window(&self, id: isize);
    fn set_topmost(&self, id: isize, topmost: bool);
    /// Raise to the top of its z band without activating it (an unmanaged window must sit above the tiles).
    fn raise_no_activate(&self, id: isize);
    /// Whether the window's app has stopped pumping messages (`IsHungAppWindow`). A synchronous call on such a window
    /// blocks the caller until the app recovers, so the daemon thread must not make one (#133).
    fn is_hung(&self, _id: isize) -> bool {
        false
    }
    /// Whether this backend runs inside an isolated test instance (`PLANOR_INSTANCE`); only the
    /// real Win32 backend reads the environment. The simulated desktop is never isolated by an
    /// environment variable set by an unrelated parallel test.
    fn isolated_instance(&self) -> bool {
        !crate::instance().is_empty()
    }
    fn move_window_async(&self, id: isize, x: i32, y: i32);
    /// Executable file name of the window's process (`code.exe`), lowercase; empty when unknown.
    fn process_name(&self, _id: isize) -> String {
        String::new()
    }
    /// Whether the window's process is elevated. `Some(false)` explicitly means normal integrity;
    /// `None` or `Some(true)` means the dragged-window alpha must skip it (UIPI).
    fn window_is_elevated(&self, _id: isize) -> Option<bool> {
        Some(false)
    }
    /// Capture the exact original ex-style/layered attributes for dragged-window translucency.
    /// `None` when unsafe: color-key or per-pixel layered window, or a failed query.
    fn drag_alpha_capture(&self, _id: isize) -> Option<crate::alpha::DragAlphaSaved> {
        None
    }
    /// Request drawing the dragged window at `alpha`; must not block the caller. Returns false
    /// when the request was refused (probe failure) and no write was queued.
    fn drag_alpha_apply(
        &self,
        _id: isize,
        _saved: &crate::alpha::DragAlphaSaved,
        _alpha: u8,
    ) -> bool {
        false
    }
    /// Request restoring the exact original ex-style and layered attributes without blocking.
    fn drag_alpha_restore(&self, _id: isize, _saved: &crate::alpha::DragAlphaSaved) {}
    /// Whether the window currently has the exact original state (or is gone / HWND reused).
    fn drag_alpha_restored(&self, _id: isize, _saved: &crate::alpha::DragAlphaSaved) -> bool {
        true
    }
    /// Whether Windows has "Animation effects" on. Reduced motion reads as false.
    fn os_animations_enabled(&self) -> bool {
        true
    }
    /// Switch the native transition of one window off. False when DWM refuses (higher integrity level).
    fn set_transitions_disabled(&self, _id: isize, _disabled: bool) -> bool {
        true
    }
    /// Global fallback for windows that refuse the per-window switch (backed up, restored on exit).
    fn disable_native_animations_globally(&self) {}
    /// Put back what `disable_native_animations_globally` changed (stop, pause).
    fn restore_native_animations_globally(&self) {}

    fn cursor_pos(&self) -> (i32, i32);
    /// Show the "Group mode" OSD on the monitor with these bounds, or hide it (`None`).
    fn set_group_badge(&self, _monitor: Option<Rect>) {}
    /// #209: show directional fling arrows centered on the destination monitor, or clear (`None`).
    fn flash_fling(&self, _monitor: Option<Rect>, _dir: (i8, i8)) {}
    /// #67: the last mouse-button release seen by the low-level hook, as `(sequence, point)`; the sequence grows
    /// on every release and 0 means none was seen (hooks not installed).
    fn last_release(&self) -> (u64, (i32, i32)) {
        (0, (0, 0))
    }
    fn set_cursor_pos(&self, x: i32, y: i32);
    fn key_down(&self, vk: i32) -> bool;
    fn primary_button_down(&self) -> bool {
        self.key_down(0x01)
    }

    fn load_config(&self) -> Result<toml::Value>;
    /// `None` => skip overlay holes; `Some(None)` => all unmanaged windows;
    /// `Some(Some(cls))` => only unmanaged windows of class `cls`.
    fn holes_class_filter(&self) -> Option<Option<String>>;
    fn frames_log_dir(&self) -> Option<std::path::PathBuf>;
    fn max_refresh_hz(&self) -> f64 {
        60.0
    }
    fn contact_dpi(&self) -> Option<f64> {
        Some(96.0)
    }
}

const RECOVERY_PROP: &str = "Planor.Recovery.Identity";

pub(crate) struct Win32Backend;

impl WindowBackend for Win32Backend {
    fn get_recovery_cookie(&self, id: isize) -> usize {
        let tag = wide(RECOVERY_PROP);
        unsafe { GetPropW(id as HWND, tag.as_ptr()) as usize }
    }

    fn set_recovery_cookie(&self, id: isize, cookie: usize) -> Result<()> {
        let tag = wide(RECOVERY_PROP);
        if unsafe { SetPropW(id as HWND, tag.as_ptr(), cookie as HANDLE) } == 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }

    fn remove_recovery_cookie(&self, id: isize) {
        let tag = wide(RECOVERY_PROP);
        unsafe { RemovePropW(id as HWND, tag.as_ptr()) };
    }

    fn get_window_pid(&self, id: isize) -> Option<u32> {
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(id as HWND, &mut pid) };
        Some(pid)
    }

    fn get_window_placement(&self, id: isize) -> Option<WindowPlacementInfo> {
        unsafe {
            let hwnd = id as HWND;
            let mut p = WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as _,
                ..Default::default()
            };
            let mut r = RECT::default();
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if GetWindowPlacement(hwnd, &mut p) == 0 || GetWindowRect(hwnd, &mut r) == 0 {
                return None;
            }
            let n = p.rcNormalPosition;
            Some(WindowPlacementInfo {
                pid,
                flags: p.flags,
                show: p.showCmd,
                min: [p.ptMinPosition.x, p.ptMinPosition.y],
                max: [p.ptMaxPosition.x, p.ptMaxPosition.y],
                normal: [n.left, n.top, n.right, n.bottom],
                rect: [r.left, r.top, r.right, r.bottom],
                topmost: GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST != 0,
            })
        }
    }

    fn restore_window_placement(&self, id: isize, s: &Saved) -> bool {
        self.restore_window_batch(&[(id, s)])[0]
    }

    fn restore_window_batch(&self, items: &[(isize, &Saved)]) -> Vec<bool> {
        if items.is_empty() {
            return Vec::new();
        }
        // Queue every journaled dragged-window alpha restore first; they run on the bounded alpha
        // worker. The wait below is bounded (like the region clear wait) so a hung app keeps its
        // journal entry for the next start/stop instead of freezing shutdown.
        for &(id, saved) in items {
            if let Some(alpha) = &saved.drag_alpha
                && !crate::alpha::restored_settled(id, alpha)
            {
                crate::alpha::request_restore(id, alpha.clone());
            }
        }
        let alpha_deadline = std::time::Instant::now() + restore_clears_deadline();
        loop {
            let pending = items.iter().any(|(id, saved)| {
                saved
                    .drag_alpha
                    .as_ref()
                    .is_some_and(|a| !crate::alpha::restored_settled(*id, a))
            });
            if !pending || std::time::Instant::now() >= alpha_deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        // Set per-HWND fences first: no new installs are accepted while restore is in progress.
        // Collect in-process park tokens and enqueue all clear requests before waiting once.
        let mut tokens: Vec<(isize, Option<crate::region::RegionToken>)> = Vec::new();
        let mut tickets: Vec<(isize, crate::region::ClearTicket)> = Vec::new();
        let mut adopted: std::collections::HashSet<isize> = std::collections::HashSet::new();
        for &(id, _) in items {
            let token = win32::restore_fence_start(id);
            if let Some(t) = token {
                if let Some(ticket) = crate::region::request_clear(id, t, true) {
                    tickets.push((id, ticket));
                }
            } else if let Some(ticket) = crate::region::request_persisted_clear_if_matches(id, true)
            {
                tickets.push((id, ticket));
                adopted.insert(id);
            }
            tokens.push((id, token));
        }
        let confirmed = crate::region::wait_clear_tickets(tickets, restore_clears_deadline());
        let mut results = Vec::with_capacity(items.len());
        for ((id, saved), (_, token)) in items.iter().zip(tokens.iter()) {
            let id = *id;
            // Confirmed requires the fenced coordinator to be quiescent AND the marker absent,
            // and any journaled drag alpha restored to its exact original state.
            let clear_ok = (token.is_none() && !adopted.contains(&id)) || confirmed.contains(&id);
            let alpha_ok = saved
                .drag_alpha
                .as_ref()
                .is_none_or(|a| crate::alpha::restored_settled(id, a));
            let ready = clear_ok && win32::restore_confirmed(id) && alpha_ok;
            if ready
                && !win32::is_hung(id)
                && win32::responds_within(id, 20)
                && restore_placement_only(id, saved)
            {
                win32::restore_commit(id);
                results.push(true);
            } else {
                // The fence covered only this bounded restore attempt. Lift it after the attempt so
                // a failed startup restore does not make the browser park far away (no painting)
                // for the whole session; the journal entry and recovery cookie stay for the next
                // restore/repair.
                win32::restore_unfence(id);
                results.push(false);
            }
        }
        results
    }

    fn monitors(&self) -> Vec<(String, Rect, Rect)> {
        win32::monitors()
    }

    fn current_desktop(&self) -> Option<u128> {
        winvd::get_current_desktop()
            .ok()?
            .get_id()
            .ok()
            .map(|g| g.to_u128())
    }

    fn on_current_desktop(&self, id: isize) -> bool {
        winvd::is_window_on_current_desktop(windows58::Win32::Foundation::HWND(id as _)).ok()
            == Some(true)
    }

    fn windows(&self) -> Vec<isize> {
        win32::windows()
    }

    fn eligible(&self, id: isize, cfg: &toml::Value) -> bool {
        win32::eligible(id, cfg)
    }

    fn external(&self, id: isize) -> bool {
        win32::external(id)
    }

    fn overlay_occluder(&self, id: isize) -> bool {
        win32::overlay_occluder(id)
    }

    fn class_of(&self, id: isize) -> String {
        win32::class_of(id)
    }

    fn frame(&self, id: isize) -> Option<Rect> {
        win32::frame(id)
    }

    fn window_rect(&self, id: isize) -> Option<Rect> {
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(id as _, &mut rect) } != 0 {
            Some(win32::rect(rect))
        } else {
            None
        }
    }

    fn minimum(&self, id: isize, horizontal: bool) -> i32 {
        win32::minimum(id, horizontal)
    }

    fn minimum_size(&self, id: isize) -> (i32, i32) {
        win32::minimum_size(id)
    }

    fn maximum_size(&self, id: isize) -> (i32, i32) {
        win32::maximum_size(id)
    }

    fn owned_extent(&self, id: isize, main: Rect) -> (i32, i32) {
        win32::owned_extent(id, main)
    }

    fn owner(&self, id: isize) -> isize {
        unsafe { GetWindow(id as _, GW_OWNER) as isize }
    }

    fn root_owner(&self, id: isize) -> isize {
        let root = unsafe { GetAncestor(id as _, GA_ROOTOWNER) as isize };
        if root != 0 { root } else { id }
    }

    fn foreground(&self) -> isize {
        unsafe { GetForegroundWindow() as isize }
    }

    fn is_window(&self, id: isize) -> bool {
        unsafe { IsWindow(id as _) != 0 }
    }

    fn is_visible(&self, id: isize) -> bool {
        unsafe { IsWindowVisible(id as _) != 0 }
    }

    fn is_iconic(&self, id: isize) -> bool {
        unsafe { IsIconic(id as _) != 0 }
    }

    fn is_cloaked(&self, id: isize) -> bool {
        win32::is_cloaked(id)
    }

    fn is_zoomed(&self, id: isize) -> bool {
        unsafe { IsZoomed(id as _) != 0 }
    }

    fn in_movesize(&self, id: isize) -> Option<bool> {
        win32::in_movesize(id)
    }

    fn has_caption(&self, id: isize) -> bool {
        unsafe { GetWindowLongW(id as _, GWL_STYLE) as u32 & WS_CAPTION != 0 }
    }

    fn window_at_point(&self, x: i32, y: i32) -> isize {
        unsafe { GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT) as isize }
    }

    fn activate(&self, id: isize) {
        // `SetForegroundWindow` plus the thread-input dance can block for tens of milliseconds while another app is
        // busy. It runs on its own thread so the daemon keeps laying out and the border keeps pace; activations are
        // handled in order and only the newest pending one is applied.
        static WORKER: std::sync::OnceLock<std::sync::mpsc::Sender<isize>> =
            std::sync::OnceLock::new();
        let tx = WORKER.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel::<isize>();
            std::thread::spawn(move || {
                crate::perf::register_thread("activate");
                while let Ok(mut id) = rx.recv() {
                    while let Ok(newer) = rx.try_recv() {
                        id = newer;
                    }
                    win32::activate(id);
                }
            });
            tx
        });
        if tx.send(id).is_err() {
            win32::activate(id)
        }
    }

    fn place(&self, items: &[(isize, Rect)]) -> Result<()> {
        win32::place(items)
    }

    fn place_async(&self, items: &[(isize, Rect)]) -> Result<()> {
        win32::place_async_checked(items)
    }

    fn show_no_activate(&self, id: isize) {
        unsafe { ShowWindow(id as _, SW_SHOWNOACTIVATE) };
    }

    fn minimize_no_activate(&self, id: isize) {
        unsafe { ShowWindow(id as _, SW_SHOWMINNOACTIVE) };
    }

    fn restore_window(&self, id: isize) {
        unsafe { ShowWindow(id as _, SW_RESTORE) };
    }

    fn is_hung(&self, id: isize) -> bool {
        win32::is_hung(id)
    }

    fn raise_no_activate(&self, id: isize) {
        // Another process's window: a hung app is skipped, the call would block the daemon thread until it recovers.
        // Not posted with SWP_ASYNCWINDOWPOS: that made the live close-animation tests fail every run (2026-12-14), so a
        // thread that hangs between this check and the call can still block (Windows flags a hang after about 5 s).
        if win32::is_hung(id) {
            return;
        }
        unsafe {
            if SetWindowPos(
                id as _,
                HWND_TOP,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            ) == 0
            {
                let e = std::io::Error::last_os_error();
                win32::record_place_error(Some(id), &e, "raising a window above the tiles failed");
            }
        }
    }

    fn set_topmost(&self, id: isize, topmost: bool) {
        // Synchronous on purpose (the lifted window must be on top before the next frame), so a hung app is skipped.
        if win32::is_hung(id) {
            return;
        }
        unsafe {
            if SetWindowPos(
                id as _,
                if topmost {
                    HWND_TOPMOST
                } else {
                    HWND_NOTOPMOST
                },
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            ) == 0
            {
                let e = std::io::Error::last_os_error();
                win32::record_place_error(Some(id), &e, "changing a window's topmost state failed");
            }
        }
    }

    fn move_window_async(&self, id: isize, x: i32, y: i32) {
        win32::unpark(id);
        unsafe {
            if SetWindowPos(
                id as _,
                std::ptr::null_mut(),
                x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
            ) == 0
            {
                let e = std::io::Error::last_os_error();
                win32::record_place_error(Some(id), &e, "SetWindowPos (async window move) failed");
            }
        }
    }

    fn process_name(&self, id: isize) -> String {
        win32::process_name(id)
    }

    fn window_is_elevated(&self, id: isize) -> Option<bool> {
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(id as HWND, &mut pid) };
        if pid == 0 {
            return None;
        }
        crate::db::is_process_elevated(pid)
    }

    fn drag_alpha_capture(&self, id: isize) -> Option<crate::alpha::DragAlphaSaved> {
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(id as HWND, &mut pid) };
        crate::alpha::capture_original(id, pid)
    }

    fn drag_alpha_apply(&self, id: isize, saved: &crate::alpha::DragAlphaSaved, alpha: u8) -> bool {
        crate::alpha::request_apply(id, saved.clone(), alpha);
        true
    }

    fn drag_alpha_restore(&self, id: isize, saved: &crate::alpha::DragAlphaSaved) {
        crate::alpha::request_restore(id, saved.clone());
    }

    fn drag_alpha_restored(&self, id: isize, saved: &crate::alpha::DragAlphaSaved) -> bool {
        crate::alpha::restored_settled(id, saved)
    }

    fn os_animations_enabled(&self) -> bool {
        win32::os_animations_enabled()
    }

    fn set_transitions_disabled(&self, id: isize, disabled: bool) -> bool {
        win32::set_window_transitions_disabled(id, disabled)
    }

    fn disable_native_animations_globally(&self) {
        if let Ok(path) = crate::db::resolve_db_path() {
            win32::disable_native_animations_globally_async(&path);
        }
    }

    fn restore_native_animations_globally(&self) {
        if let Ok(path) = crate::db::resolve_db_path() {
            win32::restore_native_animations(&path);
        }
    }

    fn last_release(&self) -> (u64, (i32, i32)) {
        win32::last_release()
    }

    fn cursor_pos(&self) -> (i32, i32) {
        let mut p = POINT::default();
        unsafe { GetCursorPos(&mut p) };
        (p.x, p.y)
    }

    fn set_cursor_pos(&self, x: i32, y: i32) {
        unsafe { SetCursorPos(x, y) };
    }

    fn key_down(&self, vk: i32) -> bool {
        unsafe { GetAsyncKeyState(vk) < 0 }
    }

    fn primary_button_down(&self) -> bool {
        let swapped = unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0;
        self.key_down(if swapped { 0x02 } else { 0x01 })
    }

    fn load_config(&self) -> Result<toml::Value> {
        config()
    }

    fn holes_class_filter(&self) -> Option<Option<String>> {
        if instance().is_empty() {
            Some(None)
        } else {
            std::env::var("PLANOR_HOLES").ok().map(Some)
        }
    }

    fn frames_log_dir(&self) -> Option<std::path::PathBuf> {
        folder("LOCALAPPDATA").ok()
    }

    fn max_refresh_hz(&self) -> f64 {
        win32::max_monitor_refresh_hz()
    }

    fn set_group_badge(&self, monitor: Option<Rect>) {
        crate::group_badge::set(monitor);
    }

    fn flash_fling(&self, monitor: Option<Rect>, dir: (i8, i8)) {
        crate::group_badge::flash_fling(monitor, dir);
    }

    fn contact_dpi(&self) -> Option<f64> {
        crate::input::last_contacts_dpi()
    }
}

/// Shared deadline for the batched restore clear wait (~750 ms for any number of windows).
const RESTORE_CLEARS_DEADLINE: std::time::Duration = std::time::Duration::from_millis(750);

#[cfg(test)]
thread_local! {
    static RESTORE_TEST_DEADLINE_MS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn set_restore_deadline_for_test(ms: u64) {
    RESTORE_TEST_DEADLINE_MS.with(|v| v.set(ms));
}

fn restore_clears_deadline() -> std::time::Duration {
    #[cfg(test)]
    {
        let over = RESTORE_TEST_DEADLINE_MS.with(|v| v.get());
        if over > 0 {
            return std::time::Duration::from_millis(over);
        }
    }
    RESTORE_CLEARS_DEADLINE
}

/// Restore one window's saved placement without touching its region/fence (the caller confirmed
/// the region clear and checked the window is not hung). SetWindowPlacement / SetWindowPos on a
/// hung app's window block until it pumps messages, which froze `planor stop` (#133).
fn restore_placement_only(id: isize, s: &Saved) -> bool {
    unsafe {
        let h = id as HWND;
        // SetWindowPlacement applies showCmd to visibility. A window the app hid itself (a closed Chrome window
        // kept alive in background mode leaves WS_VISIBLE cleared) must stay hidden: Planor never shows a window
        // the app hid. A visible window must never be hidden by a stale SW_HIDE placement either.
        let show = if IsWindowVisible(h) == 0 {
            SW_HIDE as u32
        } else if s.show == SW_HIDE as u32 {
            SW_SHOWNORMAL as u32
        } else {
            s.show
        };
        let [left, top, right, bottom] = s.normal;
        let p = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as _,
            flags: s.flags,
            showCmd: show,
            ptMinPosition: POINT {
                x: s.min[0],
                y: s.min[1],
            },
            ptMaxPosition: POINT {
                x: s.max[0],
                y: s.max[1],
            },
            rcNormalPosition: RECT {
                left,
                top,
                right,
                bottom,
            },
        };
        if SetWindowPlacement(h, &p) == 0 {
            return false;
        }
        let [x, y, r, b] = s.rect;
        let flags = SWP_NOACTIVATE
            | if show == SW_SHOWNORMAL as u32 || show == SW_HIDE as u32 {
                0
            } else {
                SWP_NOMOVE | SWP_NOSIZE
            };
        SetWindowPos(
            h,
            if s.topmost {
                HWND_TOPMOST
            } else {
                HWND_NOTOPMOST
            },
            x,
            y,
            r - x,
            b - y,
            flags,
        ) != 0
    }
}

#[cfg(test)]
pub(crate) mod sim {
    use super::*;
    use crate::render;
    use std::collections::{BTreeMap, HashMap, HashSet};
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Debug)]
    pub(crate) struct SimWindow {
        pub id: isize,
        pub pid: u32,
        pub process: String,
        pub class: String,
        pub desktop: u128,
        pub rect: Rect,
        pub normal_rect: Rect,
        pub min_w: i32,
        pub min_h: i32,
        /// The simulated application's maximum size (0 = none).
        pub max_w: i32,
        pub max_h: i32,
        /// When set (> min_w/min_h), simulates an application refusing smaller sizes on `place`.
        pub min_enforced_w: i32,
        pub min_enforced_h: i32,
        /// When > 0, simulates an aspect-ratio-locked application (the Android emulator phone window):
        /// `place` keeps the requested height but pins the width to `height * aspect_w_per_h` when that
        /// is narrower, or keeps the width and pins the height when the requested width is too narrow for
        /// the ratio. The app then reports its real frame as a rejected placement.
        pub aspect_w_per_h: f64,
        pub visible: bool,
        pub iconic: bool,
        pub zoomed: bool,
        pub cloaked: bool,
        pub topmost: bool,
        /// `WS_EX_TRANSPARENT`: a click-through overlay (game or recording HUD) the overlay may paint over.
        pub transparent: bool,
        pub toolwindow: bool,
        pub noactivate: bool,
        pub thickframe: bool,
        pub caption: bool,
        pub owner: isize,
        pub cookie: usize,
        pub elevated: bool,
        pub in_movesize: Option<bool>,
        /// Simulates a hung app (IsHungAppWindow): synchronous placement calls on it would block the caller.
        pub hung: bool,
        /// Simulates a parked hiding region whose off-thread clear is not confirmed yet:
        /// `restore_window_placement` restores the placement but reports false, like the real
        /// backend when the region-clear confirmation times out.
        pub region_unconfirmed: bool,
        /// When set, `place` refuses to move this window with that Win32 error code (an elevated app refusing
        /// through UIPI, ERROR_ACCESS_DENIED = 5).
        pub refuse_move_code: Option<i32>,
        /// Simulates a visible owned tool palette sticking out past the window's right edge by this
        /// many pixels (the Android emulator's side toolbar).
        pub owned_right: i32,
        /// Original extended style (mirrors `GWL_EXSTYLE`).
        pub ex_style: u32,
        /// Current layered attributes when the window already uses `WS_EX_LAYERED`.
        pub layered: Option<crate::alpha::LayeredAttributes>,
        /// Simulates a window that does not answer the 2 ms `WM_NULL` probe.
        pub probe_fails: bool,
    }

    impl SimWindow {
        pub fn new(id: isize, rect: Rect) -> Self {
            Self {
                id,
                pid: 1000 + (id.unsigned_abs() as u32),
                process: "notepad.exe".into(),
                class: "Notepad".into(),
                desktop: 1,
                rect,
                normal_rect: rect,
                min_w: 160,
                min_h: 120,
                max_w: 0,
                max_h: 0,
                min_enforced_w: 0,
                min_enforced_h: 0,
                aspect_w_per_h: 0.0,
                owned_right: 0,
                visible: true,
                iconic: false,
                zoomed: false,
                cloaked: false,
                topmost: false,
                transparent: false,
                toolwindow: false,
                noactivate: false,
                thickframe: true,
                caption: true,
                owner: 0,
                cookie: 0,
                elevated: false,
                in_movesize: None,
                hung: false,
                region_unconfirmed: false,
                refuse_move_code: None,
                ex_style: 0,
                layered: None,
                probe_fails: false,
            }
        }
    }

    #[derive(Clone, Debug)]
    pub(crate) struct SimSceneSummary {
        pub epoch: u64,
        pub duration: u64,
        pub tiles_len: usize,
        pub tiles: Vec<(isize, Rect)>,
        pub action: &'static str,
        /// The scene was live (fingers on the pad or momentum): the renderer keeps polling live stand-ins.
        pub live: bool,
        pub holes: Vec<Rect>,
        pub cue: Option<crate::cue::GestureCue>,
        pub drag_border: Option<(Rect, u32)>,
        pub covered: Vec<isize>,
        pub tile_colors: Vec<(isize, Option<u32>)>,
        /// `(id, os_frame)` for fullscreen tiles: the backend-sampled frame the renderer preserves (#80).
        pub os_frames: Vec<(isize, Option<Rect>)>,
        /// The window animations Planor draws this scene (GPU sprites in the real renderer).
        pub sprites: Vec<planor::anim::Sprite>,
        pub drag_opacity: f32,
        /// The window carried by the active drag: the only one allowed to use `drag_opacity`.
        pub dragged_id: Option<isize>,
        pub reduced_motion: bool,
        pub slot_bar: Option<crate::cue::SlotBar>,
        pub shadow_preview: Vec<render::ShadowTile>,
    }

    pub(crate) struct SimDesktop {
        pub monitors: Vec<(String, Rect, Rect)>,
        pub max_refresh_hz: f64,
        pub contact_dpi: Option<f64>,
        pub current_desktop: Option<u128>,
        pub windows: BTreeMap<isize, SimWindow>,
        pub z_order: Vec<isize>,
        pub foreground: isize,
        pub cursor: (i32, i32),
        /// Simulated low-level-hook button release `(sequence, point)` (see `WindowBackend::last_release`).
        pub release: (u64, (i32, i32)),
        pub keys_down: HashSet<i32>,
        pub config: toml::Value,
        pub holes_filter: Option<Option<String>>,
        pub scenes: Vec<SimSceneSummary>,
        pub overlay_updates: usize,
        pub peeks: Vec<(Rect, isize)>,
        /// Monitor bounds the "Group mode" OSD is shown on, `None` while hidden.
        pub group_badge: Option<Rect>,
        /// #209: destination monitor and direction of the active fling arrow OSD.
        pub fling_arrow: Option<(Rect, (i8, i8))>,
        pub next_id: isize,
        /// Windows' "Animation effects" setting (false = reduced motion).
        pub os_animations: bool,
        /// Windows whose native transition Planor switched off through the per-window path.
        pub transitions_disabled: HashSet<isize>,
        /// Placements sent through `place_async` instead of the synchronous `place` path.
        pub async_places: Vec<(isize, Rect)>,
        /// Planor fell back to switching the native animations off system-wide.
        pub global_animations_disabled: bool,
        /// Batched restore calls received, one entry per restore_window_batch invocation.
        pub restore_batches: Vec<Vec<isize>>,
        /// Every `(hwnd, alpha)` applied through the fake drag-alpha hook.
        pub alpha_applied: Vec<(isize, u8)>,
    }

    impl SimDesktop {
        pub fn new(monitors: Vec<(String, Rect, Rect)>, config: toml::Value) -> Self {
            Self {
                monitors,
                max_refresh_hz: 60.0,
                contact_dpi: Some(96.0),
                current_desktop: Some(1),
                windows: BTreeMap::new(),
                z_order: Vec::new(),
                foreground: 0,
                cursor: (100, 100),
                release: (0, (0, 0)),
                keys_down: HashSet::new(),
                config,
                holes_filter: Some(None),
                scenes: Vec::new(),
                overlay_updates: 0,
                peeks: Vec::new(),
                group_badge: None,
                fling_arrow: None,
                next_id: 100,
                os_animations: true,
                transitions_disabled: HashSet::new(),
                async_places: Vec::new(),
                global_animations_disabled: false,
                restore_batches: Vec::new(),
                alpha_applied: Vec::new(),
            }
        }

        pub fn add_window(&mut self, mut w: SimWindow) -> isize {
            if w.id == 0 {
                w.id = self.next_id;
                self.next_id += 1;
            }
            let id = w.id;
            self.windows.insert(id, w);
            self.z_order.retain(|&x| x != id);
            self.z_order.insert(0, id);
            if self.foreground == 0 {
                self.foreground = id;
            }
            id
        }

        pub fn apply_scene(&mut self, scene: &render::Scene) -> Vec<(isize, Rect)> {
            let park = scene
                .monitors
                .iter()
                .map(|m| m.2.x + m.2.w)
                .max()
                .unwrap_or(0)
                + 1024;
            let mut placements = Vec::new();
            let mut peeks = Vec::new();
            let mut mon_bounds = HashMap::new();
            for (n, _, b) in scene.monitors.iter() {
                mon_bounds.insert(n.as_str(), *b);
            }
            for tile in &scene.tiles {
                let Some(w) = self.windows.get(&tile.id) else {
                    continue;
                };
                if w.cookie != tile.cookie || w.iconic || tile.pinned {
                    continue;
                }
                let Some(&mb) = mon_bounds.get(tile.monitor.as_str()) else {
                    continue;
                };
                let bound = intersect(tile.bound, mb).unwrap_or(mb);
                let clip = if tile.hidden {
                    None
                } else {
                    intersect(tile.rect, bound)
                };
                let proxy = clip != Some(tile.rect) || tile.preview || tile.hidden;
                if let Some(c) = clip
                    && proxy
                    && !tile.fullscreen
                {
                    peeks.push((c, tile.id));
                }
                let target = if proxy {
                    Rect {
                        x: park,
                        ..tile.rect
                    }
                } else {
                    tile.rect
                };
                placements.push((tile.id, target));
            }
            self.peeks = peeks;
            let mut rejected = Vec::new();
            for (id, want) in placements {
                if let Some(w) = self.windows.get_mut(&id) {
                    let mut actual = want;
                    let mut constrained = false;
                    if want.x != park && w.min_enforced_w > actual.w {
                        actual.w = w.min_enforced_w;
                        constrained = true;
                    }
                    if want.x != park && w.min_enforced_h > actual.h {
                        actual.h = w.min_enforced_h;
                        constrained = true;
                    }
                    if want.x != park && w.aspect_w_per_h > 0.0 {
                        let want_ratio = actual.w as f64 / actual.h.max(1) as f64;
                        if want_ratio > w.aspect_w_per_h + 1e-6 {
                            let pinned =
                                ((actual.h as f64 * w.aspect_w_per_h).round() as i32).max(1);
                            if pinned < actual.w {
                                actual.w = pinned;
                                constrained = true;
                            }
                        } else if want_ratio < w.aspect_w_per_h - 1e-6 {
                            let pinned =
                                ((actual.w as f64 / w.aspect_w_per_h).round() as i32).max(1);
                            if pinned < actual.h {
                                actual.h = pinned;
                                constrained = true;
                            }
                        }
                    }
                    if constrained {
                        rejected.push((id, actual));
                    }
                    w.rect = actual;
                }
            }
            self.scenes.push(SimSceneSummary {
                epoch: scene.epoch,
                duration: scene.duration,
                tiles_len: scene.tiles.len(),
                tiles: scene.tiles.iter().map(|t| (t.id, t.rect)).collect(),
                action: scene.action,
                live: scene.live,
                holes: scene.holes.to_vec(),
                cue: scene.cue.clone(),
                drag_border: scene.drag_border,
                drag_opacity: scene.drag_opacity,
                dragged_id: scene.dragged_id,
                reduced_motion: scene.reduced_motion,
                slot_bar: scene.slot_bar,
                shadow_preview: scene.shadow_preview.clone(),
                covered: scene
                    .tiles
                    .iter()
                    .filter(|t| t.cover.is_some())
                    .map(|t| t.id)
                    .collect(),
                tile_colors: scene.tiles.iter().map(|t| (t.id, t.color)).collect(),
                os_frames: scene
                    .tiles
                    .iter()
                    .filter(|t| t.fullscreen)
                    .map(|t| (t.id, t.os_frame))
                    .collect(),
                sprites: scene.sprites.clone(),
            });
            rejected
        }
    }

    fn intersect(a: Rect, b: Rect) -> Option<Rect> {
        let x = a.x.max(b.x);
        let y = a.y.max(b.y);
        let w = (a.x + a.w).min(b.x + b.w) - x;
        let h = (a.y + a.h).min(b.y + b.h) - y;
        (w > 0 && h > 0).then_some(Rect { x, y, w, h })
    }

    #[derive(Clone)]
    pub(crate) struct FakeBackend(pub Arc<Mutex<SimDesktop>>);

    impl FakeBackend {
        pub fn new(desktop: SimDesktop) -> Self {
            Self(Arc::new(Mutex::new(desktop)))
        }
    }

    impl WindowBackend for FakeBackend {
        fn get_recovery_cookie(&self, id: isize) -> usize {
            self.0
                .lock()
                .unwrap()
                .windows
                .get(&id)
                .map(|w| w.cookie)
                .unwrap_or(0)
        }

        fn set_recovery_cookie(&self, id: isize, cookie: usize) -> Result<()> {
            let mut g = self.0.lock().unwrap();
            let Some(w) = g.windows.get_mut(&id) else {
                return Err("missing simulated window".into());
            };
            w.cookie = cookie;
            Ok(())
        }

        fn remove_recovery_cookie(&self, id: isize) {
            if let Some(w) = self.0.lock().unwrap().windows.get_mut(&id) {
                w.cookie = 0;
            }
        }

        fn get_window_pid(&self, id: isize) -> Option<u32> {
            self.0.lock().unwrap().windows.get(&id).map(|w| w.pid)
        }

        fn get_window_placement(&self, id: isize) -> Option<WindowPlacementInfo> {
            let g = self.0.lock().unwrap();
            let w = g.windows.get(&id)?;
            let show = if !w.visible {
                SW_HIDE as u32
            } else if w.iconic {
                SW_SHOWMINIMIZED as u32
            } else if w.zoomed {
                SW_SHOWMAXIMIZED as u32
            } else {
                SW_SHOWNORMAL as u32
            };
            Some(WindowPlacementInfo {
                pid: w.pid,
                flags: 0,
                show,
                min: [0, 0],
                max: [0, 0],
                normal: [
                    w.normal_rect.x,
                    w.normal_rect.y,
                    w.normal_rect.x + w.normal_rect.w,
                    w.normal_rect.y + w.normal_rect.h,
                ],
                rect: [w.rect.x, w.rect.y, w.rect.x + w.rect.w, w.rect.y + w.rect.h],
                topmost: w.topmost,
            })
        }

        fn restore_window_batch(&self, items: &[(isize, &Saved)]) -> Vec<bool> {
            self.0
                .lock()
                .unwrap()
                .restore_batches
                .push(items.iter().map(|(id, _)| *id).collect());
            let mut out = Vec::with_capacity(items.len());
            for (id, s) in items {
                if let Some(alpha) = &s.drag_alpha {
                    self.drag_alpha_restore(*id, alpha);
                }
                out.push(self.restore_window_placement(*id, s));
            }
            out
        }

        fn restore_window_placement(&self, id: isize, s: &Saved) -> bool {
            let mut g = self.0.lock().unwrap();
            if let Some(alpha) = &s.drag_alpha
                && let Some(w) = g.windows.get_mut(&id)
                && !w.hung
                && !w.probe_fails
            {
                w.ex_style = alpha.ex_style;
                w.layered = alpha.layered.clone();
            }
            let Some(w) = g.windows.get_mut(&id) else {
                return false;
            };
            if w.hung {
                return false;
            }
            let [nl, nt, nr, nb] = s.normal;
            w.normal_rect = Rect {
                x: nl,
                y: nt,
                w: nr - nl,
                h: nb - nt,
            };
            let [l, t, r, b] = s.rect;
            w.rect = Rect {
                x: l,
                y: t,
                w: r - l,
                h: b - t,
            };
            // Mirrors restore_placement_only: a hidden window stays hidden and a visible window is never hidden.
            let show = if !w.visible {
                SW_HIDE as u32
            } else if s.show == SW_HIDE as u32 {
                SW_SHOWNORMAL as u32
            } else {
                s.show
            };
            w.iconic = show == SW_SHOWMINIMIZED as u32
                || show == SW_SHOWMINNOACTIVE as u32
                || show == SW_MINIMIZE as u32;
            w.zoomed = show == SW_SHOWMAXIMIZED as u32;
            // Real SetWindowPlacement applies showCmd to visibility: SW_HIDE keeps/hides, anything else shows.
            w.visible = show != SW_HIDE as u32;
            w.topmost = s.topmost;
            !w.region_unconfirmed
        }

        fn monitors(&self) -> Vec<(String, Rect, Rect)> {
            self.0.lock().unwrap().monitors.clone()
        }

        fn current_desktop(&self) -> Option<u128> {
            self.0.lock().unwrap().current_desktop
        }

        fn on_current_desktop(&self, id: isize) -> bool {
            let g = self.0.lock().unwrap();
            let Some(cur) = g.current_desktop else {
                return false;
            };
            g.windows.get(&id).is_some_and(|w| w.desktop == cur)
        }

        fn windows(&self) -> Vec<isize> {
            let g = self.0.lock().unwrap();
            g.z_order
                .iter()
                .copied()
                .filter(|id| g.windows.contains_key(id))
                .collect()
        }

        fn eligible(&self, id: isize, cfg: &toml::Value) -> bool {
            let g = self.0.lock().unwrap();
            let Some(w) = g.windows.get(&id) else {
                return false;
            };
            if !w.visible
                || w.iconic
                || w.owner != 0
                || w.toolwindow
                || w.topmost
                || w.noactivate
                || !w.thickframe
                || w.cloaked
                || w.elevated
                || win32::never_tiled_class(&w.class, false)
            {
                return false;
            }
            if let Some(rules) = cfg.get("rules").and_then(|v| v.as_array()) {
                for rule in rules {
                    let class_ok = rule
                        .get("class")
                        .and_then(|v| v.as_str())
                        .is_none_or(|s| s == "*" || s.eq_ignore_ascii_case(&w.class));
                    let proc_ok = rule
                        .get("process")
                        .and_then(|v| v.as_str())
                        .is_none_or(|s| s.eq_ignore_ascii_case(&w.process));
                    if class_ok && proc_ok {
                        return rule.get("action").and_then(|v| v.as_str()) == Some("tile");
                    }
                }
            }
            true
        }

        fn external(&self, id: isize) -> bool {
            let g = self.0.lock().unwrap();
            let Some(w) = g.windows.get(&id) else {
                return false;
            };
            if !w.visible
                || w.iconic
                || w.owner != 0
                || w.toolwindow
                || w.noactivate
                || w.cloaked
                || w.rect.w < 100
                || w.rect.h < 100
            {
                return false;
            }
            !matches!(
                w.class.as_str(),
                "Shell_TrayWnd"
                    | "Shell_SecondaryTrayWnd"
                    | "Progman"
                    | "WorkerW"
                    | "XamlExplorerHostIslandWindow"
                    | "Windows.UI.Core.CoreWindow"
                    | "TopLevelWindowForOverflowXamlIsland"
            ) && !w.class.starts_with("Planor")
        }

        fn overlay_occluder(&self, id: isize) -> bool {
            if self.external(id) {
                return true;
            }
            let g = self.0.lock().unwrap();
            let Some(w) = g.windows.get(&id) else {
                return false;
            };
            if !w.visible || w.iconic || w.cloaked || w.rect.w < 40 || w.rect.h < 40 {
                return false;
            }
            let fills_monitor = g.monitors.iter().any(|(_, _, b)| {
                w.rect.x <= b.x + 2
                    && w.rect.y <= b.y + 2
                    && w.rect.x + w.rect.w >= b.x + b.w - 2
                    && w.rect.y + w.rect.h >= b.y + b.h - 2
            });
            win32::is_overlay_occluder_class(&w.class)
                || (w.topmost
                    && win32::topmost_overlay_occluder(
                        &w.class,
                        // The real extended style, as `win32::overlay_occluder` reads it, so the click-through
                        // and tooltip exclusions are covered end to end (#108 review L4).
                        WS_EX_TOPMOST | if w.transparent { WS_EX_TRANSPARENT } else { 0 },
                        fills_monitor,
                    ))
        }

        fn class_of(&self, id: isize) -> String {
            self.0
                .lock()
                .unwrap()
                .windows
                .get(&id)
                .map(|w| w.class.clone())
                .unwrap_or_default()
        }

        fn frame(&self, id: isize) -> Option<Rect> {
            self.0.lock().unwrap().windows.get(&id).map(|w| w.rect)
        }

        fn window_rect(&self, id: isize) -> Option<Rect> {
            self.frame(id)
        }

        fn maximum_size(&self, id: isize) -> (i32, i32) {
            let g = self.0.lock().unwrap();
            let Some(w) = g.windows.get(&id) else {
                return (i32::MAX, i32::MAX);
            };
            let cap = |v: i32| if v > 0 { v } else { i32::MAX };
            (cap(w.max_w), cap(w.max_h))
        }

        fn owned_extent(&self, id: isize, _main: Rect) -> (i32, i32) {
            let g = self.0.lock().unwrap();
            g.windows
                .get(&id)
                .map(|w| (w.owned_right.max(0), 0))
                .unwrap_or((0, 0))
        }

        fn minimum(&self, id: isize, horizontal: bool) -> i32 {
            self.0
                .lock()
                .unwrap()
                .windows
                .get(&id)
                .map(|w| if horizontal { w.min_w } else { w.min_h }.max(1))
                .unwrap_or(1)
        }

        fn owner(&self, id: isize) -> isize {
            self.0
                .lock()
                .unwrap()
                .windows
                .get(&id)
                .map(|w| w.owner)
                .unwrap_or(0)
        }

        fn root_owner(&self, id: isize) -> isize {
            let g = self.0.lock().unwrap();
            let mut cur = id;
            for _ in 0..16 {
                let Some(next) = g
                    .windows
                    .get(&cur)
                    .map(|w| w.owner)
                    .filter(|&o| o != 0 && o != cur)
                else {
                    break;
                };
                cur = next;
            }
            cur
        }

        fn foreground(&self) -> isize {
            self.0.lock().unwrap().foreground
        }

        fn is_window(&self, id: isize) -> bool {
            self.0.lock().unwrap().windows.contains_key(&id)
        }

        fn is_visible(&self, id: isize) -> bool {
            self.0
                .lock()
                .unwrap()
                .windows
                .get(&id)
                .is_some_and(|w| w.visible)
        }

        fn is_iconic(&self, id: isize) -> bool {
            self.0
                .lock()
                .unwrap()
                .windows
                .get(&id)
                .is_some_and(|w| w.iconic)
        }

        fn is_cloaked(&self, id: isize) -> bool {
            self.0
                .lock()
                .unwrap()
                .windows
                .get(&id)
                .is_some_and(|w| w.cloaked)
        }

        fn is_zoomed(&self, id: isize) -> bool {
            self.0
                .lock()
                .unwrap()
                .windows
                .get(&id)
                .is_some_and(|w| w.zoomed)
        }

        fn in_movesize(&self, id: isize) -> Option<bool> {
            self.0
                .lock()
                .unwrap()
                .windows
                .get(&id)
                .and_then(|w| w.in_movesize)
        }

        fn has_caption(&self, id: isize) -> bool {
            self.0
                .lock()
                .unwrap()
                .windows
                .get(&id)
                .is_some_and(|w| w.caption)
        }

        fn window_at_point(&self, x: i32, y: i32) -> isize {
            let g = self.0.lock().unwrap();
            for &id in &g.z_order {
                if let Some(w) = g.windows.get(&id)
                    && w.visible
                    && !w.iconic
                    && x >= w.rect.x
                    && x < w.rect.x + w.rect.w
                    && y >= w.rect.y
                    && y < w.rect.y + w.rect.h
                {
                    return id;
                }
            }
            0
        }

        fn activate(&self, id: isize) {
            let mut g = self.0.lock().unwrap();
            if let Some(topmost) = g.windows.get(&id).map(|w| w.topmost) {
                g.foreground = id;
                g.z_order.retain(|&x| x != id);
                // As in Windows: activating a normal window raises it to the top of the normal band,
                // still below every WS_EX_TOPMOST window (#106).
                let at = if topmost {
                    0
                } else {
                    g.z_order
                        .iter()
                        .position(|x| !g.windows.get(x).is_some_and(|w| w.topmost))
                        .unwrap_or(g.z_order.len())
                };
                g.z_order.insert(at, id);
            }
        }

        fn place(&self, items: &[(isize, Rect)]) -> Result<()> {
            let mut g = self.0.lock().unwrap();
            let mut first_err: Option<std::io::Error> = None;
            for &(id, r) in items {
                if let Some(w) = g.windows.get_mut(&id) {
                    if let Some(code) = w.refuse_move_code {
                        first_err.get_or_insert_with(|| std::io::Error::from_raw_os_error(code));
                        continue;
                    }
                    w.rect = r;
                }
            }
            match first_err {
                Some(e) => Err(e.into()),
                None => Ok(()),
            }
        }

        fn place_async(&self, items: &[(isize, Rect)]) -> Result<()> {
            self.0.lock().unwrap().async_places.extend_from_slice(items);
            self.place(items)
        }

        fn show_no_activate(&self, id: isize) {
            if let Some(w) = self.0.lock().unwrap().windows.get_mut(&id) {
                w.iconic = false;
                w.visible = true;
            }
        }

        fn minimize_no_activate(&self, id: isize) {
            if let Some(w) = self.0.lock().unwrap().windows.get_mut(&id) {
                w.iconic = true;
            }
        }

        fn restore_window(&self, id: isize) {
            if let Some(w) = self.0.lock().unwrap().windows.get_mut(&id) {
                w.iconic = false;
                w.zoomed = false;
            }
        }

        fn is_hung(&self, id: isize) -> bool {
            self.0
                .lock()
                .unwrap()
                .windows
                .get(&id)
                .is_some_and(|w| w.hung)
        }

        fn isolated_instance(&self) -> bool {
            false
        }

        fn raise_no_activate(&self, id: isize) {
            let mut g = self.0.lock().unwrap();
            if g.windows.contains_key(&id) {
                let topmost = g.windows[&id].topmost;
                g.z_order.retain(|&x| x != id);
                let at = if topmost {
                    0
                } else {
                    g.z_order
                        .iter()
                        .position(|x| !g.windows.get(x).is_some_and(|w| w.topmost))
                        .unwrap_or(g.z_order.len())
                };
                g.z_order.insert(at, id);
            }
        }

        fn set_topmost(&self, id: isize, topmost: bool) {
            if let Some(w) = self.0.lock().unwrap().windows.get_mut(&id) {
                w.topmost = topmost;
            }
        }

        fn move_window_async(&self, id: isize, x: i32, y: i32) {
            if let Some(w) = self.0.lock().unwrap().windows.get_mut(&id) {
                w.rect.x = x;
                w.rect.y = y;
            }
        }

        fn process_name(&self, id: isize) -> String {
            self.0
                .lock()
                .unwrap()
                .windows
                .get(&id)
                .map(|w| w.process.to_ascii_lowercase())
                .unwrap_or_default()
        }

        fn window_is_elevated(&self, id: isize) -> Option<bool> {
            self.0.lock().unwrap().windows.get(&id).map(|w| w.elevated)
        }

        fn drag_alpha_capture(&self, id: isize) -> Option<crate::alpha::DragAlphaSaved> {
            let g = self.0.lock().unwrap();
            let w = g.windows.get(&id)?;
            const LWA_ALPHA: u32 = 0x2;
            const LWA_COLORKEY: u32 = 0x1;
            const WS_EX_LAYERED: u32 = 0x0008_0000;
            if w.ex_style & WS_EX_LAYERED != 0 {
                let layered = w.layered.clone()?;
                if layered.flags & LWA_COLORKEY != 0
                    || layered.flags & LWA_ALPHA == 0
                    || layered.flags & !(LWA_ALPHA | LWA_COLORKEY) != 0
                {
                    return None;
                }
                return Some(crate::alpha::DragAlphaSaved {
                    pid: w.pid,
                    ex_style: w.ex_style,
                    layered: Some(layered),
                });
            }
            if w.layered.is_some() {
                return None;
            }
            Some(crate::alpha::DragAlphaSaved {
                pid: w.pid,
                ex_style: w.ex_style,
                layered: None,
            })
        }

        fn drag_alpha_apply(
            &self,
            id: isize,
            _saved: &crate::alpha::DragAlphaSaved,
            alpha: u8,
        ) -> bool {
            let mut g = self.0.lock().unwrap();
            let Some(w) = g.windows.get_mut(&id) else {
                return false;
            };
            if w.hung || w.probe_fails {
                return false;
            }
            const LWA_ALPHA: u32 = 0x2;
            const WS_EX_LAYERED: u32 = 0x0008_0000;
            w.ex_style |= WS_EX_LAYERED;
            w.layered = Some(crate::alpha::LayeredAttributes {
                flags: LWA_ALPHA,
                color_key: 0,
                alpha,
            });
            g.alpha_applied.push((id, alpha));
            true
        }

        fn drag_alpha_restore(&self, id: isize, saved: &crate::alpha::DragAlphaSaved) {
            let mut g = self.0.lock().unwrap();
            if let Some(w) = g.windows.get_mut(&id)
                && !w.hung
                && !w.probe_fails
            {
                w.ex_style = saved.ex_style;
                w.layered = saved.layered.clone();
            }
        }

        fn drag_alpha_restored(&self, id: isize, saved: &crate::alpha::DragAlphaSaved) -> bool {
            let g = self.0.lock().unwrap();
            let Some(w) = g.windows.get(&id) else {
                return true;
            };
            if saved.pid != 0 && w.pid != saved.pid {
                return true;
            }
            w.ex_style == saved.ex_style && w.layered == saved.layered
        }

        fn os_animations_enabled(&self) -> bool {
            self.0.lock().unwrap().os_animations
        }

        fn set_transitions_disabled(&self, id: isize, disabled: bool) -> bool {
            let mut g = self.0.lock().unwrap();
            let Some(w) = g.windows.get(&id) else {
                return false;
            };
            // An elevated window refuses a per-window switch from a normal-integrity process.
            if w.elevated {
                return false;
            }
            if disabled {
                g.transitions_disabled.insert(id);
            } else {
                g.transitions_disabled.remove(&id);
            }
            true
        }

        fn restore_native_animations_globally(&self) {
            let mut g = self.0.lock().unwrap();
            if g.global_animations_disabled {
                g.global_animations_disabled = false;
                g.os_animations = true;
            }
        }

        fn disable_native_animations_globally(&self) {
            let mut g = self.0.lock().unwrap();
            g.global_animations_disabled = true;
            // The real fallback switches the client-area animation setting off, which is the very setting that
            // reads as "Windows animations off" (reduced motion): the fake behaves the same.
            g.os_animations = false;
        }

        fn last_release(&self) -> (u64, (i32, i32)) {
            self.0.lock().unwrap().release
        }

        fn cursor_pos(&self) -> (i32, i32) {
            self.0.lock().unwrap().cursor
        }

        fn set_cursor_pos(&self, x: i32, y: i32) {
            self.0.lock().unwrap().cursor = (x, y);
        }

        fn key_down(&self, vk: i32) -> bool {
            self.0.lock().unwrap().keys_down.contains(&vk)
        }

        fn load_config(&self) -> Result<toml::Value> {
            Ok(self.0.lock().unwrap().config.clone())
        }

        fn holes_class_filter(&self) -> Option<Option<String>> {
            self.0.lock().unwrap().holes_filter.clone()
        }

        fn frames_log_dir(&self) -> Option<std::path::PathBuf> {
            None
        }

        fn max_refresh_hz(&self) -> f64 {
            self.0.lock().unwrap().max_refresh_hz
        }

        fn set_group_badge(&self, monitor: Option<Rect>) {
            self.0.lock().unwrap().group_badge = monitor;
        }

        fn flash_fling(&self, monitor: Option<Rect>, dir: (i8, i8)) {
            self.0.lock().unwrap().fling_arrow = monitor.map(|m| (m, dir));
        }

        fn contact_dpi(&self) -> Option<f64> {
            self.0.lock().unwrap().contact_dpi
        }
    }
}
