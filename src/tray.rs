//! Notification-area icon owned by the daemon: Pause/Resume, Configure, Exit. Lives on its own thread with a
//! hidden window and drives the daemon through the same named pipe the command line uses, so it never touches
//! the engine and never blocks tiling.
use crate::{Command, Result, client, pipe_name, wide};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        Shell::{
            NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
            Shell_NotifyIconW,
        },
        WindowsAndMessaging::*,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayAction {
    TogglePause,
    Configure,
    ToggleDiag(&'static str),
    SetFlaggerLevel(&'static str),
    ExportDb,
    ImportDb,
    Exit,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MenuItem {
    pub id: u32,
    pub label: &'static str,
    /// `None` with an empty label is a separator.
    pub action: Option<TrayAction>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiagMenuItem {
    pub id: u32,
    pub label: &'static str,
    pub checked: bool,
    /// `None` is a separator.
    pub action: Option<TrayAction>,
}

/// The menu for the current state: Pause (or Resume), Configure, a separator, Exit.
pub fn menu_model(paused: bool) -> Vec<MenuItem> {
    vec![
        MenuItem {
            id: 1001,
            label: if paused { "Resume" } else { "Pause" },
            action: Some(TrayAction::TogglePause),
        },
        MenuItem {
            id: 1002,
            label: "Configure...",
            action: Some(TrayAction::Configure),
        },
        MenuItem {
            id: 1000,
            label: "",
            action: None,
        },
        MenuItem {
            id: 1003,
            label: "Exit",
            action: Some(TrayAction::Exit),
        },
    ]
}

/// Submenu items under `Diagnostics`: quick on/off switches for every debugging tool, continuous
/// 1m-pre/1m-post Win+W tracing, plus Export/Import of the portable SQLite database.
pub fn diagnostics_menu_model(d: &crate::db::DiagnosticsConfig) -> Vec<DiagMenuItem> {
    let master_warning = !d.enabled && d.video_recorder_enabled;
    let video_active = d.enabled && d.video_recorder_enabled;
    vec![
        DiagMenuItem {
            id: 1101,
            label: if master_warning {
                "Diagnostics Enabled (Master) — resumes desktop video recording"
            } else {
                "Diagnostics Enabled (Master)"
            },
            checked: d.enabled,
            action: Some(TrayAction::ToggleDiag("enabled")),
        },
        DiagMenuItem {
            id: 1102,
            label: "Continuous Traces (1m pre / 1m post Win+W)",
            checked: d.continuous_traces,
            action: Some(TrayAction::ToggleDiag("continuous_traces")),
        },
        DiagMenuItem {
            id: 1100,
            label: "",
            checked: false,
            action: None,
        },
        DiagMenuItem {
            id: 1103,
            label: if video_active {
                "Embedded Video Recorder — recording screen to planor.db (private)"
            } else {
                "Embedded Video Recorder (records screen into planor.db)"
            },
            checked: d.video_recorder_enabled,
            action: Some(TrayAction::ToggleDiag("video_recorder_enabled")),
        },
        DiagMenuItem {
            id: 1104,
            label: "Traces & Logs",
            checked: d.traces_enabled,
            action: Some(TrayAction::ToggleDiag("traces_enabled")),
        },
        DiagMenuItem {
            id: 1105,
            label: "Profiler Spans & Counters",
            checked: d.spans_enabled,
            action: Some(TrayAction::ToggleDiag("spans_enabled")),
        },
        DiagMenuItem {
            id: 1106,
            label: "Overlay Render Frames",
            checked: d.render_frames_enabled,
            action: Some(TrayAction::ToggleDiag("render_frames_enabled")),
        },
        DiagMenuItem {
            id: 1107,
            label: "Freeze Watchdog",
            checked: d.watchdog_enabled,
            action: Some(TrayAction::ToggleDiag("watchdog_enabled")),
        },
        DiagMenuItem {
            id: 1108,
            label: "Win+W Diagnostic Notes",
            checked: d.win_w_enabled,
            action: Some(TrayAction::ToggleDiag("win_w_enabled")),
        },
        DiagMenuItem {
            id: 1109,
            label: "",
            checked: false,
            action: None,
        },
        DiagMenuItem {
            id: 1110,
            label: "Export Database...",
            checked: false,
            action: Some(TrayAction::ExportDb),
        },
        DiagMenuItem {
            id: 1111,
            label: "Import Database...",
            checked: false,
            action: Some(TrayAction::ImportDb),
        },
    ]
}

/// Submenu items under `Diagnostics -> Auto-Flagger Effort`: selectable CPU effort tiers.
pub fn flagger_menu_model(d: &crate::db::DiagnosticsConfig) -> Vec<DiagMenuItem> {
    let cur = crate::db::FlaggerLevel::from_str_lossy(&d.auto_flagger_level);
    vec![
        DiagMenuItem {
            id: 1201,
            label: "Off (0% CPU)",
            checked: cur == crate::db::FlaggerLevel::Off,
            action: Some(TrayAction::SetFlaggerLevel("off")),
        },
        DiagMenuItem {
            id: 1202,
            label: "Light (geometry & rules, ~0% CPU)",
            checked: cur == crate::db::FlaggerLevel::Light,
            action: Some(TrayAction::SetFlaggerLevel("light")),
        },
        DiagMenuItem {
            id: 1203,
            label: "Standard (+ OS rects & border-clip, <0.3% CPU)",
            checked: cur == crate::db::FlaggerLevel::Standard,
            action: Some(TrayAction::SetFlaggerLevel("standard")),
        },
        DiagMenuItem {
            id: 1204,
            label: "Deep (+ pixel scan ~4 Hz, ~1-2% CPU)",
            checked: cur == crate::db::FlaggerLevel::Deep,
            action: Some(TrayAction::SetFlaggerLevel("deep")),
        },
        DiagMenuItem {
            id: 1205,
            label: "Full (+ every frame & auto-pin, ~2-5% CPU)",
            checked: cur == crate::db::FlaggerLevel::Full,
            action: Some(TrayAction::SetFlaggerLevel("full")),
        },
        DiagMenuItem {
            id: 1200,
            label: "",
            checked: false,
            action: None,
        },
        DiagMenuItem {
            id: 1206,
            label: "Auto-Pin Incidents on Error Flag",
            checked: d.auto_flagger_pin_incidents || cur == crate::db::FlaggerLevel::Full,
            action: Some(TrayAction::ToggleDiag("auto_flagger_pin_incidents")),
        },
    ]
}

/// Native Windows Save-File dialog for exporting `planor.db`.
pub fn pick_export_db_path(owner: HWND) -> Option<std::path::PathBuf> {
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetSaveFileNameW, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    let mut buf = [0u16; 1024];
    for (slot, ch) in buf.iter_mut().zip("planor-export.db".encode_utf16()) {
        *slot = ch;
    }
    let filter: Vec<u16> = "SQLite Database (*.db)\0*.db\0All Files (*.*)\0*.*\0\0"
        .encode_utf16()
        .collect();
    let title = wide("Export Planor Database");
    let def_ext = wide("db");
    unsafe {
        let mut ofn: OPENFILENAMEW = std::mem::zeroed();
        ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        ofn.hwndOwner = owner;
        ofn.lpstrFilter = filter.as_ptr();
        ofn.lpstrFile = buf.as_mut_ptr();
        ofn.nMaxFile = buf.len() as u32;
        ofn.lpstrTitle = title.as_ptr();
        ofn.lpstrDefExt = def_ext.as_ptr();
        ofn.Flags = OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST;
        if GetSaveFileNameW(&mut ofn) != 0 {
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            return Some(std::path::PathBuf::from(String::from_utf16_lossy(
                &buf[..end],
            )));
        }
    }
    None
}

/// Native Windows Open-File dialog for importing a `.db` file to replace `planor.db`.
pub fn pick_import_db_path(owner: HWND) -> Option<std::path::PathBuf> {
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    let mut buf = [0u16; 1024];
    let filter: Vec<u16> = "SQLite Database (*.db)\0*.db\0All Files (*.*)\0*.*\0\0"
        .encode_utf16()
        .collect();
    let title = wide("Import Planor Database (replaces current DB)");
    unsafe {
        let mut ofn: OPENFILENAMEW = std::mem::zeroed();
        ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        ofn.hwndOwner = owner;
        ofn.lpstrFilter = filter.as_ptr();
        ofn.lpstrFile = buf.as_mut_ptr();
        ofn.nMaxFile = buf.len() as u32;
        ofn.lpstrTitle = title.as_ptr();
        ofn.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST;
        if GetOpenFileNameW(&mut ofn) != 0 {
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            return Some(std::path::PathBuf::from(String::from_utf16_lossy(
                &buf[..end],
            )));
        }
    }
    None
}

pub fn tooltip(paused: bool) -> String {
    if paused {
        "Planor (paused)".into()
    } else {
        "Planor".into()
    }
}
/// `paused` out of `planor state --json`; anything unreadable counts as running.
pub fn paused_from_state_json(json: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(json)
        .ok()
        .and_then(|v| v["paused"].as_bool())
        .unwrap_or(false)
}
/// Test daemons run beside the real one and must not grow a second icon.
pub fn should_start(test_mode: bool) -> bool {
    !test_mode
}

fn query_paused() -> bool {
    client(&pipe_name(), &Command::State { json: true })
        .map(|s| paused_from_state_json(&s))
        .unwrap_or(false)
}
pub fn run_action(action: TrayAction) -> Result<()> {
    match action {
        TrayAction::TogglePause => {
            let cmd = if query_paused() {
                Command::Resume
            } else {
                Command::Pause
            };
            client(&pipe_name(), &cmd).map(|_| ())
        }
        TrayAction::Configure => {
            use std::os::windows::process::CommandExt;
            std::process::Command::new(std::env::current_exe()?)
                .arg("settings")
                .creation_flags(0x0800_0000)
                .spawn()?;
            Ok(())
        }
        TrayAction::ToggleDiag(key) => {
            let cur = crate::db::current_diag();
            let next = match key {
                "enabled" => !cur.enabled,
                "continuous_traces" => !cur.continuous_traces,
                "video_recorder_enabled" => !cur.video_recorder_enabled,
                "traces_enabled" => !cur.traces_enabled,
                "spans_enabled" => !cur.spans_enabled,
                "render_frames_enabled" => !cur.render_frames_enabled,
                "watchdog_enabled" => !cur.watchdog_enabled,
                "win_w_enabled" => !cur.win_w_enabled,
                "auto_flagger_pin_incidents" => !cur.auto_flagger_pin_incidents,
                _ => return Ok(()),
            };
            let path = crate::db::resolve_db_path()?;
            crate::db::set_setting(&path, "diagnostics", key, &toml::Value::Boolean(next))?;
            let _ = client(&pipe_name(), &Command::Reload);
            Ok(())
        }
        TrayAction::SetFlaggerLevel(level) => {
            let path = crate::db::resolve_db_path()?;
            crate::db::set_setting(
                &path,
                "diagnostics",
                "auto_flagger_level",
                &toml::Value::String(level.to_string()),
            )?;
            let _ = client(&pipe_name(), &Command::Reload);
            Ok(())
        }
        TrayAction::ExportDb => {
            std::thread::spawn(|| {
                if let Some(dest) = pick_export_db_path(std::ptr::null_mut()) {
                    let cmd = Command::Db {
                        action: crate::DbAction::Export { dest },
                    };
                    if let Err(e) = client(&pipe_name(), &cmd) {
                        crate::diag::trace(format!("tray: export db failed: {e}"));
                    }
                }
            });
            Ok(())
        }
        TrayAction::ImportDb => {
            std::thread::spawn(|| {
                if let Some(src) = pick_import_db_path(std::ptr::null_mut()) {
                    let cmd = Command::Db {
                        action: crate::DbAction::Import { src },
                    };
                    if let Err(e) = client(&pipe_name(), &cmd) {
                        crate::diag::trace(format!("tray: import db failed: {e}"));
                    }
                }
            });
            Ok(())
        }
        TrayAction::Exit => client(&pipe_name(), &Command::Stop).map(|_| ()),
    }
}

const WM_TRAY: u32 = WM_APP + 1;
const ICON_ID: u32 = 1;
static PAUSED: AtomicBool = AtomicBool::new(false);
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

fn icon_data(hwnd: HWND) -> NOTIFYICONDATAW {
    let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = hwnd;
    data.uID = ICON_ID;
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    data.uCallbackMessage = WM_TRAY;
    data.hIcon = crate::theme::app_icon(unsafe { GetSystemMetrics(SM_CXSMICON) });
    for (slot, c) in data.szTip.iter_mut().zip(
        tooltip(PAUSED.load(Ordering::Relaxed))
            .encode_utf16()
            .take(127),
    ) {
        *slot = c;
    }
    data
}
fn add_icon(hwnd: HWND) {
    let data = icon_data(hwnd);
    if unsafe { Shell_NotifyIconW(NIM_ADD, &data) } == 0 {
        crate::diag::trace("tray: Shell_NotifyIcon add failed");
    }
}
fn update_tooltip(hwnd: HWND, paused: bool) {
    PAUSED.store(paused, Ordering::Relaxed);
    let data = icon_data(hwnd);
    unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
}
fn remove_icon(hwnd: HWND) {
    let data = icon_data(hwnd);
    unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
}

fn show_menu(hwnd: HWND) {
    let paused = query_paused();
    update_tooltip(hwnd, paused);
    let model = menu_model(paused);
    let cur_diag = crate::db::current_diag();
    let diag_model = diagnostics_menu_model(&cur_diag);
    let flagger_model = flagger_menu_model(&cur_diag);
    unsafe {
        let menu = CreatePopupMenu();
        let diag_sub = CreatePopupMenu();
        let flagger_sub = CreatePopupMenu();
        for item in &flagger_model {
            if item.action.is_none() {
                AppendMenuW(flagger_sub, MF_SEPARATOR, 0, std::ptr::null());
            } else {
                let flags = MF_STRING
                    | if item.checked {
                        MF_CHECKED
                    } else {
                        MF_UNCHECKED
                    };
                AppendMenuW(
                    flagger_sub,
                    flags,
                    item.id as usize,
                    wide(item.label).as_ptr(),
                );
            }
        }
        for item in &diag_model {
            if item.id == 1109 {
                AppendMenuW(
                    diag_sub,
                    MF_POPUP,
                    flagger_sub as usize,
                    wide("Auto-Flagger Effort").as_ptr(),
                );
                AppendMenuW(diag_sub, MF_SEPARATOR, 0, std::ptr::null());
            } else if item.action.is_none() {
                AppendMenuW(diag_sub, MF_SEPARATOR, 0, std::ptr::null());
            } else {
                let flags = MF_STRING
                    | if item.checked {
                        MF_CHECKED
                    } else {
                        MF_UNCHECKED
                    };
                AppendMenuW(diag_sub, flags, item.id as usize, wide(item.label).as_ptr());
            }
        }
        for item in &model {
            if item.action.is_none() {
                // Insert the Diagnostics submenu right above the separator before Exit.
                AppendMenuW(
                    menu,
                    MF_POPUP,
                    diag_sub as usize,
                    wide("Diagnostics").as_ptr(),
                );
                AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            } else {
                AppendMenuW(menu, MF_STRING, item.id as usize, wide(item.label).as_ptr());
            }
        }
        let mut at = POINT { x: 0, y: 0 };
        GetCursorPos(&mut at);
        SetForegroundWindow(hwnd); // otherwise the menu does not close when clicking elsewhere
        let picked = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
            at.x,
            at.y,
            0,
            hwnd,
            std::ptr::null(),
        );
        DestroyMenu(menu);
        PostMessageW(hwnd, WM_NULL, 0, 0);
        let action = model
            .iter()
            .find(|i| i.id == picked as u32)
            .and_then(|i| i.action)
            .or_else(|| {
                diag_model
                    .iter()
                    .find(|i| i.id == picked as u32)
                    .and_then(|i| i.action)
            })
            .or_else(|| {
                flagger_model
                    .iter()
                    .find(|i| i.id == picked as u32)
                    .and_then(|i| i.action)
            });
        if let Some(action) = action {
            act(hwnd, action);
        }
    }
}
fn act(hwnd: HWND, action: TrayAction) {
    if action == TrayAction::Exit {
        remove_icon(hwnd); // an icon left behind lingers until the mouse passes over it
    }
    if let Err(e) = run_action(action) {
        crate::diag::trace(format!("tray: {action:?} failed: {e}"));
    }
    if action == TrayAction::TogglePause {
        update_tooltip(hwnd, query_paused());
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_TRAY => match lp as u32 {
                WM_LBUTTONUP | WM_RBUTTONUP => show_menu(hwnd),
                WM_LBUTTONDBLCLK => act(hwnd, TrayAction::Configure),
                _ => (),
            },
            WM_DESTROY => {
                remove_icon(hwnd);
                PostQuitMessage(0);
            }
            m if m != 0 && m == TASKBAR_CREATED.load(Ordering::Relaxed) => add_icon(hwnd), // Explorer restarted
            _ => return DefWindowProcW(hwnd, msg, wp, lp),
        }
        0
    }
}

fn run() {
    crate::perf::register_thread("tray");
    crate::theme::enable_app_dark_mode();
    unsafe {
        TASKBAR_CREATED.store(
            RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
            Ordering::Relaxed,
        );
        let instance = GetModuleHandleW(std::ptr::null());
        let class = wide("PlanorTray");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class.as_ptr(),
            wide("Planor").as_ptr(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            crate::diag::trace("tray: cannot create the window");
            return;
        }
        add_icon(hwnd);
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Start the tray icon on its own thread (not in test mode).
pub fn spawn() {
    if should_start(crate::test_mode()) {
        std::thread::spawn(run);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_model_toggles_pause_label() {
        assert_eq!(menu_model(false)[0].label, "Pause");
        assert_eq!(menu_model(true)[0].label, "Resume");
        assert_eq!(menu_model(true)[0].action, Some(TrayAction::TogglePause));
    }

    #[test]
    fn menu_model_has_configure_and_exit_last() {
        let m = menu_model(false);
        let labels: Vec<_> = m.iter().map(|i| i.label).collect();
        assert_eq!(
            labels,
            ["Pause", "Configure...", "", "Exit"],
            "separator before Exit"
        );
        assert_eq!(m.last().unwrap().action, Some(TrayAction::Exit));
        assert_eq!(m[1].action, Some(TrayAction::Configure));
        let mut ids: Vec<_> = m.iter().map(|i| i.id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), m.len(), "menu ids are unique");
    }

    #[test]
    fn tooltip_reflects_pause() {
        assert_eq!(tooltip(false), "Planor");
        assert_eq!(tooltip(true), "Planor (paused)");
    }

    #[test]
    fn paused_from_state_json_reads_the_flag() {
        assert!(paused_from_state_json(r#"{"paused":true,"locked":false}"#));
        assert!(!paused_from_state_json(r#"{"paused":false}"#));
        assert!(!paused_from_state_json("not json"));
        assert!(!paused_from_state_json("{}"));
    }

    #[test]
    fn diagnostics_menu_warns_about_desktop_video_without_a_dialog() {
        let mut d = crate::db::DiagnosticsConfig::default();
        d.enabled = false;
        d.video_recorder_enabled = true;
        let menu = diagnostics_menu_model(&d);
        assert!(
            menu[0].label.contains("resumes desktop video recording"),
            "master restore warns about the saved video preference: {}",
            menu[0].label
        );
        assert!(menu[3].label.contains("records screen"));
        d.enabled = true;
        let menu = diagnostics_menu_model(&d);
        assert_eq!(menu[0].label, "Diagnostics Enabled (Master)");
        assert!(
            menu[3].label.contains("recording screen"),
            "active recording is stated plainly: {}",
            menu[3].label
        );
        d.video_recorder_enabled = false;
        let menu = diagnostics_menu_model(&d);
        assert!(menu[3].label.contains("records screen"));
    }

    #[test]
    fn spawn_skipped_in_test_mode() {
        assert!(!should_start(true));
        assert!(should_start(false));
    }
}
