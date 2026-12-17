//! `planor settings`: the native settings window. Pages are generated from `settings_model::Model`, so a new
//! key in `planor.example.toml` shows up without UI work. Every change is validated, saved after a short
//! quiet period (so typing is not a write per keystroke) and the running daemon is told to reload.
use crate::{
    Result,
    settings_model::{Entry, Model, display_value, label_for},
    settings_view::{
        BrowserState, ReloadState, SavePhase, ViewMode, default_column, diagnostics_video_banner,
        input_text, is_narrow_logical_width, logical_width, model_bool_opt, results_summary,
        save_status, saved_column, video_warning_for_change,
    },
};
use std::time::{Duration, Instant};

/// Which control edits a setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Check,
    Number {
        float: bool,
    },
    Choice(&'static [&'static str]),
    Color,
    Hotkey,
    Text,
    /// A comma-separated list (`exclude_apps`): edited as text.
    List,
}
pub fn control_for(entry: &Entry) -> Control {
    match &entry.default {
        toml::Value::Boolean(_) => Control::Check,
        toml::Value::Integer(_) => Control::Number { float: false },
        toml::Value::Float(_) => Control::Number { float: true },
        _ => match crate::choices(&entry.key) {
            Some(c) => Control::Choice(c),
            None if entry.key.ends_with("_color") => Control::Color,
            None if entry.section == "hotkeys" => Control::Hotkey,
            None if entry.key.ends_with("_apps") => Control::List,
            None => Control::Text,
        },
    }
}

/// Coalesces a burst of edits into one save, `quiet` after the last of them.
pub struct SaveScheduler(crate::config_watch::Debounce);
impl SaveScheduler {
    pub fn new(quiet: Duration) -> Self {
        Self(crate::config_watch::Debounce::new(quiet))
    }
    pub fn touch(&mut self, now: Instant) {
        self.0.event(now)
    }
    pub fn take_due(&mut self, now: Instant) -> bool {
        self.0.due(now)
    }
    pub fn pending(&self) -> bool {
        self.0.pending()
    }
}

const SYNTAX_ERROR: &str = "planor.toml has a syntax error. Fix it in a text editor; the settings window will not overwrite it.";

/// Get the model ready for an edit: refuse a file that does not parse, and start from what is on disk
/// (when nothing of ours is waiting to be saved) so a hand edit made while the window was open survives.
fn prepare(model: &mut Model) -> std::result::Result<(), String> {
    if Model::load_error(&model.path).is_some() {
        return Err(SYNTAX_ERROR.into());
    }
    if !model.dirty && model.path.exists() {
        model.reload_from_disk().map_err(|e| e.to_string())?;
    }
    Ok(())
}
/// Set setting `i` to `v` (validated like the daemon does, and hotkeys must be ones it can bind).
pub fn apply_change(
    model: &mut Model,
    i: usize,
    v: toml::Value,
) -> std::result::Result<(), String> {
    if model.entries[i].section == "hotkeys"
        && let Some(s) = v.as_str()
        && !crate::settings_model::hotkey_valid(s)
    {
        return Err(
            "not a hotkey Planor can bind; press a key combination such as Alt+Left".into(),
        );
    }
    prepare(model)?;
    model.set(i, v)
}
/// Replace the `[[rules]]` rows.
pub fn apply_rules(
    model: &mut Model,
    rules: &[crate::settings_model::Rule],
) -> std::result::Result<(), String> {
    prepare(model)?;
    model.set_rules(rules)
}

/// The text for a captured key chord, in the style of `planor.example.toml` ("Ctrl+Alt+Shift+Backspace").
/// `None` for a key Planor cannot bind, or a chord with no modifier (a bare key would hijack typing).
pub fn hotkey_text(ctrl: bool, alt: bool, shift: bool, win: bool, vk: u32) -> Option<String> {
    let key = match vk {
        0x25 => "Left".to_string(),
        0x26 => "Up".to_string(),
        0x27 => "Right".to_string(),
        0x28 => "Down".to_string(),
        0x08 => "Backspace".to_string(),
        0xDB => "[".to_string(),
        0xDD => "]".to_string(),
        0x30..=0x39 | 0x41..=0x5A => char::from_u32(vk)?.to_string(),
        _ => return None,
    };
    if !(ctrl || alt || shift || win) {
        return None;
    }
    let mut parts = vec![];
    for (on, name) in [(ctrl, "Ctrl"), (alt, "Alt"), (shift, "Shift"), (win, "Win")] {
        if on {
            parts.push(name.to_string());
        }
    }
    parts.push(key);
    Some(parts.join("+"))
}

/// What the Install page needs to know about this machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InstallView {
    /// `%LOCALAPPDATA%\Planor\planor.exe` exists.
    pub installed: bool,
    /// This process is that installed copy.
    pub running_installed: bool,
    /// The Run-key entry points at the installed copy.
    pub autostart: bool,
}
pub fn install_view() -> InstallView {
    InstallView {
        installed: crate::install::installed_exe()
            .map(|p| p.exists())
            .unwrap_or(false),
        running_installed: crate::install::running_is_installed(),
        autostart: crate::install::autostart_enabled(),
    }
}
/// Which Install-page buttons are usable, and what they say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ButtonStates {
    pub install_label: &'static str,
    pub install_enabled: bool,
    pub uninstall_enabled: bool,
    pub autostart_enabled: bool,
    /// Why autostart is unavailable (empty when it is available).
    pub note: &'static str,
}
pub fn button_states(v: &InstallView) -> ButtonStates {
    ButtonStates {
        install_label: if v.running_installed {
            "Installed"
        } else if v.installed {
            "Reinstall"
        } else {
            "Install"
        },
        install_enabled: !v.running_installed,
        uninstall_enabled: v.installed,
        autostart_enabled: v.running_installed,
        note: match (v.installed, v.running_installed) {
            (_, true) => "",
            (true, false) => "Open Settings from the installed Planor's tray icon to change this.",
            (false, false) => "Install Planor to enable autostart.",
        },
    }
}

/// Write the file unless it is currently invalid. When the write cannot happen the unsaved edit is dropped (the
/// caller shows why), so a later save starts from what is really on disk instead of overwriting hand edits.
pub fn save_guarded(model: &mut Model) -> std::result::Result<(), String> {
    let saved = if Model::load_error(&model.path).is_some() {
        Err(SYNTAX_ERROR.to_string())
    } else {
        model.save().map_err(|e| e.to_string())
    };
    if saved.is_err() {
        model.dirty = false;
    }
    saved
}
/// The window may not close while an install or uninstall is running: that work lives in this process.
pub fn close_allowed(job_running: bool) -> bool {
    !job_running
}

// ---- Win32 window ----------------------------------------------------------------------------------------
//
// Look: Windows 11 Settings. A navigation pane on the left (icon, label, accent pill on the selected item) and,
// on the right, the section title and one rounded card per setting: title and grey description on the left, the
// control on the right (switch, rounded field, drop-down). Shapes are anti-aliased with GDI+; text is GDI.

use crate::{Command, client, pipe_name, theme, wide};
use std::result::Result::Ok; // GdiPlus exports a constant named `Ok`
use std::{
    path::Path,
    sync::atomic::{AtomicPtr, Ordering},
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{Gdi::*, GdiPlus::*},
    System::{LibraryLoader::GetModuleHandleW, Threading::CreateMutexW},
    UI::{
        Controls::{
            Dialogs::{CC_FULLOPEN, CC_RGBINIT, CHOOSECOLORW, ChooseColorW},
            *,
        },
        HiDpi::*,
        Input::KeyboardAndMouse::{
            EnableWindow, GetFocus, GetKeyState, SetFocus, TME_LEAVE, TRACKMOUSEEVENT,
            TrackMouseEvent, VK_CONTROL, VK_DOWN, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT, VK_UP,
        },
        Shell::{DefSubclassProc, SetWindowSubclass},
        WindowsAndMessaging::*,
    },
};

const BANNER_ID: usize = 101;
const SEARCH_ID: usize = 150;
const MENU_ID: usize = 151;
const RESULTS_ID: usize = 152;
const FILTER_ALL_ID: usize = 153;
const FILTER_ND_ID: usize = 154;
const EDITOR_BASE: usize = 20_000;
const EDITOR_FIELD: usize = EDITOR_BASE;
const EDITOR_RESET: usize = EDITOR_BASE + 1;
const EDITOR_RESTORE: usize = EDITOR_BASE + 2;
const EDITOR_SHOW: usize = EDITOR_BASE + 3;
const EDITOR_BACK: usize = EDITOR_BASE + 4;
const EDITOR_EDIT: usize = EDITOR_BASE + 5;
const EM_SETCUEBANNER: u32 = 0x1501;
const EM_SETSEL: u32 = 0x00B1;
const VK_TAB_KEY: u32 = 0x09;
const VK_RETURN_KEY: u32 = 0x0D;
const VK_ESCAPE_KEY: u32 = 0x1B;
const VK_F_KEY: u32 = 0x46;
const ROW_BASE: usize = 1000;
const TIMER_SAVE: usize = 1;
const TIMER_REBUILD: usize = 2;
const TIMER_ANIM: usize = 3;
const INSTALL_PAGE: &str = "Install";
const RULES_PAGE: &str = "Rules";
const RULE_BASE: usize = 5000;
const ADD_BASE: usize = 6000;
const ADD_ERR: usize = 100_000;
const INSTALL_BASE: usize = 7000;
const DB_BASE: usize = 8000;
const NOTES_PAGE: &str = "Notes";
const NOTE_CLEAR_ID: usize = 9000;
const NOTE_BASE: usize = 9001;
const NOTES_PAGE_LIMIT: usize = 200;
const WM_INSTALL_DONE: u32 = WM_APP + 2;
const WM_UNINSTALL_DONE: u32 = WM_APP + 3;
const WM_RELOAD_DONE: u32 = WM_APP + 4;
const WM_RESULTS_ACTION: u32 = WM_APP + 5;
const WM_FIELD_ACTION: u32 = WM_APP + 6;
const RA_UP: usize = 1;
const RA_DOWN: usize = 2;
const RA_FIRST: usize = 3;
const RA_LAST: usize = 4;
const RA_OPEN: usize = 5;
const RA_BACK: usize = 6;
const RA_CLICK: usize = 7;
const RA_DBLCLICK: usize = 8;
const FA_RESTORE: usize = 1;
const FA_SHIFT_TAB: usize = 2;
/// Smallest client area the window may be sized to, in logical pixels (narrow layout, scrolls).
const MIN_CLIENT_LOGICAL_W: i32 = 360;
const MIN_CLIENT_LOGICAL_H: i32 = 320;

struct Fonts {
    title: HFONT,
    body: HFONT,
    small: HFONT,
    icon: HFONT,
    brand: HFONT,
}
struct Brushes {
    bg: HBRUSH,
    field: HBRUSH,
}
struct Row {
    entry: Option<usize>,
    err_key: Option<usize>,
    card: RECT,
    title: String,
    title_rc: RECT,
    desc: String,
    desc_rc: RECT,
    field: Option<RECT>,
    swatch: bool,
    ctl: HWND,
    reset: HWND,
}
struct State {
    hwnd: HWND,
    nav: HWND,
    banner: HWND,
    viewport: HWND,
    page: HWND,
    search_box: HWND,
    results_ctl: HWND,
    menu_btn: HWND,
    model: Model,
    blocked: Option<String>,
    banner_text: String,
    pages: Vec<String>,
    selected: usize,
    dark: bool,
    pal: theme::Palette,
    accent: u32,
    brushes: Brushes,
    fonts: Fonts,
    dpi: u32,
    page_w: i32,
    content_h: i32,
    scroll: i32,
    rows: Vec<Row>,
    kids: Vec<HWND>,
    hover: HWND,
    nav_hover: Option<usize>,
    new_matcher: crate::settings_model::RuleMatch,
    new_action: crate::settings_model::RuleAction,
    install: InstallView,
    install_note: String,
    db_note: String,
    notes: Vec<crate::db::NoteRow>,
    notes_total: usize,
    notes_note: String,
    install_busy: bool,
    delete_config: bool,
    scheduler: SaveScheduler,
    stamp: Option<(std::time::SystemTime, u64)>,
    quiet: bool,
    /// #202: animated vector menu visuals; off under reduced motion (static, still readable).
    animations: bool,
    ambient: Instant,
    browser: BrowserState,
    narrow: bool,
    editor_ctl: HWND,
    editor_reset: HWND,
    editor_restore: HWND,
    editor_show: HWND,
    editor_edit: HWND,
    editor_back: HWND,
    editor_field_rc: RECT,
    reload: ReloadState,
    last_save_error: Option<String>,
    warning_note: Option<String>,
    results_rect: RECT,
    panel_rect: RECT,
    filter_all_rc: RECT,
    filter_nd_rc: RECT,
    filter_outer_rc: RECT,
    back_rc: RECT,
    search_rc: RECT,
    section_warning: Option<(RECT, String)>,
}

static STATE: AtomicPtr<State> = AtomicPtr::new(std::ptr::null_mut());
fn state() -> &'static mut State {
    unsafe { &mut *STATE.load(Ordering::Relaxed) }
}
fn lo(v: usize) -> u32 {
    (v & 0xFFFF) as u32
}
fn hi(v: usize) -> u32 {
    ((v >> 16) & 0xFFFF) as u32
}
fn mul(px: i32, dpi: u32) -> i32 {
    px * dpi as i32 / 96
}
fn rect(l: i32, t: i32, r: i32, b: i32) -> RECT {
    RECT {
        left: l,
        top: t,
        right: r,
        bottom: b,
    }
}

/// Settings that cannot apply to the running daemon immediately. Every other setting hot-applies on save;
/// these exceptions are explained in the card itself so the owner never wonders why nothing changed.
pub fn restart_note(key: &str) -> Option<&'static str> {
    match key {
        "tile_existing_on_startup" => {
            Some("Applies on the next Planor start; already tiled windows stay tiled now.")
        }
        _ => None,
    }
}
/// Card description: the example's help text plus any restart exception.
pub fn description_for(entry: &Entry) -> String {
    match restart_note(&entry.key) {
        Some(note) if entry.help.is_empty() => note.to_string(),
        Some(note) => format!("{}  Restart: {note}", entry.help),
        None => entry.help.clone(),
    }
}

/// Read a boolean setting from the model (the value in effect, default when absent).
pub fn model_bool(m: &Model, section: &str, key: &str) -> Option<bool> {
    let i = m
        .entries
        .iter()
        .position(|e| e.section == section && e.key == key)?;
    m.value(i).as_bool()
}

/// #202: animated menu visuals follow Windows' animation effects unless the user turned following off.
pub fn ui_motion_enabled(follow_reduced_motion: bool, os_animations: bool) -> bool {
    !(follow_reduced_motion && !os_animations)
}

/// Smooth 0..1 wave used by the animated menu vignettes.
pub fn nav_wave(t: f32, phase: f32) -> f32 {
    0.5 - 0.5 * (t * std::f32::consts::TAU + phase).cos()
}

/// Vignette motion in -1..1 for a page; exactly 0 under reduced motion (the static frame is still clear).
pub fn vignette_shift(page: &str, t: f32, reduced: bool) -> f32 {
    if reduced {
        return 0.0;
    }
    let phase = match page {
        "layout" => 0.0,
        "borders" => 0.9,
        "animation" => 1.8,
        "touchpad" => 2.7,
        "mouse" => 3.6,
        "diagnostics" => 4.5,
        "hotkeys" => 5.4,
        NOTES_PAGE => 0.4,
        INSTALL_PAGE => 1.3,
        _ => 2.2,
    };
    nav_wave(t, phase) * 2.0 - 1.0
}

fn mix_color(a: u32, b: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let ch = |sh: u32| {
        let x = ((a >> sh) & 0xFF) as f32;
        let y = ((b >> sh) & 0xFF) as f32;
        (x + (y - x) * t).round() as u32 & 0xFF
    };
    ch(0) | ch(8) << 8 | ch(16) << 16
}

/// "gap_px" -> "Gap (px)", "focused_color" -> "Focused color" (moved to settings_model so search shares it).
/// Segoe Fluent Icons glyph for a navigation entry.
fn icon_for(page: &str) -> &'static str {
    match page {
        "layout" => "\u{E80A}",
        "borders" => "\u{E790}",
        "animation" => "\u{E768}",
        "touchpad" => "\u{E7C9}",
        "mouse" => "\u{E962}",
        "diagnostics" => "\u{E9D9}",
        "hotkeys" => "\u{E765}",
        NOTES_PAGE => "\u{E70B}",
        INSTALL_PAGE => "\u{E896}",
        _ => "\u{E713}",
    }
}

fn make_font(face: &str, dp: i32, weight: i32, dpi: u32) -> HFONT {
    unsafe {
        CreateFontW(
            -mul(dp, dpi),
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            0,
            0,
            CLEARTYPE_QUALITY as u32,
            0,
            wide(face).as_ptr(),
        )
    }
}
fn make_fonts(dpi: u32) -> Fonts {
    Fonts {
        title: make_font("Segoe UI Variable Display", 28, 600, dpi),
        body: make_font("Segoe UI Variable Text", 14, 400, dpi),
        small: make_font("Segoe UI Variable Text", 12, 400, dpi),
        icon: make_font("Segoe Fluent Icons", 16, 400, dpi),
        brand: make_font("Segoe UI Variable Text", 16, 600, dpi),
    }
}
fn delete_fonts(f: &Fonts) {
    unsafe {
        for h in [f.title, f.body, f.small, f.icon, f.brand] {
            DeleteObject(h as HGDIOBJ);
        }
    }
}
fn make_brushes(pal: &theme::Palette) -> Brushes {
    unsafe {
        Brushes {
            bg: CreateSolidBrush(pal.bg),
            field: CreateSolidBrush(pal.field),
        }
    }
}
/// The accent colour, lightened in dark mode the way Windows does for text and switches.
fn accent_for(dark: bool) -> u32 {
    let c = theme::accent_color();
    if !dark {
        return c;
    }
    let mix = |v: u32| (v + (255 - v) * 30 / 100) & 0xFF;
    mix(c & 0xFF) | mix((c >> 8) & 0xFF) << 8 | mix((c >> 16) & 0xFF) << 16
}

// ---- drawing -------------------------------------------------------------------------------------------

fn argb(c: u32) -> u32 {
    0xFF00_0000 | ((c & 0xFF) << 16) | (c & 0xFF00) | ((c >> 16) & 0xFF)
}
/// A drawing surface: GDI+ for shapes, GDI for text, both shifted by (-ox, -oy).
struct Canvas {
    hdc: HDC,
    g: *mut GpGraphics,
    ox: i32,
    oy: i32,
}
impl Canvas {
    fn new(hdc: HDC, ox: i32, oy: i32) -> Self {
        unsafe {
            let mut g = std::ptr::null_mut();
            GdipCreateFromHDC(hdc, &mut g);
            GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
            GdipSetPixelOffsetMode(g, PixelOffsetModeHalf);
            Self { hdc, g, ox, oy }
        }
    }
    fn off(&self, r: RECT) -> RECT {
        rect(
            r.left - self.ox,
            r.top - self.oy,
            r.right - self.ox,
            r.bottom - self.oy,
        )
    }
    fn fill(&self, r: RECT, color: u32) {
        unsafe {
            let b = CreateSolidBrush(color);
            FillRect(self.hdc, &self.off(r), b);
            DeleteObject(b as HGDIOBJ);
        }
    }
    fn rrect(&self, r: RECT, radius: f32, fill: Option<u32>, line: Option<(u32, f32)>) {
        unsafe {
            let r = self.off(r);
            let inset = line.map_or(0.0, |(_, w)| w / 2.0);
            let (x, y) = (r.left as f32 + inset, r.top as f32 + inset);
            let (w, h) = (
                (r.right - r.left) as f32 - 2.0 * inset,
                (r.bottom - r.top) as f32 - 2.0 * inset,
            );
            let d = (radius * 2.0).clamp(1.0, w.min(h));
            let mut path = std::ptr::null_mut();
            GdipCreatePath(FillModeAlternate, &mut path);
            GdipAddPathArc(path, x, y, d, d, 180.0, 90.0);
            GdipAddPathArc(path, x + w - d, y, d, d, 270.0, 90.0);
            GdipAddPathArc(path, x + w - d, y + h - d, d, d, 0.0, 90.0);
            GdipAddPathArc(path, x, y + h - d, d, d, 90.0, 90.0);
            GdipClosePathFigure(path);
            if let Some(color) = fill {
                let mut brush = std::ptr::null_mut();
                GdipCreateSolidFill(argb(color), &mut brush);
                GdipFillPath(self.g, brush as *mut GpBrush, path);
                GdipDeleteBrush(brush as *mut GpBrush);
            }
            if let Some((color, width)) = line {
                let mut pen = std::ptr::null_mut();
                GdipCreatePen1(argb(color), width, UnitWorld, &mut pen);
                GdipDrawPath(self.g, pen, path);
                GdipDeletePen(pen);
            }
            GdipDeletePath(path);
        }
    }
    fn circle(&self, cx: i32, cy: i32, d: i32, color: u32) {
        unsafe {
            let mut brush = std::ptr::null_mut();
            GdipCreateSolidFill(argb(color), &mut brush);
            GdipFillEllipse(
                self.g,
                brush as *mut GpBrush,
                (cx - self.ox) as f32 - d as f32 / 2.0,
                (cy - self.oy) as f32 - d as f32 / 2.0,
                d as f32,
                d as f32,
            );
            GdipDeleteBrush(brush as *mut GpBrush);
        }
    }
    fn text(&self, s: &str, r: RECT, font: HFONT, color: u32, flags: u32) {
        unsafe {
            GdipFlush(self.g, FlushIntentionSync);
            let old = SelectObject(self.hdc, font as HGDIOBJ);
            SetTextColor(self.hdc, color);
            SetBkMode(self.hdc, TRANSPARENT as i32);
            let mut rc = self.off(r);
            let w = wide(s);
            DrawTextW(self.hdc, w.as_ptr(), -1, &mut rc, flags | DT_NOPREFIX);
            SelectObject(self.hdc, old);
        }
    }
}
impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe { GdipDeleteGraphics(self.g) };
    }
}
/// Paint `r` of `hdc` through an off-screen bitmap (no flicker); `f` draws in the original coordinates.
fn buffered(hdc: HDC, r: RECT, f: impl FnOnce(&Canvas)) {
    unsafe {
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        if w <= 0 || h <= 0 {
            return;
        }
        let mem = CreateCompatibleDC(hdc);
        let bmp = CreateCompatibleBitmap(hdc, w, h);
        let old = SelectObject(mem, bmp as HGDIOBJ);
        {
            let canvas = Canvas::new(mem, r.left, r.top);
            f(&canvas);
        }
        BitBlt(hdc, r.left, r.top, w, h, mem, 0, 0, SRCCOPY);
        SelectObject(mem, old);
        DeleteObject(bmp as HGDIOBJ);
        DeleteDC(mem);
    }
}

/// One instance at a time: a second launch brings the first window to the front and exits.
pub struct InstanceGuard(HANDLE);
impl Drop for InstanceGuard {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}
pub fn single_instance() -> Option<InstanceGuard> {
    unsafe {
        let handle = CreateMutexW(std::ptr::null(), 0, wide("Local\\Planor.Settings").as_ptr());
        if handle.is_null() {
            return None;
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let existing = FindWindowW(
                wide("PlanorSettings").as_ptr(),
                wide("Planor Settings").as_ptr(),
            );
            if !existing.is_null() {
                if IsIconic(existing) != 0 {
                    ShowWindow(existing, SW_RESTORE);
                }
                SetForegroundWindow(existing);
            }
            CloseHandle(handle);
            return None;
        }
        Some(InstanceGuard(handle))
    }
}

fn text_of(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        let mut buf = vec![0u16; len as usize + 1];
        let got = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        String::from_utf16_lossy(&buf[..got.max(0) as usize])
    }
}
fn set_text(hwnd: HWND, text: &str) {
    unsafe { SetWindowTextW(hwnd, wide(text).as_ptr()) };
}
/// A NUL-terminated UTF-16 string handed to a window procedure (at most 64 characters read).
unsafe fn wstr(p: *const u16) -> String {
    let mut v = vec![];
    for i in 0..64 {
        let c = unsafe { *p.add(i) };
        if c == 0 {
            break;
        }
        v.push(c);
    }
    String::from_utf16_lossy(&v)
}
fn stamp_of(path: &Path) -> Option<(std::time::SystemTime, u64)> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.modified().ok()?, m.len()))
}

// ---- page layout ---------------------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn child(
    st: &mut State,
    class: &str,
    text: &str,
    style: u32,
    ex: u32,
    r: RECT,
    id: usize,
    font: HFONT,
) -> HWND {
    unsafe {
        let h = CreateWindowExW(
            ex,
            wide(class).as_ptr(),
            wide(text).as_ptr(),
            style | WS_CHILD | WS_VISIBLE,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            st.page,
            id as isize as HMENU,
            GetModuleHandleW(std::ptr::null()),
            std::ptr::null(),
        );
        SendMessageW(h, WM_SETFONT, font as usize, 1);
        if st.blocked.is_some() {
            EnableWindow(h, 0);
        }
        st.kids.push(h);
        h
    }
}

fn measure_height(st: &State, font: HFONT, text: &str, width: i32) -> i32 {
    unsafe {
        let hdc = GetDC(st.page);
        let old = SelectObject(hdc, font as HGDIOBJ);
        let mut rc = rect(0, 0, width, 0);
        let w = wide(text);
        DrawTextW(
            hdc,
            w.as_ptr(),
            -1,
            &mut rc,
            DT_CALCRECT | DT_WORDBREAK | DT_NOPREFIX,
        );
        SelectObject(hdc, old);
        ReleaseDC(st.page, hdc);
        rc.bottom
    }
}

fn clear_page(st: &mut State) {
    for h in st.kids.drain(..) {
        if h != st.search_box {
            unsafe { DestroyWindow(h) };
        }
    }
    st.rows.clear();
    st.hover = std::ptr::null_mut();
    st.results_ctl = std::ptr::null_mut();
    st.editor_ctl = std::ptr::null_mut();
    st.editor_reset = std::ptr::null_mut();
    st.editor_restore = std::ptr::null_mut();
    st.editor_show = std::ptr::null_mut();
    st.editor_edit = std::ptr::null_mut();
    st.editor_back = std::ptr::null_mut();
    st.menu_btn = std::ptr::null_mut();
    st.section_warning = None;
    st.editor_field_rc = rect(0, 0, 0, 0);
}

fn page_margin(st: &State) -> i32 {
    mul(if st.narrow { 16 } else { 32 }, st.dpi)
}

fn content_top(st: &State) -> i32 {
    if st.narrow {
        if st.browser.mode == ViewMode::Editor {
            mul(88, st.dpi)
        } else {
            mul(116, st.dpi)
        }
    } else {
        mul(88, st.dpi)
    }
}

fn menu_button_rect(st: &State) -> RECT {
    let s = |px: i32| mul(px, st.dpi);
    let m = page_margin(st);
    rect(m, s(12), m + s(36), s(46))
}

fn back_arrow_rect(st: &State) -> RECT {
    let s = |px: i32| mul(px, st.dpi);
    let m = page_margin(st);
    if st.narrow {
        rect(m, s(12), m + s(30), s(46))
    } else {
        rect(m, s(20), m + s(28), s(64))
    }
}

fn search_box_rect(st: &State) -> RECT {
    let s = |px: i32| mul(px, st.dpi);
    let m = page_margin(st);
    if st.narrow {
        if st.browser.mode == ViewMode::Editor {
            return rect(0, 0, 0, 0);
        }
        return rect(m, s(60), (st.page_w - m).max(m + s(120)), s(100));
    }
    let status_w = s(206);
    let avail = (st.page_w - 2 * m - status_w - s(12)).max(s(180));
    let w = s(394).min(avail);
    let x = (st.page_w - m - status_w - s(12) - w).max(m);
    rect(x, s(22), x + w, s(62))
}

fn create_child_window(st: &mut State, class: &str, r: RECT, id: usize, extra: u32) -> HWND {
    unsafe {
        let h = CreateWindowExW(
            0,
            wide(class).as_ptr(),
            wide("").as_ptr(),
            extra | WS_CHILD | WS_VISIBLE,
            r.left,
            r.top,
            (r.right - r.left).max(1),
            (r.bottom - r.top).max(1),
            st.page,
            id as isize as HMENU,
            GetModuleHandleW(std::ptr::null()),
            std::ptr::null(),
        );
        if st.blocked.is_some() {
            EnableWindow(h, 0);
        }
        st.kids.push(h);
        h
    }
}

/// Create the native control for setting i inside outer (a rounded field, or a switch/drop-down box).
fn create_setting_control(
    st: &mut State,
    i: usize,
    id: usize,
    outer: RECT,
    font: HFONT,
    draft: Option<&str>,
) -> HWND {
    let control = control_for(&st.model.entries[i]);
    let s = |px: i32| mul(px, st.dpi);
    match control {
        Control::Check => {
            let b = child(
                st,
                "BUTTON",
                "",
                BS_OWNERDRAW as u32 | WS_TABSTOP,
                0,
                outer,
                id,
                font,
            );
            unsafe { SetWindowSubclass(b, Some(hover_proc), 2, 0) };
            b
        }
        Control::Choice(_) => {
            let b = child(
                st,
                "BUTTON",
                "",
                BS_OWNERDRAW as u32 | WS_TABSTOP,
                0,
                outer,
                id,
                font,
            );
            unsafe { SetWindowSubclass(b, Some(hover_proc), 2, 0) };
            b
        }
        other => {
            let swatch = matches!(other, Control::Color);
            let inner_l = outer.left + s(12) + if swatch { s(28) } else { 0 };
            let eh = s(20);
            let top = outer.top + (outer.bottom - outer.top - eh) / 2;
            let shown = draft
                .map(str::to_string)
                .unwrap_or_else(|| input_text(&st.model.value(i)));
            let edit = child(
                st,
                "EDIT",
                &shown,
                ES_AUTOHSCROLL as u32 | WS_TABSTOP,
                0,
                rect(inner_l, top, outer.right - s(12), top + eh),
                id,
                font,
            );
            unsafe {
                if matches!(other, Control::Hotkey) {
                    SetWindowSubclass(edit, Some(hotkey_proc), 3, i);
                } else {
                    SetWindowSubclass(edit, Some(edit_proc), 1, i);
                }
            }
            edit
        }
    }
}

/// Card description: the example help, restart notes, and diagnostics video warnings.
fn card_description(st: &State, i: usize) -> String {
    let e = &st.model.entries[i];
    let mut d = description_for(e);
    if e.section == "diagnostics" && e.key == "video_recorder_enabled" {
        let master = model_bool_opt(&st.model, "diagnostics", "enabled").unwrap_or(true);
        if !master && st.model.saved_value(i).as_bool() == Some(true) {
            d.push_str(
                "  Desktop video recording is paused while Enable diagnostics is off. Turning it back on resumes recording frames of your screen into planor.db.",
            );
        }
    }
    if e.section == "diagnostics" && e.key == "enabled" {
        let video =
            model_bool_opt(&st.model, "diagnostics", "video_recorder_enabled").unwrap_or(false);
        if video {
            d.push_str(
                "  Desktop video recording preference is On: enabling diagnostics resumes recording frames of your screen into planor.db.",
            );
        }
    }
    d
}

/// The scalar section page rows, with inline native controls. Returns the next y.
fn build_setting_rows(st: &mut State, start_y: i32) -> i32 {
    let dpi = st.dpi;
    let s = |px: i32| mul(px, dpi);
    let page = st.pages[st.selected].clone();
    let margin = page_margin(st);
    let pad = s(if st.narrow { 14 } else { 16 });
    let gap = s(if st.narrow { 10 } else { 6 });
    let card_l = margin;
    let card_r = (st.page_w - margin).max(card_l + s(160));
    let mut y = start_y;
    if page == "diagnostics"
        && let Some(text) = diagnostics_video_banner(&st.model, st.warning_note.as_deref())
    {
        let h = measure_height(st, st.fonts.small, &text, card_r - card_l - 2 * pad) + pad * 2;
        let rc = rect(card_l, y, card_r, y + h.max(s(44)));
        st.section_warning = Some((rc, text));
        y = rc.bottom + gap + s(4);
    }
    let body = st.fonts.body;
    let entry_indices = st.model.in_section(&page);
    for i in entry_indices {
        let entry = st.model.entries[i].clone();
        let base = ROW_BASE + i * 4;
        let control = control_for(&entry);
        let editable = !matches!(control, Control::Check);
        let desc_text = card_description(st, i);
        let error = st.browser.errors.get(&i).cloned();
        let shown_desc = error.clone().unwrap_or_else(|| desc_text.clone());
        let title = label_for(&entry.key);
        let saved_non_default = st.model.is_saved_non_default(i);
        let draft = st.browser.drafts.get(&i).cloned();
        let mut field = None;
        let mut swatch = false;
        let ctl;
        let reset;
        let card;
        let title_rc;
        let desc_rc;
        if st.narrow {
            let inner_w = (card_r - card_l - 2 * pad).max(s(120));
            let reset_w = if saved_non_default { s(112) } else { 0 };
            let desc_h = if shown_desc.is_empty() {
                0
            } else {
                measure_height(st, st.fonts.small, &shown_desc, inner_w)
            };
            let desc_h = if editable { desc_h.max(s(16)) } else { desc_h };
            let block = s(20) + if desc_h > 0 { s(2) + desc_h } else { 0 };
            let row_h = s(32);
            let h = pad * 2 + block + s(10) + row_h;
            card = rect(card_l, y, card_r, y + h);
            let top = y + pad;
            title_rc = rect(card_l + pad, top, card_r - pad, top + s(20));
            desc_rc = rect(
                card_l + pad,
                top + s(22),
                card_r - pad,
                top + s(22) + desc_h.max(s(16)),
            );
            let row_y = y + pad + block + s(10);
            let reset_rc = rect(card_r - pad - reset_w, row_y, card_r - pad, row_y + row_h);
            let ctl_right = if saved_non_default {
                reset_rc.left - s(8)
            } else {
                card_r - pad
            };
            let ctl_rc = match control {
                Control::Check => rect(ctl_right - s(92), row_y, ctl_right, row_y + row_h),
                _ => rect(
                    card_l + pad,
                    row_y,
                    ctl_right.max(card_l + pad + s(80)),
                    row_y + row_h,
                ),
            };
            let inner_left = ctl_rc.left
                + s(12)
                + if matches!(control, Control::Color) {
                    s(28)
                } else {
                    0
                };
            let eh = s(20);
            let edit_rect = rect(
                inner_left,
                row_y + (row_h - eh) / 2,
                ctl_rc.right - s(12),
                row_y + (row_h - eh) / 2 + eh,
            );
            ctl = match control {
                Control::Check | Control::Choice(_) => {
                    let b = child(
                        st,
                        "BUTTON",
                        "",
                        BS_OWNERDRAW as u32 | WS_TABSTOP,
                        0,
                        ctl_rc,
                        base,
                        body,
                    );
                    if matches!(control, Control::Check) || matches!(control, Control::Choice(_)) {
                        unsafe { SetWindowSubclass(b, Some(hover_proc), 2, 0) };
                    }
                    b
                }
                _ => {
                    swatch = matches!(control, Control::Color);
                    let shown = draft
                        .clone()
                        .unwrap_or_else(|| input_text(&st.model.value(i)));
                    let e = child(
                        st,
                        "EDIT",
                        &shown,
                        ES_AUTOHSCROLL as u32 | WS_TABSTOP,
                        0,
                        edit_rect,
                        base,
                        body,
                    );
                    unsafe {
                        if matches!(control, Control::Hotkey) {
                            SetWindowSubclass(e, Some(hotkey_proc), 3, i);
                        } else {
                            SetWindowSubclass(e, Some(edit_proc), 1, i);
                        }
                    }
                    e
                }
            };
            if !matches!(control, Control::Check) {
                field = Some(ctl_rc);
            }
            reset = child(
                st,
                "BUTTON",
                "Reset",
                BS_OWNERDRAW as u32 | WS_TABSTOP,
                0,
                reset_rc,
                base + 1,
                body,
            );
            unsafe { SetWindowSubclass(reset, Some(hover_proc), 2, 0) };
        } else {
            let (ctl_w, ctl_h, reset_w) = (
                match control {
                    Control::Check => s(92),
                    Control::Choice(_) => s(160),
                    _ => s(220),
                },
                s(32),
                s(124),
            );
            let text_w = (card_r - card_l - 2 * pad - ctl_w - reset_w - s(24)).max(s(160));
            let desc_h = if shown_desc.is_empty() {
                0
            } else {
                measure_height(st, st.fonts.small, &shown_desc, text_w)
            };
            let desc_h = if editable { desc_h.max(s(16)) } else { desc_h };
            let block = s(20) + if desc_h > 0 { s(2) + desc_h } else { 0 };
            let h = (pad * 2 + block).max(if editable { s(64) } else { s(56) });
            let block = if shown_desc.is_empty() { s(20) } else { block };
            let top = y + (h - block) / 2;
            card = rect(card_l, y, card_r, y + h);
            let cy = y + (h - ctl_h) / 2;
            let ctl_rc = rect(card_r - pad - ctl_w, cy, card_r - pad, cy + ctl_h);
            let reset_rc = rect(
                ctl_rc.left - s(8) - reset_w,
                cy,
                ctl_rc.left - s(8),
                cy + ctl_h,
            );
            title_rc = rect(card_l + pad, top, card_l + pad + text_w, top + s(20));
            desc_rc = rect(
                card_l + pad,
                top + s(22),
                card_l + pad + text_w,
                top + s(22) + desc_h.max(s(16)),
            );
            swatch = matches!(control, Control::Color);
            ctl = match control {
                Control::Check | Control::Choice(_) => {
                    let b = child(
                        st,
                        "BUTTON",
                        "",
                        BS_OWNERDRAW as u32 | WS_TABSTOP,
                        0,
                        ctl_rc,
                        base,
                        body,
                    );
                    unsafe { SetWindowSubclass(b, Some(hover_proc), 2, 0) };
                    b
                }
                _ => {
                    let inner_l = ctl_rc.left + s(12) + if swatch { s(28) } else { 0 };
                    let eh = s(20);
                    let shown = draft
                        .clone()
                        .unwrap_or_else(|| input_text(&st.model.value(i)));
                    let e = child(
                        st,
                        "EDIT",
                        &shown,
                        ES_AUTOHSCROLL as u32 | WS_TABSTOP,
                        0,
                        rect(
                            inner_l,
                            cy + (ctl_h - eh) / 2,
                            ctl_rc.right - s(12),
                            cy + (ctl_h - eh) / 2 + eh,
                        ),
                        base,
                        body,
                    );
                    unsafe {
                        if matches!(control, Control::Hotkey) {
                            SetWindowSubclass(e, Some(hotkey_proc), 3, i);
                        } else {
                            SetWindowSubclass(e, Some(edit_proc), 1, i);
                        }
                    }
                    e
                }
            };
            if !matches!(control, Control::Check) {
                field = Some(ctl_rc);
            }
            reset = child(
                st,
                "BUTTON",
                "Reset",
                BS_OWNERDRAW as u32 | WS_TABSTOP,
                0,
                reset_rc,
                base + 1,
                body,
            );
            unsafe { SetWindowSubclass(reset, Some(hover_proc), 2, 0) };
        }
        unsafe {
            ShowWindow(reset, if saved_non_default { SW_SHOW } else { SW_HIDE });
        }
        st.rows.push(Row {
            entry: Some(i),
            err_key: Some(i),
            card,
            title,
            title_rc,
            desc: desc_text,
            desc_rc,
            field,
            swatch,
            ctl,
            reset,
        });
        y += card.bottom - card.top + gap;
    }
    if page == "diagnostics" {
        y = build_diagnostics_db_card(st, y);
    }
    y
}

/// The search box is a persistent child of the page, so typing never loses its focus or caret.
/// Returns whether the box is visible in the current view.
fn place_search_box(st: &mut State) -> bool {
    let dpi = st.dpi;
    let s = |px: i32| mul(px, dpi);
    let search_rc = search_box_rect(st);
    st.search_rc = search_rc;
    let search_visible = search_rc.right > search_rc.left && search_rc.bottom > search_rc.top;
    if !st.search_box.is_null() {
        unsafe {
            let edit_rc = rect(
                search_rc.left + s(34),
                search_rc.top + s(7),
                (search_rc.right - s(74)).max(search_rc.left + s(80)),
                search_rc.bottom - s(7),
            );
            MoveWindow(
                st.search_box,
                edit_rc.left,
                edit_rc.top,
                (edit_rc.right - edit_rc.left).max(1),
                (edit_rc.bottom - edit_rc.top).max(1),
                1,
            );
            ShowWindow(
                st.search_box,
                if search_visible { SW_SHOW } else { SW_HIDE },
            );
            EnableWindow(
                st.search_box,
                (st.blocked.is_none() && search_visible) as i32,
            );
        }
    }
    search_visible
}

/// Build the page for the current view. When the vertical scrollbar appears or vanishes it
/// changes the viewport's client width: the page is built again at the new width, so every row
/// and control stays inside the visible part of the viewport.
fn build_page(st: &mut State) {
    // Quiet first: destroying the focused edit sends EN_KILLFOCUS back into row_command.
    st.quiet = true;
    let focus_hwnd = unsafe { GetFocus() };
    let search_focused = !st.search_box.is_null() && focus_hwnd == st.search_box;
    let focus_id = unsafe {
        if !focus_hwnd.is_null() && GetParent(focus_hwnd) == st.page {
            GetDlgCtrlID(focus_hwnd)
        } else {
            0
        }
    };
    // Freeze viewport redraws while tearing down and recreating child controls so switching
    // screens or reloading never flashes blank/white controls (#81).
    unsafe { SendMessageW(st.viewport, WM_SETREDRAW, 0, 0) };
    clear_page(st);
    let dpi = st.dpi;
    let s = |px: i32| mul(px, dpi);
    if st.browser.mode == ViewMode::Results {
        st.browser.refresh_results(&st.model);
        if let Some(e) = st.browser.editing
            && !st.browser.results.contains(&e)
        {
            st.browser.editing = None;
        }
    }
    let mut search_visible = false;
    for pass in 0..=3 {
        search_visible = place_search_box(st);
        // View rectangles are rebuilt by the active view only; drop stale ones from the last view.
        st.results_rect = rect(0, 0, 0, 0);
        st.panel_rect = rect(0, 0, 0, 0);
        st.filter_all_rc = rect(0, 0, 0, 0);
        st.filter_nd_rc = rect(0, 0, 0, 0);
        st.filter_outer_rc = rect(0, 0, 0, 0);
        st.back_rc = rect(0, 0, 0, 0);
        let bottom = match st.browser.mode {
            ViewMode::Sections => {
                let page = st.pages[st.selected].clone();
                let y = content_top(st);
                let y = if page == INSTALL_PAGE {
                    build_install(st, y)
                } else if page == RULES_PAGE {
                    build_rules(st, y)
                } else if page == NOTES_PAGE {
                    build_notes(st, y)
                } else {
                    build_setting_rows(st, y)
                };
                if st.narrow {
                    let mrc = menu_button_rect(st);
                    let b = child(
                        st,
                        "BUTTON",
                        "",
                        BS_OWNERDRAW as u32 | WS_TABSTOP,
                        0,
                        mrc,
                        MENU_ID,
                        st.fonts.body,
                    );
                    unsafe { SetWindowSubclass(b, Some(hover_proc), 2, 0) };
                    st.menu_btn = b;
                }
                y
            }
            ViewMode::Results => build_results(st),
            ViewMode::Editor => build_editor_page(st),
        };
        st.content_h = bottom + s(24);
        // A scrollbar (dis)appearing changes the viewport width once; rebuild at the new width.
        if !apply_scroll(st) || pass == 3 {
            break;
        }
        clear_page(st);
    }
    st.quiet = false;
    unsafe {
        SendMessageW(st.viewport, WM_SETREDRAW, 1, 0);
        RedrawWindow(
            st.viewport,
            std::ptr::null(),
            std::ptr::null_mut(),
            RDW_ERASE | RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_UPDATENOW,
        );
    }
    unsafe {
        if search_focused && search_visible {
            SetFocus(st.search_box);
        } else if focus_id != 0 && focus_id != SEARCH_ID as i32 {
            let h = GetDlgItem(st.page, focus_id);
            if !h.is_null() && IsWindowVisible(h) != 0 {
                SetFocus(h);
            }
        }
    }
}

fn build_results(st: &mut State) -> i32 {
    let dpi = st.dpi;
    let s = |px: i32| mul(px, dpi);
    let margin = page_margin(st);
    let y0 = content_top(st);
    st.back_rc = back_arrow_rect(st);
    st.filter_outer_rc = rect(margin, y0, margin + s(176), y0 + s(36));
    st.filter_all_rc = rect(margin + 2, y0 + 2, margin + s(88), y0 + s(34));
    st.filter_nd_rc = rect(margin + s(88), y0 + 2, margin + s(174), y0 + s(34));
    for (rc, id) in [
        (st.filter_all_rc, FILTER_ALL_ID),
        (st.filter_nd_rc, FILTER_ND_ID),
    ] {
        let b = child(
            st,
            "BUTTON",
            "",
            BS_OWNERDRAW as u32 | WS_TABSTOP,
            0,
            rc,
            id,
            st.fonts.body,
        );
        unsafe { SetWindowSubclass(b, Some(hover_proc), 2, 0) };
    }
    if !st.narrow {
        let list_top = y0 + s(36) + s(14);
        let gap = s(12);
        let avail = (st.page_w - 2 * margin - gap).max(s(320));
        let left_w = ((avail as i64 * 51 / 100) as i32).clamp(s(300), (avail - s(260)).max(s(300)));
        let rows = st.browser.results.len() as i32;
        let list_h = (s(42) + rows * s(64) + s(10)).max(s(170));
        st.results_rect = rect(margin, list_top, margin + left_w, list_top + list_h);
        let editing = st.browser.editing;
        let panel_h = if editing.is_some() { s(650) } else { s(580) };
        st.panel_rect = rect(
            margin + left_w + gap,
            list_top,
            (st.page_w - margin).max(margin + left_w + gap + s(220)),
            list_top + panel_h,
        );
        let r = st.results_rect;
        st.results_ctl = create_child_window(st, "PlanorResults", r, RESULTS_ID, WS_TABSTOP as u32);
        if let Some(entry) = editing {
            let panel = st.panel_rect;
            build_editor_controls(st, panel, entry, false, true);
        } else if let Some(entry) = st.browser.selected {
            let panel = st.panel_rect;
            build_editor_controls(st, panel, entry, false, false);
        }
        st.results_rect.bottom.max(st.panel_rect.bottom)
    } else {
        let list_top = y0 + s(36) + s(26) + s(8);
        let rows = st.browser.results.len() as i32;
        let h = if rows == 0 {
            s(170)
        } else {
            rows * (s(148) + s(10)) + s(10)
        };
        st.results_rect = rect(
            margin,
            list_top,
            (st.page_w - margin).max(margin + s(120)),
            list_top + h,
        );
        st.panel_rect = rect(0, 0, 0, 0);
        let r = st.results_rect;
        st.results_ctl = create_child_window(st, "PlanorResults", r, RESULTS_ID, WS_TABSTOP as u32);
        st.results_rect.bottom
    }
}

fn build_editor_page(st: &mut State) -> i32 {
    let dpi = st.dpi;
    let s = |px: i32| mul(px, dpi);
    let margin = page_margin(st);
    st.back_rc = rect(0, 0, 0, 0);
    let back_w = s(164).min((((st.page_w - 2 * margin) * 44) / 100).max(s(96)));
    let brc = rect(margin, s(8), margin + back_w, s(44));
    let b = child(
        st,
        "BUTTON",
        "",
        BS_OWNERDRAW as u32 | WS_TABSTOP,
        0,
        brc,
        EDITOR_BACK,
        st.fonts.body,
    );
    unsafe { SetWindowSubclass(b, Some(hover_proc), 2, 0) };
    st.editor_back = b;
    let entry = st.browser.editing.or(st.browser.selected);
    let Some(entry) = entry else {
        return content_top(st) + s(40);
    };
    st.browser.editing = Some(entry);
    let top = content_top(st);
    let bottom = top + s(600);
    let panel = rect(
        margin,
        top,
        (st.page_w - margin).max(margin + s(160)),
        bottom,
    );
    st.panel_rect = panel;
    build_editor_controls(st, panel, entry, true, true);
    panel.bottom
}

struct EditorLayout {
    field: RECT,
    reset: RECT,
    restore: RECT,
    show: RECT,
    edit_btn: RECT,
}

fn editor_layout(
    st: &State,
    panel: RECT,
    entry: usize,
    editing: bool,
    narrow: bool,
) -> EditorLayout {
    let s = |px: i32| mul(px, st.dpi);
    let inner_l = panel.left + s(18);
    let inner_r = (panel.right - s(18)).max(inner_l + s(120));
    let control = control_for(&st.model.entries[entry]);
    let wide_field = matches!(
        control,
        Control::Check
            | Control::Choice(_)
            | Control::Color
            | Control::Hotkey
            | Control::Text
            | Control::List
    );
    let unit = crate::settings_model::unit_for(&st.model.entries[entry].key);
    let unit_w = if unit.is_empty() || !matches!(control, Control::Number { .. }) {
        0
    } else {
        s(30)
    };
    let avail = (inner_r - inner_l).max(s(120));
    let field_w = if wide_field {
        s(180).min(avail)
    } else {
        s(108)
    };
    let field_h = s(40);
    let row_y = panel.top + if narrow { s(362) } else { s(420) };
    let field = rect(
        inner_r - unit_w - field_w,
        row_y,
        inner_r - unit_w,
        row_y + field_h,
    );
    let buttons_y = row_y + s(108);
    let btn_h = s(38);
    let restore_w = s(176).min(avail);
    let reset_w = s(150).min(avail);
    let restore = rect(inner_l, buttons_y, inner_l + restore_w, buttons_y + btn_h);
    let reset_y = if editing { buttons_y } else { row_y };
    let reset_h = if editing { btn_h } else { field_h };
    let reset = rect(inner_r - reset_w, reset_y, inner_r, reset_y + reset_h);
    let edit_btn = rect(inner_l, row_y, inner_l + s(190).min(avail), row_y + s(42));
    let show_y = if editing {
        buttons_y + s(58)
    } else {
        row_y + s(72)
    };
    let show = rect(inner_l, show_y, inner_l + s(160).min(avail), show_y + s(38));
    EditorLayout {
        field,
        reset,
        restore,
        show,
        edit_btn,
    }
}

fn build_editor_controls(st: &mut State, panel: RECT, entry: usize, narrow: bool, editing: bool) {
    if entry >= st.model.entries.len() {
        return;
    }
    let lay = editor_layout(st, panel, entry, editing, narrow);
    st.editor_field_rc = lay.field;
    if editing {
        let draft = st.browser.drafts.get(&entry).cloned();
        let ctl = create_setting_control(
            st,
            entry,
            EDITOR_FIELD,
            lay.field,
            st.fonts.body,
            draft.as_deref(),
        );
        st.editor_ctl = ctl;
    } else {
        let edit_btn = child(
            st,
            "BUTTON",
            "",
            BS_OWNERDRAW as u32 | WS_TABSTOP,
            0,
            lay.edit_btn,
            EDITOR_EDIT,
            st.fonts.body,
        );
        unsafe { SetWindowSubclass(edit_btn, Some(hover_proc), 2, 0) };
        st.editor_edit = edit_btn;
    }
    let reset = child(
        st,
        "BUTTON",
        "",
        BS_OWNERDRAW as u32 | WS_TABSTOP,
        0,
        lay.reset,
        EDITOR_RESET,
        st.fonts.body,
    );
    let restore = child(
        st,
        "BUTTON",
        "",
        BS_OWNERDRAW as u32 | WS_TABSTOP,
        0,
        lay.restore,
        EDITOR_RESTORE,
        st.fonts.body,
    );
    let show = child(
        st,
        "BUTTON",
        "",
        BS_OWNERDRAW as u32 | WS_TABSTOP,
        0,
        lay.show,
        EDITOR_SHOW,
        st.fonts.body,
    );
    for b in [reset, restore, show] {
        unsafe { SetWindowSubclass(b, Some(hover_proc), 2, 0) };
    }
    st.editor_reset = reset;
    st.editor_restore = restore;
    st.editor_show = show;
    let is_saved_nd = st.model.is_saved_non_default(entry);
    let draft_diff =
        st.browser.has_draft_diff(&st.model, entry) || st.browser.errors.contains_key(&entry);
    unsafe {
        ShowWindow(reset, if is_saved_nd { SW_SHOW } else { SW_HIDE });
        ShowWindow(
            restore,
            if editing && draft_diff {
                SW_SHOW
            } else {
                SW_HIDE
            },
        );
    }
}

fn preview_entry(st: &State) -> Option<usize> {
    st.browser.editing.or(st.browser.selected)
}

fn entry_control(st: &State, i: usize) -> Option<HWND> {
    if st.browser.editing == Some(i) && !st.editor_ctl.is_null() {
        return Some(st.editor_ctl);
    }
    row_of(st, i).map(|r| r.ctl)
}

fn refresh_action_buttons(st: &mut State, i: usize) {
    let saved_nd = st.model.is_saved_non_default(i);
    let draft_diff = st.browser.has_draft_diff(&st.model, i) || st.browser.errors.contains_key(&i);
    if let Some(r) = row_of(st, i) {
        unsafe { ShowWindow(r.reset, if saved_nd { SW_SHOW } else { SW_HIDE }) };
    }
    if preview_entry(st) == Some(i) {
        unsafe {
            if !st.editor_reset.is_null() {
                ShowWindow(st.editor_reset, if saved_nd { SW_SHOW } else { SW_HIDE });
                InvalidateRect(st.editor_reset, std::ptr::null(), 0);
            }
            if !st.editor_restore.is_null() {
                let editing = st.browser.editing == Some(i);
                ShowWindow(
                    st.editor_restore,
                    if editing && draft_diff {
                        SW_SHOW
                    } else {
                        SW_HIDE
                    },
                );
                InvalidateRect(st.editor_restore, std::ptr::null(), 0);
            }
        }
    }
    if let Some(h) = entry_control(st, i) {
        unsafe { InvalidateRect(h, std::ptr::null(), 0) };
    }
}

fn refresh_all_action_buttons(st: &mut State) {
    for i in 0..st.model.entries.len() {
        let saved_nd = st.model.is_saved_non_default(i);
        if let Some(r) = row_of(st, i) {
            unsafe { ShowWindow(r.reset, if saved_nd { SW_SHOW } else { SW_HIDE }) };
        }
    }
    if let Some(i) = preview_entry(st) {
        refresh_action_buttons(st, i);
    }
}

fn style_visible(hwnd: HWND) -> bool {
    if hwnd.is_null() {
        return false;
    }
    (unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32 & WS_VISIBLE as u32) != 0
}

fn invalidate_header(st: &State) {
    if !st.page.is_null() {
        unsafe { InvalidateRect(st.page, std::ptr::null(), 0) };
    }
}

/// Tell accessibility tools the field's description changed (the error text is drawn next to it).
fn announce_error(st: &State, i: usize, _message: &str) {
    if let Some(h) = entry_control(st, i) {
        unsafe {
            windows_sys::Win32::UI::Accessibility::NotifyWinEvent(
                EVENT_OBJECT_DESCRIPTIONCHANGE,
                h,
                OBJID_CLIENT,
                CHILDID_SELF as i32,
            );
        }
    }
}

/// Card geometry shared by the Rules page: text on the left, controls on the right.
struct Geo {
    card: RECT,
    title_rc: RECT,
    desc_rc: RECT,
    ctl: RECT,
    reset: RECT,
    h: i32,
}
fn geo(st: &State, y: i32, desc: &str, ctl_w: i32, reset_w: i32) -> Geo {
    let s = |px: i32| mul(px, st.dpi);
    let margin = page_margin(st);
    let pad = s(if st.narrow { 14 } else { 16 });
    let (l, r) = (margin, (st.page_w - margin).max(margin + s(160)));
    if st.narrow {
        let inner_w = (r - l - 2 * pad).max(s(100));
        let desc_h = if desc.is_empty() {
            0
        } else {
            measure_height(st, st.fonts.small, desc, inner_w)
        };
        let block = s(20) + if desc_h > 0 { s(2) + desc_h } else { 0 };
        let has_row = ctl_w > 0 || reset_w > 0;
        let row_h = if has_row { s(8) + s(36) } else { 0 };
        let h = pad * 2 + block + row_h;
        let top = y + pad;
        let row_y = y + pad + block + s(8);
        let ctl_actual = ctl_w.min(inner_w).max(0);
        let reset_actual = reset_w.min((inner_w - ctl_actual - s(8)).max(0));
        let ctl = rect(r - pad - ctl_actual, row_y, r - pad, row_y + s(36));
        let reset = rect(
            ctl.left - s(8) - reset_actual,
            row_y,
            ctl.left - s(8),
            row_y + s(36),
        );
        return Geo {
            card: rect(l, y, r, y + h),
            title_rc: rect(l + pad, top, l + pad + inner_w, top + s(20)),
            desc_rc: rect(
                l + pad,
                top + s(22),
                l + pad + inner_w,
                top + s(22) + desc_h.max(s(16)),
            ),
            ctl,
            reset,
            h,
        };
    }
    let text_w = (r - l - 2 * pad - ctl_w - reset_w - s(24)).max(s(160));
    let desc_h = if desc.is_empty() {
        0
    } else {
        measure_height(st, st.fonts.small, desc, text_w)
    };
    let block = s(20) + if desc_h > 0 { s(2) + desc_h } else { 0 };
    let h = (pad * 2 + block).max(s(56));
    let top = y + (h - block) / 2;
    let cy = y + (h - s(32)) / 2;
    let ctl = rect(r - pad - ctl_w, cy, r - pad, cy + s(32));
    Geo {
        card: rect(l, y, r, y + h),
        title_rc: rect(l + pad, top, l + pad + text_w, top + s(20)),
        desc_rc: rect(
            l + pad,
            top + s(22),
            l + pad + text_w,
            top + s(22) + desc_h.max(s(16)),
        ),
        reset: rect(ctl.left - s(8) - reset_w, cy, ctl.left - s(8), cy + s(32)),
        ctl,
        h,
    }
}

/// The Rules page: one card per `[[rules]]` row, then the group that adds a new one. Returns the next y.
fn build_rules(st: &mut State, mut y: i32) -> i32 {
    let dpi = st.dpi;
    let s = |px: i32| mul(px, dpi);
    let gap = s(6);
    let body = st.fonts.body;
    let hover_button = |h: HWND| unsafe { SetWindowSubclass(h, Some(hover_proc), 2, 0) };
    let push = |st: &mut State,
                g: &Geo,
                title: &str,
                desc: &str,
                field: bool,
                ctl: HWND,
                reset: HWND,
                err_key: Option<usize>| {
        st.rows.push(Row {
            entry: None,
            err_key,
            card: g.card,
            title: title.into(),
            title_rc: g.title_rc,
            desc: desc.into(),
            desc_rc: g.desc_rc,
            field: field.then_some(g.ctl),
            swatch: false,
            ctl,
            reset,
        });
    };
    let rules = st.model.rules();
    if rules.is_empty() {
        let g = geo(
            st,
            y,
            "No rules yet. Planor tiles every window it can; add a rule to ignore, float or force-tile an app.",
            0,
            0,
        );
        push(
            st,
            &g,
            "No rules",
            "No rules yet. Planor tiles every window it can; add a rule to ignore, float or force-tile an app.",
            false,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            None,
        );
        y += g.h + gap;
    }
    for (n, r) in rules.iter().enumerate() {
        let desc = format!("Matches by {}", r.matcher.key());
        let g = geo(st, y, &desc, s(120), s(84));
        let base = RULE_BASE + n * 4;
        let action = child(
            st,
            "BUTTON",
            "",
            BS_OWNERDRAW as u32 | WS_TABSTOP,
            0,
            g.ctl,
            base,
            body,
        );
        let remove = child(
            st,
            "BUTTON",
            "Remove",
            BS_OWNERDRAW as u32 | WS_TABSTOP,
            0,
            g.reset,
            base + 1,
            body,
        );
        hover_button(action);
        hover_button(remove);
        push(st, &g, &r.value, &desc, false, action, remove, None);
        y += g.h + gap;
    }
    y += s(18);
    // Match by
    let g1 = geo(
        st,
        y,
        "Whether the rule looks at the program's file name or the window's class.",
        s(160),
        0,
    );
    let b1 = child(
        st,
        "BUTTON",
        "",
        BS_OWNERDRAW as u32 | WS_TABSTOP,
        0,
        g1.ctl,
        ADD_BASE,
        body,
    );
    hover_button(b1);
    push(
        st,
        &g1,
        "New rule: match by",
        "Whether the rule looks at the program's file name or the window's class.",
        true,
        b1,
        std::ptr::null_mut(),
        None,
    );
    y += g1.h + gap;
    // Name
    let desc = "For example Taskmgr.exe, or a window class such as Shell_Dialog.";
    let g2 = geo(st, y, desc, s(220), 0);
    let eh = s(20);
    let edit = child(
        st,
        "EDIT",
        "",
        ES_AUTOHSCROLL as u32 | WS_TABSTOP,
        0,
        rect(
            g2.ctl.left + s(12),
            g2.ctl.top + (s(32) - eh) / 2,
            g2.ctl.right - s(12),
            g2.ctl.top + (s(32) - eh) / 2 + eh,
        ),
        ADD_BASE + 1,
        body,
    );
    push(
        st,
        &g2,
        "New rule: name",
        desc,
        true,
        edit,
        std::ptr::null_mut(),
        Some(ADD_ERR),
    );
    y += g2.h + gap;
    // Action
    let g3 = geo(
        st,
        y,
        "Ignore leaves the window alone, Float lets it float above the tiles, Tile always tiles it.",
        s(160),
        0,
    );
    let b3 = child(
        st,
        "BUTTON",
        "",
        BS_OWNERDRAW as u32 | WS_TABSTOP,
        0,
        g3.ctl,
        ADD_BASE + 2,
        body,
    );
    hover_button(b3);
    push(
        st,
        &g3,
        "New rule: action",
        "Ignore leaves the window alone, Float lets it float above the tiles, Tile always tiles it.",
        true,
        b3,
        std::ptr::null_mut(),
        None,
    );
    y += g3.h + gap;
    // Add
    let g4 = geo(st, y, "", s(120), 0);
    let b4 = child(
        st,
        "BUTTON",
        "Add rule",
        BS_OWNERDRAW as u32 | WS_TABSTOP,
        0,
        g4.ctl,
        ADD_BASE + 3,
        body,
    );
    hover_button(b4);
    push(
        st,
        &g4,
        "Add the new rule",
        "",
        false,
        b4,
        std::ptr::null_mut(),
        None,
    );
    y += g4.h + gap;
    y
}

/// The Install page: install or uninstall for this user, autostart, and whether uninstalling keeps settings.
fn build_install(st: &mut State, mut y: i32) -> i32 {
    let dpi = st.dpi;
    let s = |px: i32| mul(px, dpi);
    let gap = s(6);
    let body = st.fonts.body;
    st.install = install_view();
    let b = button_states(&st.install);
    let path = crate::install::installed_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let push = |st: &mut State, g: &Geo, title: &str, desc: &str, ctl: HWND, reset: HWND| {
        st.rows.push(Row {
            entry: None,
            err_key: None,
            card: g.card,
            title: title.into(),
            title_rc: g.title_rc,
            desc: desc.into(),
            desc_rc: g.desc_rc,
            field: None,
            swatch: false,
            ctl,
            reset,
        });
    };
    let hover = |h: HWND| unsafe { SetWindowSubclass(h, Some(hover_proc), 2, 0) };
    let note = if st.install_note.is_empty() {
        String::new()
    } else {
        format!("\n{}", st.install_note)
    };
    let (title, desc) = if st.install.running_installed {
        (
            "Planor is installed".to_string(),
            format!("This copy runs from {path}.{note}"),
        )
    } else if st.install.installed {
        (
            "Planor is installed".to_string(),
            format!("Installed at {path}. Reinstall to update it with this copy.{note}"),
        )
    } else {
        (
            "Install Planor".to_string(),
            format!("Copies Planor to {path} for your user account only, and starts it.{note}"),
        )
    };
    let g = geo(st, y, &desc, s(120), s(100));
    let install = child(
        st,
        "BUTTON",
        b.install_label,
        BS_OWNERDRAW as u32 | WS_TABSTOP,
        0,
        g.ctl,
        INSTALL_BASE,
        body,
    );
    let uninstall = child(
        st,
        "BUTTON",
        "Uninstall",
        BS_OWNERDRAW as u32 | WS_TABSTOP,
        0,
        g.reset,
        INSTALL_BASE + 1,
        body,
    );
    unsafe {
        EnableWindow(install, (b.install_enabled && !st.install_busy) as i32);
        EnableWindow(uninstall, (b.uninstall_enabled && !st.install_busy) as i32);
    }
    hover(install);
    hover(uninstall);
    push(st, &g, &title, &desc, install, uninstall);
    y += g.h + gap;

    let desc = if b.note.is_empty() {
        "Planor starts hidden when you sign in to Windows."
    } else {
        b.note
    };
    let g = geo(st, y, desc, s(92), 0);
    let auto = child(
        st,
        "BUTTON",
        "",
        BS_OWNERDRAW as u32 | WS_TABSTOP,
        0,
        g.ctl,
        INSTALL_BASE + 2,
        body,
    );
    unsafe { EnableWindow(auto, b.autostart_enabled as i32) };
    hover(auto);
    push(
        st,
        &g,
        "Start Planor when I sign in",
        desc,
        auto,
        std::ptr::null_mut(),
    );
    y += g.h + gap;

    let desc = "Uninstalling also deletes planor.toml. Leave this off to keep your settings.";
    let g = geo(st, y, desc, s(92), 0);
    let del = child(
        st,
        "BUTTON",
        "",
        BS_OWNERDRAW as u32 | WS_TABSTOP,
        0,
        g.ctl,
        INSTALL_BASE + 3,
        body,
    );
    hover(del);
    push(
        st,
        &g,
        "Delete my settings when uninstalling",
        desc,
        del,
        std::ptr::null_mut(),
    );
    y + g.h + gap
}

/// Position the page inside the viewport and sync the vertical scrollbar.
/// Returns true when the scrollbar appeared or vanished and so changed the viewport's client
/// width: the page was then built at the old width, and the caller must build it again.
fn apply_scroll(st: &mut State) -> bool {
    unsafe {
        let mut rc: RECT = std::mem::zeroed();
        GetClientRect(st.viewport, &mut rc);
        let view_h = rc.bottom;
        st.scroll = st.scroll.clamp(0, (st.content_h - view_h).max(0));
        SetWindowPos(
            st.page,
            std::ptr::null_mut(),
            0,
            -st.scroll,
            st.page_w,
            st.content_h,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        let info = SCROLLINFO {
            cbSize: std::mem::size_of::<SCROLLINFO>() as u32,
            fMask: SIF_RANGE | SIF_PAGE | SIF_POS,
            nMin: 0,
            nMax: st.content_h,
            nPage: view_h.max(0) as u32,
            nPos: st.scroll,
            nTrackPos: 0,
        };
        SetScrollInfo(st.viewport, SB_VERT, &info, 1);
        let mut vr: RECT = std::mem::zeroed();
        GetClientRect(st.viewport, &mut vr);
        if vr.right == st.page_w {
            return false;
        }
        // The scrollbar took or gave back part of the viewport width: keep the page exactly as
        // wide as the visible viewport and the scroll range right for the new view height.
        st.page_w = vr.right;
        st.scroll = st.scroll.clamp(0, (st.content_h - vr.bottom).max(0));
        SetWindowPos(
            st.page,
            std::ptr::null_mut(),
            0,
            -st.scroll,
            st.page_w,
            st.content_h,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        let info = SCROLLINFO {
            nPos: st.scroll,
            ..info
        };
        SetScrollInfo(st.viewport, SB_VERT, &info, 1);
        true
    }
}

fn layout(st: &mut State) {
    let (w, h) = unsafe {
        let mut rc: RECT = std::mem::zeroed();
        GetClientRect(st.hwnd, &mut rc);
        (rc.right, rc.bottom)
    };
    layout_for(st, w, h);
}

/// Lay out the banner, rail and viewport for a client rectangle of `client_w` x `client_h`
/// pixels at `st.dpi`. The viewport keeps its scrollbar width out of the page width; callers
/// build the page afterwards and `apply_scroll` settles the scrollbar state.
fn layout_for(st: &mut State, client_w: i32, client_h: i32) {
    unsafe {
        let dpi = st.dpi;
        let banner_h = if st.banner_text.is_empty() {
            0
        } else {
            mul(44, dpi)
        };
        let narrow = is_narrow_logical_width(logical_width(client_w, dpi));
        if narrow != st.narrow {
            st.narrow = narrow;
            st.scroll = 0;
        }
        let nav_w = if st.narrow { 0 } else { mul(228, dpi) };
        MoveWindow(
            st.banner,
            mul(16, dpi),
            mul(6, dpi),
            client_w - mul(32, dpi),
            banner_h.max(1) - mul(8, dpi).min(banner_h.max(1) - 1),
            1,
        );
        ShowWindow(st.banner, if banner_h == 0 { SW_HIDE } else { SW_SHOW });
        MoveWindow(st.nav, 0, banner_h, nav_w.max(1), client_h - banner_h, 1);
        ShowWindow(st.nav, if st.narrow { SW_HIDE } else { SW_SHOW });
        MoveWindow(
            st.viewport,
            nav_w,
            banner_h,
            client_w - nav_w,
            client_h - banner_h,
            1,
        );
        let mut vr: RECT = std::mem::zeroed();
        GetClientRect(st.viewport, &mut vr);
        st.page_w = vr.right;
    }
}

/// Scale the fonts to `dpi` (on `WM_DPICHANGED`). The caller lays out and rebuilds the page.
fn set_dpi(st: &mut State, dpi: u32) {
    if dpi == 0 || st.dpi == dpi {
        return;
    }
    st.dpi = dpi;
    unsafe {
        delete_fonts(&st.fonts);
        st.fonts = make_fonts(st.dpi);
        SendMessageW(st.banner, WM_SETFONT, st.fonts.body as usize, 1);
        SendMessageW(st.search_box, WM_SETFONT, st.fonts.body as usize, 1);
    }
}

fn set_banner(st: &mut State, text: &str) {
    if st.banner_text != text {
        st.banner_text = text.to_string();
        set_text(st.banner, text);
        layout(st);
        build_page(st);
    }
}

/// Re-read the motion switches the menu vignettes follow (the saved setting and Windows' animation effects),
/// starting or stopping the 40 ms timer and repainting the vignettes when the answer changed.
fn sync_animations(st: &mut State) {
    let animations = ui_motion_enabled(
        model_bool(&st.model, "animation", "follow_reduced_motion").unwrap_or(true),
        crate::win32::os_animations_enabled(),
    );
    if animations == st.animations {
        return;
    }
    st.animations = animations;
    unsafe {
        if animations {
            if GetForegroundWindow() == st.hwnd {
                SetTimer(st.hwnd, TIMER_ANIM, 40, None);
            }
        } else {
            KillTimer(st.hwnd, TIMER_ANIM);
        }
        InvalidateRect(st.nav, std::ptr::null(), 0);
        let dpi = st.dpi;
        let vr = rect(
            st.page_w - mul(196, dpi),
            mul(16, dpi),
            st.page_w,
            mul(72, dpi),
        );
        InvalidateRect(st.page, &vr, 0);
    }
}

fn refresh_from_disk(st: &mut State) {
    st.blocked = Model::load_error(&st.model.path);
    if st.blocked.is_none() && !st.model.dirty {
        let _ = st.model.reload_from_disk(); // a missing file keeps the in-memory defaults
    }
    st.stamp = stamp_of(&st.model.path);
    st.browser.refresh_results(&st.model);
    sync_animations(st);
    let banner = st
        .blocked
        .as_ref()
        .map(|e| format!("{SYNTAX_ERROR}  ({e})"))
        .unwrap_or_default();
    st.banner_text = String::from("\u{0}"); // force the rebuild below
    set_banner(st, &banner);
}

/// Clock for the vignettes: 0 (a frozen, still picture) while reduced motion is on.
pub fn vignette_clock(elapsed: f32, reduced: bool) -> f32 {
    if reduced { 0.0 } else { elapsed }
}

/// Height fraction (0.25..0.70) of a diagnostics bar; static under reduced motion.
pub fn diagnostic_bar_height(i: usize, t: f32, reduced: bool) -> f32 {
    0.25 + 0.45 * nav_wave(vignette_clock(t, reduced), i as f32 * 0.7)
}

fn start_save_timer(st: &mut State) {
    st.scheduler.touch(Instant::now());
    unsafe { SetTimer(st.hwnd, TIMER_SAVE, 50, None) };
}

fn flush_save(st: &mut State) {
    unsafe { KillTimer(st.hwnd, TIMER_SAVE) };
    if !st.model.dirty {
        return;
    }
    // Never write an entry that has an invalid draft: its pending prefix was cancelled already.
    let invalid: Vec<usize> = st
        .browser
        .errors
        .keys()
        .copied()
        .filter(|&k| k < st.model.entries.len())
        .collect();
    for k in invalid {
        st.model.reject_draft(k);
    }
    if !st.model.dirty {
        return;
    }
    match save_guarded(&mut st.model) {
        Ok(()) => {
            st.stamp = stamp_of(&st.model.path);
            st.last_save_error = None;
            st.reload = ReloadState::Reloading;
            // Canonicalise valid drafts; invalid drafts stay local and visible.
            let keys: Vec<usize> = st.browser.drafts.keys().copied().collect();
            for k in keys {
                if st.browser.errors.contains_key(&k) {
                    continue;
                }
                let text = st.browser.drafts.get(&k).cloned().unwrap_or_default();
                if let Ok(v) = st.model.parse_input(k, &text)
                    && v == st.model.saved_value(k)
                {
                    st.browser.clear_draft(k);
                }
            }
            // Refresh cross-section results from the newly saved values: a successful reset can
            // remove a row from Non-default and select the nearest remaining result.
            let mode = st.browser.mode;
            let old_results = st.browser.results.clone();
            let old_selected = st.browser.selected;
            let old_editing = st.browser.editing;
            let had_results = !old_results.is_empty();
            let mut changed = false;
            if mode == ViewMode::Results || mode == ViewMode::Editor {
                st.browser.refresh_results_after_commit(&st.model);
                changed = st.browser.results != old_results
                    || st.browser.selected != old_selected
                    || st.browser.editing != old_editing;
            }
            if changed {
                build_page(st);
                if mode == ViewMode::Results
                    && old_editing.is_some()
                    && st.browser.editing.is_none()
                {
                    if st.browser.selected.is_some() && !st.results_ctl.is_null() {
                        unsafe { SetFocus(st.results_ctl) };
                    } else {
                        focus_filter_after_empty_results(st);
                    }
                }
            } else {
                refresh_all_action_buttons(st);
                repaint_results_only(st);
                invalidate_header(st);
                if mode == ViewMode::Results && had_results && st.browser.results.is_empty() {
                    focus_filter_after_empty_results(st);
                }
            }
            // The DB commit is complete; tell the daemon on a worker thread and report its answer
            // separately from the commit ("Saved to planor.db" vs "Planor reloaded").
            let hwnd = st.hwnd as usize;
            std::thread::spawn(move || {
                let res = client(&pipe_name(), &Command::Reload)
                    .map(|_| ())
                    .map_err(|e| e.to_string());
                let ok = res.is_ok();
                let err = res.err().unwrap_or_default();
                let ptr = Box::into_raw(Box::new(err));
                unsafe { PostMessageW(hwnd as HWND, WM_RELOAD_DONE, ok as usize, ptr as isize) };
            });
            invalidate_header(st);
        }
        Err(e) => {
            st.last_save_error = Some(e.clone());
            st.reload = ReloadState::Idle;
            // Read back saved values: drop drafts and show the real database state.
            let _ = st.model.reload_from_disk();
            st.browser.drafts.clear();
            st.browser.errors.clear();
            refresh_all_action_buttons(st);
            build_page(st);
            invalidate_header(st);
        }
    }
}

// ---- editing -------------------------------------------------------------------------------------------

fn row_of(st: &State, i: usize) -> Option<&Row> {
    st.rows.iter().find(|r| r.entry == Some(i))
}
fn repaint_row(st: &State, i: usize) {
    if let Some(r) = row_of(st, i) {
        unsafe {
            InvalidateRect(st.page, &r.card, 0);
            for h in [r.ctl, r.reset] {
                InvalidateRect(h, std::ptr::null(), 0);
            }
        }
    } else if st.browser.editing == Some(i) {
        invalidate_header(st);
        if !st.editor_ctl.is_null() {
            unsafe { InvalidateRect(st.editor_ctl, std::ptr::null(), 0) };
        }
    }
    if !st.results_ctl.is_null() {
        unsafe { InvalidateRect(st.results_ctl, std::ptr::null(), 0) };
    }
}

fn change(st: &mut State, i: usize, v: toml::Value) {
    st.browser.clear_draft(i);
    match apply_change(&mut st.model, i, v) {
        Ok(()) => {
            st.browser.clear_error(i);
            st.last_save_error = None;
            let e = &st.model.entries[i];
            let video_warning_changed = e.section == "diagnostics"
                && matches!(e.key.as_str(), "enabled" | "video_recorder_enabled");
            if e.section == "diagnostics" {
                st.warning_note = video_warning_for_change(&st.model, i, &st.model.value(i));
            }
            refresh_action_buttons(st, i);
            sync_animations(st);
            start_save_timer(st);
            if video_warning_changed && st.browser.mode == ViewMode::Sections {
                build_page(st);
                return;
            }
        }
        Err(e) => {
            st.model.reject_draft(i);
            st.browser.errors.insert(i, e.clone());
            announce_error(st, i, &e);
            refresh_action_buttons(st, i);
        }
    }
    repaint_row(st, i);
    invalidate_header(st);
}

/// A text-like field changed (number, colour, hotkey, text, list). Invalid text cancels a pending
/// valid prefix for this key only and never cancels saves of unrelated keys.
fn text_edited(st: &mut State, i: usize, text: String) {
    st.browser.record_draft(i, text.clone());
    let parsed = st.model.parse_input(i, &text);
    match parsed {
        Ok(v) => match apply_change(&mut st.model, i, v) {
            Ok(()) => {
                st.browser.clear_error(i);
                st.last_save_error = None;
                if st.model.entries[i].section == "diagnostics" {
                    st.warning_note = video_warning_for_change(&st.model, i, &st.model.value(i));
                }
                refresh_action_buttons(st, i);
                sync_animations(st);
                start_save_timer(st);
            }
            Err(e) => {
                st.model.reject_draft(i);
                st.browser.errors.insert(i, e.clone());
                announce_error(st, i, &e);
                refresh_action_buttons(st, i);
            }
        },
        Err(e) => {
            st.model.reject_draft(i);
            st.browser.errors.insert(i, e.clone());
            announce_error(st, i, &e);
            refresh_action_buttons(st, i);
        }
    }
    repaint_row(st, i);
    invalidate_header(st);
}

fn reset_entry(st: &mut State, i: usize) {
    if i >= st.model.entries.len() {
        return;
    }
    st.browser.clear_draft(i);
    st.browser.clear_error(i);
    let default = st.model.entries[i].default.clone();
    change(st, i, default);
    build_page(st);
}

/// Esc or Restore: discard the draft and return to the last saved value.
fn restore_entry(st: &mut State, i: usize) {
    if i >= st.model.entries.len() {
        return;
    }
    st.browser.clear_draft(i);
    st.browser.clear_error(i);
    st.model.restore_saved(i);
    if st.model.entries[i].section == "diagnostics" {
        st.warning_note = video_warning_for_change(&st.model, i, &st.model.value(i));
    }
    refresh_action_buttons(st, i);
    sync_animations(st);
    build_page(st);
}

fn draft_display_text(st: &State, i: usize) -> String {
    let raw = st.browser.drafts.get(&i).cloned().unwrap_or_default();
    if raw.trim().is_empty() {
        return "(empty)".into();
    }
    let unit = crate::settings_model::unit_for(&st.model.entries[i].key);
    format!("{raw}{unit}")
}

/// Show the items in a menu under the button (the current one ticked) and return the index picked.
fn popup(owner: HWND, button: HWND, items: &[&str], current: Option<usize>) -> Option<usize> {
    unsafe {
        let menu = CreatePopupMenu();
        for (n, item) in items.iter().enumerate() {
            let flags = MF_STRING | if current == Some(n) { MF_CHECKED } else { 0 };
            AppendMenuW(menu, flags, n + 1, wide(item).as_ptr());
        }
        let mut rc: RECT = std::mem::zeroed();
        GetClientRect(button, &mut rc);
        let mut at = POINT { x: 0, y: rc.bottom };
        ClientToScreen(button, &mut at);
        let picked = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN | TPM_TOPALIGN,
            at.x,
            at.y + 2,
            0,
            owner,
            std::ptr::null(),
        );
        DestroyMenu(menu);
        (picked > 0).then(|| picked as usize - 1)
    }
}

fn choose(st: &mut State, i: usize, choices: &'static [&'static str]) {
    let Some(ctl) = entry_control(st, i) else {
        return;
    };
    let current = st.model.value(i);
    let at = choices.iter().position(|c| current.as_str() == Some(c));
    let picked = popup(st.hwnd, ctl, choices, at); // modal: other messages run meanwhile, so re-take the state after it
    if let Some(n) = picked {
        let st = state();
        change(st, i, toml::Value::String(choices[n].to_string()));
    }
}

fn menu_command(st: &mut State) {
    let labels: Vec<String> = st.pages.iter().map(|p| label_for(p)).collect();
    let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    let button = if !st.menu_btn.is_null() {
        st.menu_btn
    } else {
        st.hwnd
    };
    let current = Some(st.selected);
    if let Some(n) = popup(st.hwnd, button, &refs, current) {
        let st = state();
        select_page(st, n);
    }
}

fn set_search_text_quiet(st: &mut State, text: &str) {
    st.quiet = true;
    if !st.search_box.is_null() {
        set_text(st.search_box, text);
    }
    st.quiet = false;
}

fn apply_search_query(st: &mut State, query: String) {
    let page = st.selected;
    st.browser.set_query(&st.model, query, page);
    st.warning_note = None;
    st.scroll = if st.browser.mode == ViewMode::Sections {
        st.scroll
    } else {
        0
    };
    build_page(st);
    if !st.search_box.is_null() && unsafe { IsWindowVisible(st.search_box) } != 0 {
        unsafe { SetFocus(st.search_box) };
    }
}

fn clear_search_and_filter(st: &mut State) {
    let page = st.browser.back_to_sections();
    if page < st.pages.len() {
        st.selected = page;
    }
    set_search_text_quiet(st, "");
    st.warning_note = None;
    st.scroll = 0;
    build_page(st);
}

fn back_to_previous_section_action(st: &mut State) {
    clear_search_and_filter(st);
}

fn set_filter_from_click(st: &mut State, non_default: bool) {
    if st.browser.mode == ViewMode::Editor {
        return;
    }
    let page = st.selected;
    st.browser.set_filter(&st.model, non_default, page);
    st.warning_note = None;
    build_page(st);
}

fn focus_search(st: &mut State) {
    if st.narrow && st.browser.mode == ViewMode::Editor {
        let scroll = st.browser.back_to_results(true, st.scroll);
        st.scroll = scroll;
        build_page(st);
    }
    if !st.search_box.is_null() && unsafe { IsWindowVisible(st.search_box) } != 0 {
        unsafe {
            SetFocus(st.search_box);
            SendMessageW(st.search_box, EM_SETSEL, 0, -1);
        }
    }
}

fn focus_editor_field(st: &State) {
    if !st.editor_ctl.is_null() {
        unsafe {
            SetFocus(st.editor_ctl);
            if is_edit(st.editor_ctl) {
                SendMessageW(st.editor_ctl, EM_SETSEL, 0, -1);
            }
        }
    }
}

fn open_editor_action(st: &mut State, entry: usize) {
    if entry >= st.model.entries.len() {
        return;
    }
    let scroll = st.browser.enter_editor(entry, st.narrow, st.scroll);
    st.scroll = scroll;
    build_page(st);
    focus_editor_field(st);
}

fn focus_filter_after_empty_results(st: &mut State) {
    if st.browser.mode != ViewMode::Results || !st.browser.results.is_empty() {
        return;
    }
    let id = if st.browser.non_default {
        FILTER_ND_ID
    } else {
        FILTER_ALL_ID
    };
    let h = unsafe { GetDlgItem(st.page, id as i32) };
    if !h.is_null() && style_visible(h) {
        unsafe { SetFocus(h) };
    }
}

fn back_to_results_action(st: &mut State) {
    let scroll = st.browser.back_to_results(st.narrow, st.scroll);
    st.scroll = scroll;
    build_page(st);
    if st.browser.selected.is_some() && !st.results_ctl.is_null() {
        unsafe { SetFocus(st.results_ctl) };
    } else {
        focus_filter_after_empty_results(st);
    }
}

fn show_in_section(st: &mut State, entry: usize) {
    if entry >= st.model.entries.len() {
        return;
    }
    let section = st.model.entries[entry].section.clone();
    if let Some(pos) = st.pages.iter().position(|p| *p == section) {
        st.selected = pos;
    }
    st.browser.query.clear();
    st.browser.non_default = false;
    st.browser.editing = None;
    st.browser.mode = ViewMode::Sections;
    set_search_text_quiet(st, "");
    st.warning_note = None;
    st.scroll = 0;
    build_page(st);
    if let Some(r) = row_of(st, entry) {
        let (ctl, card) = (r.ctl, r.card);
        if !ctl.is_null() {
            unsafe { SetFocus(ctl) };
        }
        ensure_page_visible(st, card.top, card.bottom);
    }
    unsafe { InvalidateRect(st.nav, std::ptr::null(), 0) };
}

fn ensure_page_visible(st: &mut State, top: i32, bottom: i32) {
    let mut vr: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetClientRect(st.viewport, &mut vr) };
    let view_h = vr.bottom;
    let mut next = st.scroll;
    if top - next < 0 {
        next = top;
    } else if bottom - next > view_h {
        next = bottom - view_h;
    }
    if next != st.scroll {
        st.scroll = next.max(0);
        apply_scroll(st);
        unsafe {
            RedrawWindow(
                st.viewport,
                std::ptr::null(),
                std::ptr::null_mut(),
                RDW_INVALIDATE | RDW_UPDATENOW,
            )
        };
    }
}

fn result_row_bounds(st: &State, idx: usize) -> (i32, i32) {
    let s = |px: i32| mul(px, st.dpi);
    if st.narrow {
        let stride = s(148) + s(10);
        let top = st.results_rect.top + idx as i32 * stride;
        (top, top + s(148))
    } else {
        let top = st.results_rect.top + s(42) + idx as i32 * s(64);
        (top, top + s(58))
    }
}

fn ensure_selected_visible(st: &mut State) {
    if st.browser.mode != ViewMode::Results {
        return;
    }
    let Some(entry) = st.browser.selected else {
        return;
    };
    let Some(idx) = st.browser.results.iter().position(|&e| e == entry) else {
        return;
    };
    let (top, bottom) = result_row_bounds(st, idx);
    ensure_page_visible(st, top, bottom);
}

fn result_row_at(st: &State, y: i32) -> Option<usize> {
    if st.browser.results.is_empty() || y < 0 {
        return None;
    }
    let s = |px: i32| mul(px, st.dpi);
    if st.narrow {
        let stride = s(148) + s(10);
        let idx = (y / stride) as usize;
        if idx >= st.browser.results.len() {
            return None;
        }
        let rel = y - idx as i32 * stride;
        (rel <= s(148)).then(|| st.browser.results[idx])
    } else {
        let header = s(42);
        if y < header {
            return None;
        }
        let rel = y - header;
        let idx = (rel / s(64)) as usize;
        if idx >= st.browser.results.len() {
            return None;
        }
        let within = rel - idx as i32 * s(64);
        (within <= s(58)).then(|| st.browser.results[idx])
    }
}

fn repaint_results_only(st: &State) {
    if !st.results_ctl.is_null() {
        unsafe { InvalidateRect(st.results_ctl, std::ptr::null(), 0) };
    }
}

fn move_selection(st: &mut State, delta: i32) {
    let old_editing = st.browser.editing;
    let old_selected = st.browser.selected;
    if !st.browser.select_delta(delta) {
        return;
    }
    if st.browser.selected != old_selected
        && st.browser.editing.is_some()
        && st.browser.editing != st.browser.selected
    {
        st.browser.editing = None;
    }
    if st.browser.editing != old_editing {
        build_page(st);
    } else {
        refresh_all_action_buttons(st);
        repaint_results_only(st);
        invalidate_header(st);
    }
    ensure_selected_visible(st);
}

fn select_result_entry(st: &mut State, entry: usize, from_list: bool) {
    let old_editing = st.browser.editing;
    if !st.browser.select_entry(entry) {
        if from_list && !st.results_ctl.is_null() {
            unsafe { SetFocus(st.results_ctl) };
        }
        return;
    }
    if st.browser.editing.is_some() && st.browser.editing != Some(entry) {
        st.browser.editing = None;
    }
    if st.browser.editing != old_editing {
        build_page(st);
    } else {
        refresh_all_action_buttons(st);
        repaint_results_only(st);
        invalidate_header(st);
    }
    if from_list && !st.results_ctl.is_null() {
        unsafe { SetFocus(st.results_ctl) };
    }
}

fn matcher_names() -> [&'static str; 2] {
    ["Process", "Class"]
}
fn action_names() -> [&'static str; 3] {
    ["Ignore", "Float", "Tile"]
}
fn matcher_at(n: usize) -> crate::settings_model::RuleMatch {
    if n == 0 {
        crate::settings_model::RuleMatch::Process
    } else {
        crate::settings_model::RuleMatch::Class
    }
}

fn rules_change(st: &mut State, rules: Vec<crate::settings_model::Rule>) {
    match apply_rules(&mut st.model, &rules) {
        Ok(()) => {
            st.browser.errors.remove(&ADD_ERR);
            start_save_timer(st);
        }
        Err(e) => {
            st.browser.errors.insert(ADD_ERR, e);
        }
    }
    build_page(st);
}

/// Clicks on the Rules page: change a rule's action, remove it, or fill in and add a new one.
fn rules_command(st: &mut State, id: usize, code: u32) {
    use crate::settings_model::{Rule, RuleAction};
    if code != BN_CLICKED {
        return;
    }
    let page = st.page;
    let item = |id: usize| unsafe { GetDlgItem(page, id as i32) };
    if id >= ADD_BASE {
        match id - ADD_BASE {
            0 => {
                let cur = (st.new_matcher == crate::settings_model::RuleMatch::Class) as usize;
                if let Some(n) = popup(st.hwnd, item(id), &matcher_names(), Some(cur)) {
                    let st = state();
                    st.new_matcher = matcher_at(n);
                    unsafe { InvalidateRect(item(id), std::ptr::null(), 0) };
                }
            }
            2 => {
                let cur = RuleAction::ALL.iter().position(|a| *a == st.new_action);
                if let Some(n) = popup(st.hwnd, item(id), &action_names(), cur) {
                    let st = state();
                    st.new_action = RuleAction::ALL[n];
                    unsafe { InvalidateRect(item(id), std::ptr::null(), 0) };
                }
            }
            3 => {
                let name = text_of(item(ADD_BASE + 1)).trim().to_string();
                if name.is_empty() {
                    st.browser.errors.insert(
                        ADD_ERR,
                        "Type the process name (like Taskmgr.exe) or window class first.".into(),
                    );
                    build_page(st);
                    return;
                }
                let mut rules = st.model.rules();
                rules.push(Rule {
                    matcher: st.new_matcher,
                    value: name,
                    action: st.new_action,
                });
                rules_change(st, rules);
            }
            _ => (),
        }
    } else {
        let (n, slot) = ((id - RULE_BASE) / 4, (id - RULE_BASE) % 4);
        let mut rules = st.model.rules();
        if n >= rules.len() {
            return;
        }
        if slot == 1 {
            rules.remove(n);
            rules_change(st, rules);
        } else if slot == 0 {
            let cur = RuleAction::ALL.iter().position(|a| *a == rules[n].action);
            if let Some(pick) = popup(st.hwnd, item(id), &action_names(), cur) {
                let st = state();
                rules[n].action = RuleAction::ALL[pick];
                rules_change(st, rules);
            }
        }
    }
}

/// Run `job` on a worker thread and post its outcome to the window as `msg` (`wp` 1 = ok, `lp` = Box<String>).
fn run_job(
    st: &mut State,
    msg: u32,
    job: impl FnOnce() -> std::result::Result<String, String> + Send + 'static,
) {
    st.install_busy = true;
    build_page(st);
    let hwnd = st.hwnd as usize;
    std::thread::spawn(move || {
        let outcome = job();
        let ok = outcome.is_ok();
        let text = Box::into_raw(Box::new(outcome.unwrap_or_else(|e| e)));
        unsafe { PostMessageW(hwnd as HWND, msg, ok as usize, text as isize) };
    });
}

/// Clicks on the Install page.
fn install_command(st: &mut State, id: usize, code: u32) {
    if code != BN_CLICKED || st.install_busy {
        return;
    }
    match id - INSTALL_BASE {
        0 => {
            st.install_note = "Installing...".into();
            run_job(st, WM_INSTALL_DONE, || {
                crate::install::install()
                    .map(|p| p.display().to_string())
                    .map_err(|e| e.to_string())
            });
        }
        1 => {
            let owner = st.hwnd; // the confirmation is modal: re-take the state after it
            let asked = unsafe {
                MessageBoxW(
                    owner,
                    wide("Uninstall Planor? Your windows go back to normal and Planor stops starting at sign-in.").as_ptr(),
                    wide("Uninstall Planor").as_ptr(),
                    MB_OKCANCEL | MB_ICONWARNING,
                )
            };
            let st = state();
            if asked == IDOK {
                let delete = st.delete_config;
                st.install_note = "Uninstalling...".into();
                run_job(st, WM_UNINSTALL_DONE, move || {
                    crate::install::uninstall(delete)
                        .map(|_| String::new())
                        .map_err(|e| e.to_string())
                });
            }
        }
        2 => {
            if let Err(e) = crate::install::set_autostart(!st.install.autostart) {
                st.install_note = e.to_string();
            } else {
                st.install_note.clear();
            }
            build_page(st);
        }
        _ => {
            st.delete_config = !st.delete_config;
            let item = unsafe { GetDlgItem(st.page, id as i32) };
            unsafe { InvalidateRect(item, std::ptr::null(), 0) };
        }
    }
}

/// An install or uninstall job finished. After a successful install this window (the old copy) closes and
/// the installed copy opens Settings, where autostart is available.
fn job_done(st: &mut State, msg: u32, ok: bool, text: String) {
    st.install_busy = false;
    if !ok {
        st.install_note = text;
        build_page(st);
        return;
    }
    if msg == WM_INSTALL_DONE {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("cmd")
            .raw_arg(format!("/c ping -n 2 127.0.0.1 >nul & \"{text}\" settings"))
            .creation_flags(0x0800_0000)
            .spawn();
    }
    unsafe { PostMessageW(st.hwnd, WM_CLOSE, 0, 0) };
}

fn build_diagnostics_db_card(st: &mut State, y: i32) -> i32 {
    let dpi = st.dpi;
    let s = |px: i32| mul(px, dpi);
    let body = st.fonts.body;
    let db_path = st.model.path.clone();
    let stats_line = match crate::db::build_summary(&db_path) {
        Ok(sum) => format!(
            "{} ({:.2} MB) — {} sessions, {} notes, {} incidents, {} video frames",
            db_path.display(),
            sum.size_bytes as f64 / (1024.0 * 1024.0),
            sum.sessions,
            sum.notes,
            sum.incidents,
            sum.video_frames,
        ),
        Err(_) => format!("{}", db_path.display()),
    };
    let desc = if st.db_note.is_empty() {
        format!(
            "{stats_line}\nExport creates a clean standalone copy. Import replaces the active database and reloads Planor."
        )
    } else {
        format!("{stats_line}\n{}", st.db_note)
    };
    let g = geo(st, y, &desc, s(128), s(128));
    let export_btn = child(
        st,
        "BUTTON",
        "Export DB...",
        BS_OWNERDRAW as u32 | WS_TABSTOP,
        0,
        g.ctl,
        DB_BASE,
        body,
    );
    let import_btn = child(
        st,
        "BUTTON",
        "Import DB...",
        BS_OWNERDRAW as u32 | WS_TABSTOP,
        0,
        g.reset,
        DB_BASE + 1,
        body,
    );
    unsafe {
        SetWindowSubclass(export_btn, Some(hover_proc), 2, 0);
        SetWindowSubclass(import_btn, Some(hover_proc), 2, 0);
    }
    st.rows.push(Row {
        entry: None,
        err_key: None,
        card: g.card,
        title: "Portable SQLite database".into(),
        title_rc: g.title_rc,
        desc,
        desc_rc: g.desc_rc,
        field: None,
        swatch: false,
        ctl: export_btn,
        reset: import_btn,
    });
    g.card.bottom + s(6)
}

fn db_command(st: &mut State, id: usize, code: u32) {
    if code != BN_CLICKED {
        return;
    }
    let owner = st.hwnd;
    match id - DB_BASE {
        0 => {
            if let Some(dest) = crate::tray::pick_export_db_path(owner) {
                let st = state();
                let cmd = crate::Command::Db {
                    action: crate::DbAction::Export { dest: dest.clone() },
                };
                let res: std::result::Result<String, String> =
                    crate::client(&crate::pipe_name(), &cmd)
                        .map_err(|e| e.to_string())
                        .or_else(|_| {
                            crate::db::export_db_file(&st.model.path, &dest)
                                .map(|()| format!("exported {}", dest.display()))
                        });
                st.db_note = match res {
                    Ok(_) => format!("Exported database to {}", dest.display()),
                    Err(e) => format!("Export failed: {e}"),
                };
                build_page(st);
            }
        }
        _ => {
            if let Some(src) = crate::tray::pick_import_db_path(owner) {
                let asked = unsafe {
                    MessageBoxW(
                        owner,
                        wide("Import this database? It will replace your active planor.db (settings, notes, traces, and frames) and reload Planor.").as_ptr(),
                        wide("Import Planor Database").as_ptr(),
                        MB_OKCANCEL | MB_ICONWARNING,
                    )
                };
                if asked == IDOK {
                    let st = state();
                    let cmd = crate::Command::Db {
                        action: crate::DbAction::Import { src: src.clone() },
                    };
                    let res: std::result::Result<String, String> =
                        crate::client(&crate::pipe_name(), &cmd)
                            .map_err(|e| e.to_string())
                            .or_else(|_| {
                                crate::db::import_db_file_offline(&st.model.path, &src)
                                    .map(|()| format!("imported {}", src.display()))
                            });
                    match res {
                        Ok(_) => {
                            let _ = st.model.reload_from_disk();
                            st.db_note = format!("Imported database from {}", src.display());
                        }
                        Err(e) => {
                            st.db_note = format!("Import failed: {e}");
                        }
                    }
                    build_page(st);
                }
            }
        }
    }
}

fn paint_db(st: &State, c: &Canvas, rc: RECT, id: usize, hot: bool) {
    match id - DB_BASE {
        0 => paint_text_button(st, c, rc, "Export DB...", hot, true),
        _ => paint_text_button(st, c, rc, "Import DB...", hot, false),
    }
}

/// Single-line title for a saved note card.
pub fn format_note_title(text: &str) -> String {
    let cleaned = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        "(empty note)".into()
    } else {
        cleaned
    }
}

/// Concise metadata line shown under a saved note's text.
pub fn format_note_meta(n: &crate::db::NoteRow) -> String {
    let mut parts = vec![format!("#{}", n.id)];
    let ts = n.created_local.trim();
    if !ts.is_empty() {
        let short = ts.get(..16).unwrap_or(ts);
        parts.push(short.to_string());
    }
    if n.has_screenshot {
        parts.push("screenshot".into());
    }
    if n.trace_count > 0 {
        parts.push(format!(
            "{} {}",
            n.trace_count,
            if n.trace_count == 1 {
                "trace"
            } else {
                "traces"
            }
        ));
    }
    if n.mark_count > 0 {
        parts.push(format!(
            "{} {}",
            n.mark_count,
            if n.mark_count == 1 { "mark" } else { "marks" }
        ));
    }
    if n.video_frame_count > 0 {
        parts.push(format!(
            "{} {}",
            n.video_frame_count,
            if n.video_frame_count == 1 {
                "video frame"
            } else {
                "video frames"
            }
        ));
    }
    parts.join(" \u{00B7} ")
}

/// Summary text for the Notes page header card.
pub fn format_notes_summary(total: usize, shown: usize) -> String {
    if total == 0 {
        "No saved notes. Press Win+W while Planor is running to save a diagnostic note with a screenshot and trace window.".into()
    } else if total > shown {
        format!(
            "Showing newest {shown} of {total} saved notes. Removing a note deletes it and unpins its linked diagnostic evidence."
        )
    } else {
        format!(
            "{total} saved {}. Removing a note deletes it and unpins its linked diagnostic evidence.",
            if total == 1 { "note" } else { "notes" }
        )
    }
}

/// The Notes page: summary card with "Remove all" plus one card per saved Win+W note with "Remove".
fn build_notes(st: &mut State, mut y: i32) -> i32 {
    let dpi = st.dpi;
    let s = |px: i32| mul(px, dpi);
    let gap = s(6);
    let body = st.fonts.body;
    let hover_button = |h: HWND| unsafe { SetWindowSubclass(h, Some(hover_proc), 2, 0) };

    let load_err = match crate::db::list_notes_page(&st.model.path, NOTES_PAGE_LIMIT) {
        Ok(page) => {
            st.notes_total = page.total;
            st.notes = page.notes;
            None
        }
        Err(e) => {
            st.notes_total = 0;
            st.notes.clear();
            Some(e.to_string())
        }
    };

    let header_title = if st.notes_total == 0 {
        "Saved notes".to_string()
    } else {
        format!("Saved notes ({})", st.notes_total)
    };
    let mut header_desc = match load_err {
        Some(e) => format!("Could not load notes from {}: {e}", st.model.path.display()),
        None => format_notes_summary(st.notes_total, st.notes.len()),
    };
    if !st.notes_note.is_empty() {
        header_desc.push('\n');
        header_desc.push_str(&st.notes_note);
    }

    let clear_w = if st.notes_total > 0 { s(110) } else { 0 };
    let gh = geo(st, y, &header_desc, clear_w, 0);
    let clear_btn = if st.notes_total > 0 {
        let b = child(
            st,
            "BUTTON",
            "Remove all",
            BS_OWNERDRAW as u32 | WS_TABSTOP,
            0,
            gh.ctl,
            NOTE_CLEAR_ID,
            body,
        );
        hover_button(b);
        b
    } else {
        std::ptr::null_mut()
    };
    st.rows.push(Row {
        entry: None,
        err_key: None,
        card: gh.card,
        title: header_title,
        title_rc: gh.title_rc,
        desc: header_desc,
        desc_rc: gh.desc_rc,
        field: None,
        swatch: false,
        ctl: clear_btn,
        reset: std::ptr::null_mut(),
    });
    y += gh.h + gap;

    let notes = st.notes.clone();
    for (idx, note) in notes.iter().enumerate() {
        let title = format_note_title(&note.text);
        let desc = format_note_meta(note);
        let g = geo(st, y, &desc, s(84), 0);
        let remove = child(
            st,
            "BUTTON",
            "Remove",
            BS_OWNERDRAW as u32 | WS_TABSTOP,
            0,
            g.ctl,
            NOTE_BASE + idx,
            body,
        );
        hover_button(remove);
        st.rows.push(Row {
            entry: None,
            err_key: None,
            card: g.card,
            title,
            title_rc: g.title_rc,
            desc,
            desc_rc: g.desc_rc,
            field: None,
            swatch: false,
            ctl: remove,
            reset: std::ptr::null_mut(),
        });
        y += g.h + gap;
    }
    y
}

fn notes_command(st: &mut State, id: usize, code: u32) {
    if code != BN_CLICKED {
        return;
    }
    if id == NOTE_CLEAR_ID {
        let total = st.notes_total;
        if total == 0 {
            return;
        }
        let owner = st.hwnd;
        let prompt = format!(
            "Remove all {total} saved {} and their linked diagnostic snapshots? This cannot be undone.",
            if total == 1 { "note" } else { "notes" }
        );
        let asked = unsafe {
            MessageBoxW(
                owner,
                wide(&prompt).as_ptr(),
                wide("Remove All Notes").as_ptr(),
                MB_OKCANCEL | MB_ICONWARNING,
            )
        };
        let st = state();
        if asked != IDOK {
            return;
        }
        let cmd = crate::Command::Db {
            action: crate::DbAction::ClearNotes,
        };
        let res: std::result::Result<String, String> = crate::client(&crate::pipe_name(), &cmd)
            .map_err(|e| e.to_string())
            .or_else(|_| {
                crate::db::delete_all_notes_offline(&st.model.path)
                    .map(|stats| format!("removed {}", stats.notes_deleted))
            });
        st.notes_note = match res {
            Ok(_) => format!(
                "Removed all {total} saved {}.",
                if total == 1 { "note" } else { "notes" }
            ),
            Err(e) => format!("Remove failed: {e}"),
        };
        build_page(st);
        return;
    }

    let idx = id - NOTE_BASE;
    let Some(note) = st.notes.get(idx).cloned() else {
        return;
    };
    let cmd = crate::Command::Db {
        action: crate::DbAction::DeleteNote { id: note.id },
    };
    let res: std::result::Result<String, String> = crate::client(&crate::pipe_name(), &cmd)
        .map_err(|e| e.to_string())
        .or_else(|_| {
            crate::db::delete_note_offline(&st.model.path, note.id)
                .map(|stats| format!("removed {}", stats.notes_deleted))
        });
    st.notes_note = match res {
        Ok(_) => format!("Removed note #{}.", note.id),
        Err(e) => format!("Remove failed: {e}"),
    };
    build_page(st);
}

fn paint_notes(st: &State, c: &Canvas, rc: RECT, id: usize, hot: bool) {
    if id == NOTE_CLEAR_ID {
        paint_text_button(st, c, rc, "Remove all", hot, false);
    } else {
        paint_text_button(st, c, rc, "Remove", hot, false);
    }
}

/// The entry currently shown in the right editor panel or narrow editor page.
fn editor_entry(st: &State) -> Option<usize> {
    st.browser.editing.or(st.browser.selected)
}

/// Clicks and edits in the right editor panel (desktop) or the narrow editor page.
fn editor_command(st: &mut State, id: usize, code: u32) {
    if st.quiet {
        return;
    }
    let Some(entry) = editor_entry(st) else {
        return;
    };
    match id - EDITOR_BASE {
        0 => match control_for(&st.model.entries[entry]) {
            Control::Check if code == BN_CLICKED => {
                let on = st.model.value(entry).as_bool() == Some(true);
                change(st, entry, toml::Value::Boolean(!on));
            }
            Control::Choice(choices) if code == BN_CLICKED => choose(st, entry, choices),
            Control::Check | Control::Choice(_) => (),
            _ => {
                let ctl = st.editor_ctl;
                if ctl.is_null() {
                    return;
                }
                if code == EN_CHANGE {
                    text_edited(st, entry, text_of(ctl));
                } else if code == EN_SETFOCUS || code == EN_KILLFOCUS {
                    repaint_row(st, entry);
                }
            }
        },
        1 if code == BN_CLICKED => reset_entry(st, entry),
        2 if code == BN_CLICKED => restore_entry(st, entry),
        3 if code == BN_CLICKED => show_in_section(st, entry),
        4 if code == BN_CLICKED => back_to_results_action(st),
        5 if code == BN_CLICKED => open_editor_action(st, entry),
        _ => (),
    }
}

fn row_command(st: &mut State, id: usize, code: u32) {
    if id == SEARCH_ID {
        if code == EN_CHANGE && !st.quiet && !st.search_box.is_null() {
            let text = text_of(st.search_box);
            if text != st.browser.query {
                apply_search_query(st, text);
            }
        }
        return;
    }
    if id == MENU_ID {
        if code == BN_CLICKED {
            menu_command(st);
        }
        return;
    }
    if id == FILTER_ALL_ID || id == FILTER_ND_ID {
        if code == BN_CLICKED {
            set_filter_from_click(st, id == FILTER_ND_ID);
        }
        return;
    }
    if id >= EDITOR_BASE {
        editor_command(st, id, code);
        return;
    }
    if st.quiet || id < ROW_BASE {
        return;
    }
    if id >= NOTE_CLEAR_ID {
        notes_command(st, id, code);
        return;
    }
    if id >= DB_BASE {
        db_command(st, id, code);
        return;
    }
    if id >= INSTALL_BASE {
        install_command(st, id, code);
        return;
    }
    if id >= RULE_BASE {
        rules_command(st, id, code);
        return;
    }
    let (i, slot) = ((id - ROW_BASE) / 4, (id - ROW_BASE) % 4);
    if i >= st.model.entries.len() {
        return;
    }
    if slot == 1 && code == BN_CLICKED {
        reset_entry(st, i);
        return;
    }
    if slot != 0 {
        return;
    }
    match control_for(&st.model.entries[i]) {
        Control::Check if code == BN_CLICKED => {
            let on = st.model.value(i).as_bool() == Some(true);
            change(st, i, toml::Value::Boolean(!on));
        }
        Control::Choice(choices) if code == BN_CLICKED => choose(st, i, choices),
        Control::Number { .. }
        | Control::Color
        | Control::Hotkey
        | Control::Text
        | Control::List => {
            let Some(ctl) = row_of(st, i).map(|r| r.ctl) else {
                return;
            };
            if code == EN_CHANGE {
                text_edited(st, i, text_of(ctl));
            } else if code == EN_SETFOCUS || code == EN_KILLFOCUS {
                repaint_row(st, i);
            }
        }
        _ => (),
    }
}

fn select_page(st: &mut State, at: usize) {
    if at < st.pages.len() && (at != st.selected || st.browser.mode != ViewMode::Sections) {
        st.selected = at;
        st.scroll = 0;
        st.ambient = Instant::now();
        st.browser.query.clear();
        st.browser.non_default = false;
        st.browser.editing = None;
        st.browser.mode = ViewMode::Sections;
        st.warning_note = None;
        set_search_text_quiet(st, "");
        build_page(st);
        unsafe { InvalidateRect(st.nav, std::ptr::null(), 0) };
    }
}

fn retheme(st: &mut State) {
    st.dark = theme::system_is_dark();
    st.pal = theme::palette(st.dark);
    st.accent = accent_for(st.dark);
    unsafe {
        DeleteObject(st.brushes.bg as HGDIOBJ);
        DeleteObject(st.brushes.field as HGDIOBJ);
    }
    st.brushes = make_brushes(&st.pal);
    theme::apply_window(st.hwnd, st.dark);
    theme::apply_control(st.viewport, st.dark);
    build_page(st);
    unsafe { InvalidateRect(st.hwnd, std::ptr::null(), 1) };
    unsafe { InvalidateRect(st.nav, std::ptr::null(), 1) };
}

// ---- painting ------------------------------------------------------------------------------------------

fn is_edit(h: HWND) -> bool {
    let mut buf = [0u16; 16];
    let n = unsafe { GetClassNameW(h, buf.as_mut_ptr(), 16) }.max(0) as usize;
    String::from_utf16_lossy(&buf[..n]).eq_ignore_ascii_case("EDIT")
}

/// #202: a restrained animated vector vignette for a Settings page (sidebar menu and page header).
/// It needs no asset files, stays cheap on slow laptops, and is a clear static picture under
/// reduced motion. Accessible text labels are always kept beside it.
fn paint_vignette(st: &State, c: &Canvas, page: &str, r: RECT) {
    let (pal, accent) = (st.pal, st.accent);
    let w = (r.right - r.left) as f32;
    let h = (r.bottom - r.top) as f32;
    if w < 18.0 || h < 12.0 {
        return;
    }
    let reduced = !st.animations;
    let t = vignette_clock(st.ambient.elapsed().as_secs_f32(), reduced);
    let shift = vignette_shift(page, t, reduced);
    let rr = |x0: f32, y0: f32, x1: f32, y1: f32| {
        rect(
            r.left + (w * x0) as i32,
            r.top + (h * y0) as i32,
            r.left + (w * x1).max(0.0) as i32,
            r.top + (h * y1).max(0.0) as i32,
        )
    };
    let rad = (h * 0.16).clamp(2.0, 9.0);
    let soft = mix_color(pal.field, pal.subtext, 0.25);
    let soft2 = mix_color(pal.field, accent, 0.35);
    match page {
        "layout" => {
            c.rrect(
                rr(0.0, 0.12, 1.0, 0.88),
                rad,
                Some(pal.field),
                Some((pal.border, 1.0)),
            );
            let off = shift * 0.05;
            for (i, (x0, x1)) in [(0.06, 0.30), (0.36, 0.62), (0.68, 0.94)]
                .into_iter()
                .enumerate()
            {
                let dx = if i == 1 { off } else { 0.0 };
                c.rrect(
                    rr(x0 + dx, 0.22, x1 + dx, 0.78),
                    rad * 0.7,
                    Some(if i == 1 { accent } else { soft }),
                    None,
                );
            }
        }
        "borders" => {
            let pulse = 0.5 + 0.5 * shift;
            c.rrect(
                rr(0.08, 0.12, 0.92, 0.88),
                rad * 1.2,
                None,
                Some((mix_color(pal.border, accent, pulse), 2.0)),
            );
            c.rrect(
                rr(0.24, 0.30, 0.76, 0.72),
                rad * 0.7,
                Some(soft2),
                Some((accent, 1.2)),
            );
        }
        "animation" => {
            let off = shift * 0.18;
            for (i, a) in [0.25f32, 0.5, 1.0].into_iter().enumerate() {
                let x = 0.10 + off + i as f32 * 0.16;
                c.rrect(
                    rr(x, 0.24, x + 0.34, 0.76),
                    rad * 0.7,
                    Some(mix_color(pal.field, accent, a)),
                    None,
                );
            }
        }
        "touchpad" => {
            for i in 0..3 {
                let x = 0.20 + i as f32 * 0.30;
                let y = 0.5 + shift * 0.12 * ((i % 2) as f32 * 2.0 - 1.0);
                c.rrect(
                    rr(x - 0.07, y - 0.22, x + 0.07, y + 0.22),
                    rad * 1.5,
                    Some(if i == 1 { accent } else { soft }),
                    None,
                );
            }
        }
        "mouse" => {
            c.rrect(
                rr(0.36, 0.10, 0.64, 0.90),
                rad * 1.8,
                Some(soft),
                Some((pal.border, 1.0)),
            );
            let y = 0.22 + shift * 0.14;
            c.rrect(rr(0.47, y, 0.53, y + 0.20), rad, Some(accent), None);
        }
        "diagnostics" => {
            for i in 0..5 {
                let x = 0.10 + i as f32 * 0.17;
                let hgt = diagnostic_bar_height(i, t, reduced);
                c.rrect(
                    rr(x, 0.86 - hgt * 0.64, x + 0.10, 0.86),
                    rad * 0.5,
                    Some(if i == 2 { accent } else { soft2 }),
                    None,
                );
            }
        }
        "hotkeys" => {
            let bounce = shift * 0.08;
            c.rrect(
                rr(0.16, 0.24, 0.46, 0.62 + bounce),
                rad,
                Some(soft),
                Some((pal.border, 1.0)),
            );
            c.rrect(rr(0.52, 0.30, 0.82, 0.68 - bounce), rad, Some(accent), None);
            c.rrect(
                rr(0.22, 0.72, 0.78, 0.82),
                rad * 0.4,
                Some(pal.border),
                None,
            );
        }
        NOTES_PAGE => {
            c.rrect(
                rr(0.16, 0.12, 0.84, 0.88),
                rad,
                Some(soft),
                Some((pal.border, 1.0)),
            );
            for y in [0.30f32, 0.48, 0.66] {
                c.rrect(
                    rr(0.26, y, 0.70, y + 0.07),
                    rad * 0.3,
                    Some(pal.subtext),
                    None,
                );
            }
            if reduced || nav_wave(t, 0.0) > 0.35 {
                c.rrect(rr(0.72, 0.60, 0.76, 0.76), rad * 0.3, Some(accent), None);
            }
        }
        INSTALL_PAGE => {
            let y = 0.20 + shift * 0.10;
            c.rrect(rr(0.44, y, 0.56, y + 0.34), rad, Some(accent), None);
            c.rrect(
                rr(0.26, y + 0.34, 0.74, y + 0.44),
                rad * 0.4,
                Some(accent),
                None,
            );
            c.rrect(
                rr(0.36, y + 0.44, 0.64, y + 0.54),
                rad * 0.4,
                Some(soft2),
                None,
            );
        }
        RULES_PAGE => {
            let pulse = 0.5 + 0.5 * shift;
            for i in 0..3 {
                let y = 0.20 + i as f32 * 0.24;
                c.rrect(
                    rr(0.14, y, 0.20, y + 0.12),
                    rad * 0.5,
                    Some(if i == 0 {
                        mix_color(pal.subtext, accent, pulse)
                    } else {
                        soft2
                    }),
                    None,
                );
                c.rrect(
                    rr(0.28, y + 0.02, 0.86, y + 0.10),
                    rad * 0.3,
                    Some(soft),
                    None,
                );
            }
        }
        _ => {
            c.rrect(
                rr(0.30, 0.18, 0.70, 0.82),
                rad * 1.4,
                Some(soft2),
                Some((accent, 1.0)),
            );
        }
    }
}

fn current_save_status(st: &State) -> crate::settings_view::SaveStatus {
    let unsaved = st.browser.unsaved_field_count(st.model.entries.len());
    let saving = st.model.dirty;
    save_status(unsaved, saving, st.last_save_error.as_deref(), &st.reload)
}

fn saved_int(st: &State, section: &str, key: &str) -> Option<i64> {
    let i = st
        .model
        .entries
        .iter()
        .position(|e| e.section == section && e.key == key)?;
    st.model.saved_value(i).as_integer()
}

fn saved_bool(st: &State, section: &str, key: &str) -> Option<bool> {
    let i = st
        .model
        .entries
        .iter()
        .position(|e| e.section == section && e.key == key)?;
    st.model.saved_value(i).as_bool()
}

fn paint_header(st: &State, c: &Canvas) {
    let (pal, dpi) = (st.pal, st.dpi);
    let s = |px: i32| mul(px, dpi);
    let m = page_margin(st);
    let mode = st.browser.mode;
    let hide_title = st.narrow && mode == ViewMode::Editor;
    if !hide_title {
        let title = match mode {
            ViewMode::Results | ViewMode::Editor => "Results".to_string(),
            ViewMode::Sections => label_for(&st.pages[st.selected]),
        };
        let title_x = if mode == ViewMode::Results {
            m + s(32)
        } else if st.narrow && mode == ViewMode::Sections {
            m + s(42)
        } else {
            m
        };
        let right = if st.narrow {
            st.page_w - m - s(176)
        } else {
            st.page_w - m - s(220)
        };
        c.text(
            &title,
            rect(
                title_x,
                s(if st.narrow { 10 } else { 20 }),
                right.max(title_x + s(60)),
                s(if st.narrow { 44 } else { 64 }),
            ),
            st.fonts.title,
            pal.text,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
        if mode == ViewMode::Results {
            c.text(
                "\u{E72B}",
                st.back_rc,
                st.fonts.icon,
                st.accent,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
        }
    }
    let status = current_save_status(st);
    let main_rc = if st.narrow {
        rect((st.page_w - m - s(170)).max(m), s(12), st.page_w - m, s(36))
    } else {
        rect(st.page_w - m - s(206), s(14), st.page_w - m, s(36))
    };
    let detail_rc = if st.narrow {
        rect(m + s(188), s(42), st.page_w - m, s(58))
    } else {
        rect(st.page_w - m - s(206), s(36), st.page_w - m, s(54))
    };
    let main_color = if status.is_error() {
        pal.error
    } else if matches!(status.phase, SavePhase::Saved) {
        pal.subtext
    } else {
        pal.subtext
    };
    c.text(
        &status.main,
        main_rc,
        if status.is_error() {
            st.fonts.brand
        } else {
            st.fonts.body
        },
        main_color,
        DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
    );
    if !status.detail.is_empty() {
        c.text(
            &status.detail,
            detail_rc,
            st.fonts.small,
            pal.subtext,
            DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
    }
}

fn paint_search_box(st: &State, c: &Canvas) {
    let rc = st.search_rc;
    if rc.right <= rc.left {
        return;
    }
    let (pal, dpi) = (st.pal, st.dpi);
    let s = |px: i32| mul(px, dpi);
    let focused = unsafe { GetFocus() } == st.search_box;
    c.rrect(
        rc,
        s(6) as f32,
        Some(pal.field),
        Some((
            if focused { st.accent } else { pal.field_line },
            if focused { 2.0 } else { 1.0 },
        )),
    );
    c.text(
        "\u{E721}",
        rect(rc.left + s(8), rc.top, rc.left + s(32), rc.bottom),
        st.fonts.icon,
        pal.subtext,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
    );
    if st.browser.query.is_empty() {
        let pill = rect(
            rc.right - s(68),
            rc.top + s(8),
            rc.right - s(8),
            rc.bottom - s(8),
        );
        c.rrect(pill, s(4) as f32, Some(pal.field), Some((pal.border, 1.0)));
        c.text(
            "Ctrl + F",
            pill,
            st.fonts.small,
            pal.subtext,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
    } else {
        let x_rc = rect(rc.right - s(48), rc.top, rc.right - s(10), rc.bottom);
        c.text(
            "\u{E711}",
            x_rc,
            st.fonts.icon,
            pal.subtext,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
    }
}

fn paint_results_toolbar(st: &State, c: &Canvas) {
    let (pal, dpi) = (st.pal, st.dpi);
    let s = |px: i32| mul(px, dpi);
    let m = page_margin(st);
    let outer = st.filter_outer_rc;
    if outer.right <= outer.left {
        return;
    }
    c.rrect(
        outer,
        s(6) as f32,
        Some(pal.field),
        Some((pal.field_line, 1.0)),
    );
    // The two filter segments are owner-drawn buttons (focusable, Tab and Space reachable).
    let summary = results_summary(
        &st.model,
        &st.browser.query,
        st.browser.non_default,
        &st.browser.results,
    );
    let show_hints = !st.narrow && st.page_w > s(720);
    let summary_right = if show_hints {
        st.page_w - m - s(300)
    } else {
        st.page_w - m
    };
    c.text(
        &summary,
        rect(
            outer.right + s(12),
            outer.top,
            summary_right.max(outer.right + s(60)),
            outer.bottom,
        ),
        st.fonts.small,
        pal.subtext,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
    );
    if show_hints {
        c.text(
            "\u{2191}\u{2193} Select   Enter Edit",
            rect(
                st.page_w - m - s(286),
                outer.top,
                st.page_w - m,
                outer.bottom,
            ),
            st.fonts.small,
            pal.subtext,
            DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
        );
    }
    if st.narrow {
        c.text(
            "\u{2191}\u{2193} Select   Enter Edit   Back",
            rect(m, outer.bottom + s(4), st.page_w - m, outer.bottom + s(24)),
            st.fonts.small,
            pal.subtext,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
    }
}

fn preview_rect_for(panel: RECT, narrow: bool, dpi: u32) -> RECT {
    let s = |px: i32| mul(px, dpi);
    let inner_l = panel.left + s(18);
    let inner_r = (panel.right - s(18)).max(inner_l + s(60));
    let top = panel.top + if narrow { s(96) } else { s(84) };
    let h = if narrow { s(140) } else { s(160) };
    rect(inner_l, top, inner_r, top + h)
}

fn preview_caption(st: &State, entry: usize) -> String {
    let e = &st.model.entries[entry];
    let saved = st.model.saved_value(entry);
    match e.key.as_str() {
        "drag_edge_scroll_percent" => format!(
            "Saved zone \u{00B7} {} on each edge",
            display_value(&e.key, &saved)
        ),
        "gap_px" | "peek_width_px" | "peek_enabled" | "stack_peek_px" => {
            let gap = saved_int(st, "layout", "gap_px").unwrap_or(6);
            let peek_on = saved_bool(st, "layout", "peek_enabled").unwrap_or(true);
            let peek = saved_int(st, "layout", "peek_width_px").unwrap_or(48);
            if peek_on {
                format!("Example \u{00B7} {gap} px gap / {peek} px peek")
            } else {
                format!("Example \u{00B7} {gap} px gap / no peek")
            }
        }
        _ => format!("Saved value \u{00B7} {}", display_value(&e.key, &saved)),
    }
}

fn paint_setting_illustration(st: &State, c: &Canvas, entry: usize, prev: RECT) {
    let (pal, dpi) = (st.pal, st.dpi);
    let s = |px: i32| mul(px, dpi);
    let e = &st.model.entries[entry];
    let saved = st.model.saved_value(entry);
    let pad = s(12);
    let inner = rect(
        prev.left + pad,
        prev.top + pad,
        (prev.right - pad).max(prev.left + pad + s(40)),
        (prev.bottom - pad).max(prev.top + pad + s(30)),
    );
    let surface = mix_color(pal.card, pal.subtext, 0.16);
    match e.key.as_str() {
        "drag_edge_scroll_percent" => {
            c.rrect(inner, s(6) as f32, Some(surface), None);
            let pct = saved.as_integer().unwrap_or(0).clamp(0, 40) as f32 / 100.0;
            let zw = (((inner.right - inner.left) as f32) * pct).round() as i32;
            if zw > 0 {
                let lz = rect(inner.left, inner.top, inner.left + zw, inner.bottom);
                let rz = rect(inner.right - zw, inner.top, inner.right, inner.bottom);
                c.rrect(lz, s(5) as f32, Some(st.accent), None);
                c.rrect(rz, s(5) as f32, Some(st.accent), None);
                let cx_l = lz.left + zw / 2;
                let cx_r = rz.left + zw / 2;
                let cy = inner.top + (inner.bottom - inner.top) / 2;
                c.text(
                    "\u{2039}",
                    rect(cx_l - s(8), cy - s(10), cx_l + s(8), cy + s(10)),
                    st.fonts.body,
                    if st.dark { 0 } else { 0xFFFFFF },
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
                c.text(
                    "\u{203A}",
                    rect(cx_r - s(8), cy - s(10), cx_r + s(8), cy + s(10)),
                    st.fonts.body,
                    if st.dark { 0 } else { 0xFFFFFF },
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
            }
            let mid = inner.left + (inner.right - inner.left) / 2;
            let tile_w = s(110).min((inner.right - inner.left - 4).max(s(40)));
            let tile = rect(
                mid - tile_w / 2,
                inner.top + s(12),
                mid + tile_w / 2,
                inner.bottom - s(12),
            );
            c.rrect(
                tile,
                s(5) as f32,
                Some(pal.card),
                Some((
                    mix_color(pal.subtext, st.accent, 0.45),
                    if st.dark { 1.5 } else { 2.0 },
                )),
            );
            let line = mix_color(pal.border, pal.subtext, 0.25);
            c.rrect(
                rect(
                    tile.left + s(10),
                    tile.top + s(10),
                    tile.right - s(10),
                    tile.top + s(19),
                ),
                s(2) as f32,
                Some(line),
                None,
            );
            let body = mix_color(pal.card, pal.subtext, 0.28);
            let side = ((tile.bottom - tile.top) * 52 / 100).max(s(12));
            c.rrect(
                rect(
                    tile.left + s(10),
                    tile.top + s(28),
                    tile.left + s(10) + side,
                    tile.bottom - s(10),
                ),
                s(2) as f32,
                Some(body),
                None,
            );
            let lx = tile.left + s(18) + side;
            for k in 0..4 {
                let ly = tile.top + s(30) + k * s(10);
                if ly + s(4) < tile.bottom - s(8) {
                    c.rrect(
                        rect(
                            lx,
                            ly,
                            tile.right - s(10) - if k == 0 { s(16) } else { 0 },
                            ly + s(4),
                        ),
                        1.5 * st.dpi as f32 / 96.0,
                        Some(if k == 0 {
                            mix_color(pal.subtext, st.accent, 0.35)
                        } else {
                            body
                        }),
                        None,
                    );
                }
            }
        }
        "gap_px" | "peek_width_px" | "peek_enabled" | "stack_peek_px" => {
            c.rrect(inner, s(6) as f32, Some(surface), None);
            let gap_px = saved_int(st, "layout", "gap_px").unwrap_or(6).clamp(0, 24);
            let gap = s(gap_px as i32 + 2);
            let peek_on = saved_bool(st, "layout", "peek_enabled").unwrap_or(true);
            let peek_px = saved_int(st, "layout", "peek_width_px")
                .unwrap_or(48)
                .clamp(0, 160);
            let area_w = inner.right - inner.left;
            let peek_w = if peek_on {
                ((peek_px as f32 / 240.0) * area_w as f32).clamp(s(8) as f32, (area_w / 3) as f32)
                    as i32
            } else {
                0
            };
            let peek_gap = if peek_on { s(4) } else { 0 };
            let tile_area_w = (area_w - 3 * gap - peek_w - peek_gap).max(s(40));
            let tw = (tile_area_w / 3).max(s(18));
            let mut x = inner.left + s(4);
            let top = inner.top + s(10);
            let bottom = inner.bottom - s(10);
            for k in 0..3 {
                let tile = rect(x, top, x + tw, bottom);
                c.rrect(
                    tile,
                    s(4) as f32,
                    Some(pal.card),
                    Some((
                        if k == 1 {
                            st.accent
                        } else {
                            mix_color(pal.border, pal.subtext, 0.3)
                        },
                        if k == 1 { 2.0 } else { 1.0 },
                    )),
                );
                let body = mix_color(pal.card, pal.subtext, 0.25);
                c.rrect(
                    rect(
                        tile.left + s(6),
                        tile.top + s(8),
                        tile.right - s(6),
                        tile.top + s(14),
                    ),
                    1.5 * st.dpi as f32 / 96.0,
                    Some(body),
                    None,
                );
                c.rrect(
                    rect(
                        tile.left + s(6),
                        tile.top + s(20),
                        tile.left + s(6) + (tile.right - tile.left) / 3,
                        tile.bottom - s(8),
                    ),
                    1.5 * st.dpi as f32 / 96.0,
                    Some(body),
                    None,
                );
                x = tile.right + gap;
            }
            if peek_on && peek_w > 0 {
                let peek = rect(x, top, x + peek_w, bottom);
                if peek.right <= inner.right {
                    c.rrect(
                        peek,
                        s(4) as f32,
                        Some(mix_color(pal.card, st.accent, 0.20)),
                        Some((st.accent, 1.0)),
                    );
                }
            }
        }
        _ => {
            c.rrect(inner, s(6) as f32, Some(surface), None);
            let text = display_value(&e.key, &saved);
            c.text(
                &text,
                inner,
                st.fonts.title,
                if st.model.is_saved_non_default(entry) {
                    st.accent
                } else {
                    pal.text
                },
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
        }
    }
}

fn paint_preview_panel(
    st: &State,
    c: &Canvas,
    panel: RECT,
    entry: Option<usize>,
    editing: bool,
    narrow: bool,
) {
    let (pal, dpi) = (st.pal, st.dpi);
    let s = |px: i32| mul(px, dpi);
    if panel.right <= panel.left || panel.bottom <= panel.top {
        return;
    }
    let Some(entry) = entry else {
        c.rrect(panel, s(8) as f32, Some(pal.card), Some((pal.border, 1.0)));
        c.text(
            "Select a result",
            rect(
                panel.left + s(18),
                panel.top + s(20),
                panel.right - s(18),
                panel.top + s(52),
            ),
            st.fonts.body,
            pal.subtext,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
        return;
    };
    let e = &st.model.entries[entry];
    c.rrect(panel, s(8) as f32, Some(pal.card), Some((pal.border, 1.0)));
    let inner_l = panel.left + s(18);
    let inner_r = (panel.right - s(18)).max(inner_l + s(60));
    let section_title = label_for(&e.section);
    c.text(
        &section_title,
        rect(inner_l, panel.top + s(12), inner_r, panel.top + s(32)),
        st.fonts.small,
        pal.subtext,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE,
    );
    c.text(
        &label_for(&e.key),
        rect(inner_l, panel.top + s(32), inner_r, panel.top + s(62)),
        st.fonts.brand,
        pal.text,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
    );
    c.text(
        &e.key,
        rect(inner_l, panel.top + s(62), inner_r, panel.top + s(82)),
        st.fonts.small,
        pal.subtext,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
    );
    let prev = preview_rect_for(panel, narrow, dpi);
    let tint = mix_color(pal.card, st.accent, 0.12);
    c.rrect(prev, s(8) as f32, Some(tint), None);
    paint_setting_illustration(st, c, entry, prev);
    let caption = preview_caption(st, entry);
    c.text(
        &caption,
        rect(inner_l, prev.bottom + s(8), inner_r, prev.bottom + s(26)),
        st.fonts.small,
        st.accent,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
    );
    // Diagnostics video warnings take the description slot, in the error colour.
    let video_entry = e.section == "diagnostics"
        && matches!(e.key.as_str(), "video_recorder_enabled" | "enabled");
    let warning = if video_entry {
        diagnostics_video_banner(&st.model, st.warning_note.as_deref())
    } else {
        None
    };
    let (desc_text, desc_color) = if let Some(w) = warning {
        (w, pal.error)
    } else {
        (description_for(e), pal.subtext)
    };
    let desc_top = prev.bottom + s(30);
    let desc_rect = rect(
        inner_l,
        desc_top,
        inner_r,
        desc_top + if narrow { s(74) } else { s(52) },
    );
    if !desc_text.is_empty() {
        c.text(
            &desc_text,
            desc_rect,
            st.fonts.small,
            desc_color,
            DT_LEFT | DT_WORDBREAK | DT_END_ELLIPSIS,
        );
    }
    let divider_y = if narrow {
        panel.top + s(350)
    } else {
        panel.top + s(356)
    };
    c.fill(rect(inner_l, divider_y, inner_r, divider_y + 1), pal.border);
    let row_y = panel.top + if narrow { s(362) } else { s(420) };
    let saved_text = saved_column(&st.model, entry);
    let default_text = default_column(&st.model, entry);
    if editing {
        // field label, control border (native/owner-drawn control sits on top), unit, error lines
        c.text(
            &label_for(&e.key),
            rect(
                inner_l,
                row_y,
                (inner_r - s(40)).max(inner_l + s(40)),
                row_y + s(40),
            ),
            st.fonts.body,
            pal.text,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
        let unit = crate::settings_model::unit_for(&e.key);
        if !unit.is_empty() {
            c.text(
                unit.trim(),
                rect(inner_r - s(28), row_y, inner_r, row_y + s(40)),
                st.fonts.small,
                pal.subtext,
                DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
            );
        }
        let control = control_for(e);
        let error = st.browser.errors.get(&entry);
        let focused = unsafe { GetFocus() } == st.editor_ctl;
        if !matches!(control, Control::Check | Control::Choice(_)) {
            let f = st.editor_field_rc;
            if focused {
                c.rrect(
                    rect(f.left - s(4), f.top - s(4), f.right + s(4), f.bottom + s(4)),
                    s(8) as f32,
                    None,
                    Some((st.accent, 2.0)),
                );
            }
            c.rrect(
                f,
                s(5) as f32,
                Some(pal.field),
                Some((
                    if error.is_some() {
                        pal.error
                    } else {
                        pal.field_line
                    },
                    if error.is_some() { 2.0 } else { 1.0 },
                )),
            );
            if matches!(control, Control::Color) {
                let hex = st.model.value(entry);
                let hex = hex.as_str().unwrap_or("#000000");
                if let Some(color) = theme::hex_to_colorref(hex) {
                    c.rrect(
                        rect(
                            f.left + s(10),
                            f.top + (f.bottom - f.top - s(18)) / 2,
                            f.left + s(28),
                            f.top + (f.bottom - f.top - s(18)) / 2 + s(18),
                        ),
                        s(3) as f32,
                        Some(color),
                        Some((pal.field_line, 1.0)),
                    );
                }
            }
        }
        if let Some(err) = error {
            let ey = row_y + s(44);
            c.text(
                "\u{E7BA}",
                rect(inner_l, ey, inner_l + s(22), ey + s(24)),
                st.fonts.icon,
                pal.error,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
            c.text(
                err,
                rect(inner_l + s(24), ey, inner_r, ey + s(34)),
                st.fonts.small,
                pal.error,
                DT_LEFT | DT_WORDBREAK,
            );
            let sy = row_y + s(80);
            let line = format!(
                "{} was not saved. Saved value: {}.",
                draft_display_text(st, entry),
                saved_text
            );
            c.text(
                &line,
                rect(inner_l, sy, inner_r, sy + s(24)),
                st.fonts.small,
                pal.subtext,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
        }
    } else {
        // Saved and Default comparison (never the uncommitted draft).
        let mid = inner_l + (inner_r - inner_l) / 2;
        let label_y = panel.top + s(366);
        c.text(
            "Saved",
            rect(inner_l, label_y, mid, label_y + s(20)),
            st.fonts.small,
            pal.subtext,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
        c.text(
            "Default",
            rect(mid + s(12), label_y, inner_r, label_y + s(20)),
            st.fonts.small,
            pal.subtext,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
        c.text(
            &saved_text,
            rect(inner_l, label_y + s(20), mid, label_y + s(50)),
            st.fonts.brand,
            if st.model.is_saved_non_default(entry) {
                st.accent
            } else {
                pal.text
            },
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
        c.text(
            &default_text,
            rect(mid + s(12), label_y + s(20), inner_r, label_y + s(50)),
            st.fonts.brand,
            pal.text,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
    }
}

/// Paint the result list inside its custom control (desktop panel or narrow stacked cards).
fn paint_results(st: &State, c: &Canvas, rc: RECT) {
    let (pal, dpi) = (st.pal, st.dpi);
    let s = |px: i32| mul(px, dpi);
    let focused_ctl = unsafe { GetFocus() } == st.results_ctl;
    if st.browser.results.is_empty() {
        c.rrect(rc, s(8) as f32, Some(pal.card), Some((pal.border, 1.0)));
        let q = st.browser.query.trim();
        let title = if q.is_empty() {
            "No saved changes".to_string()
        } else {
            format!("No matches for \u{201C}{q}\u{201D}")
        };
        c.text(
            &title,
            rect(
                rc.left + s(20),
                rc.top + s(20),
                rc.right - s(20),
                rc.top + s(54),
            ),
            st.fonts.brand,
            pal.text,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
        let hint = if st.browser.non_default && !q.is_empty() {
            "Turn off Non-default to see all matches, or clear the search (Esc)."
        } else if q.is_empty() {
            "With All, no setting differs from its default. Turn off Non-default to browse sections."
        } else {
            "Clear the search (Esc) or try another label or key."
        };
        c.text(
            hint,
            rect(
                rc.left + s(20),
                rc.top + s(60),
                rc.right - s(20),
                rc.top + s(110),
            ),
            st.fonts.small,
            pal.subtext,
            DT_LEFT | DT_WORDBREAK,
        );
        return;
    }
    if st.narrow {
        let card_h = s(148);
        let gap = s(10);
        for (idx, &entry) in st.browser.results.iter().enumerate() {
            let top = rc.top + idx as i32 * (card_h + gap);
            let card = rect(rc.left, top, rc.right, top + card_h);
            let selected = st.browser.selected == Some(entry);
            if selected {
                c.rrect(
                    card,
                    s(8) as f32,
                    Some(mix_color(pal.card, st.accent, 0.14)),
                    Some((st.accent, if focused_ctl { 2.0 } else { 1.5 })),
                );
            } else {
                c.rrect(card, s(8) as f32, Some(pal.card), Some((pal.border, 1.0)));
            }
            let item = &st.model.entries[entry];
            let pad = s(16);
            c.text(
                &label_for(&item.section),
                rect(
                    card.left + pad,
                    card.top + s(12),
                    card.right - pad,
                    card.top + s(30),
                ),
                st.fonts.small,
                pal.subtext,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            if st.browser.errors.contains_key(&entry) {
                c.text(
                    "Not saved",
                    rect(
                        card.left + pad,
                        card.top + s(10),
                        card.right - pad,
                        card.top + s(30),
                    ),
                    st.fonts.small,
                    pal.error,
                    DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
                );
            }
            c.text(
                &label_for(&item.key),
                rect(
                    card.left + pad,
                    card.top + s(32),
                    card.right - s(34),
                    card.top + s(56),
                ),
                st.fonts.body,
                if selected { st.accent } else { pal.text },
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
            c.text(
                "\u{E76C}",
                rect(
                    card.right - s(30),
                    card.top + s(30),
                    card.right - s(10),
                    card.top + s(56),
                ),
                st.fonts.icon,
                if selected { st.accent } else { pal.subtext },
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
            c.text(
                &item.key,
                rect(
                    card.left + pad,
                    card.top + s(56),
                    card.right - pad,
                    card.top + s(76),
                ),
                st.fonts.small,
                pal.subtext,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
            c.fill(
                rect(
                    card.left + pad,
                    card.top + s(84),
                    card.right - pad,
                    card.top + s(85),
                ),
                pal.border,
            );
            let saved = saved_column(&st.model, entry);
            let default = default_column(&st.model, entry);
            c.text(
                "Saved",
                rect(
                    card.left + pad,
                    card.top + s(96),
                    card.left + pad + s(52),
                    card.top + s(116),
                ),
                st.fonts.small,
                pal.subtext,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            c.text(
                &saved,
                rect(
                    card.left + pad + s(52),
                    card.top + s(92),
                    card.left + s(190),
                    card.top + s(118),
                ),
                st.fonts.body,
                if st.model.is_saved_non_default(entry) {
                    st.accent
                } else {
                    pal.text
                },
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
            let mid = card.left + (card.right - card.left) / 2;
            c.text(
                "Default",
                rect(mid, card.top + s(96), mid + s(54), card.top + s(116)),
                st.fonts.small,
                pal.subtext,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            c.text(
                &default,
                rect(
                    mid + s(54),
                    card.top + s(92),
                    card.right - pad,
                    card.top + s(118),
                ),
                st.fonts.body,
                pal.text,
                DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
        }
        return;
    }
    // Desktop list inside a card with column headers.
    c.rrect(rc, s(8) as f32, Some(pal.card), Some((pal.border, 1.0)));
    let header_h = s(42);
    let saved_right = rc.right - s(132);
    let default_right = rc.right - s(22);
    c.text(
        "Setting",
        rect(
            rc.left + s(18),
            rc.top + s(8),
            rc.left + s(180),
            rc.top + header_h,
        ),
        st.fonts.small,
        pal.subtext,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE,
    );
    c.text(
        "Saved",
        rect(
            saved_right - s(72),
            rc.top + s(8),
            saved_right,
            rc.top + header_h,
        ),
        st.fonts.small,
        pal.subtext,
        DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
    );
    c.text(
        "Default",
        rect(
            default_right - s(72),
            rc.top + s(8),
            default_right,
            rc.top + header_h,
        ),
        st.fonts.small,
        pal.subtext,
        DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
    );
    c.fill(
        rect(
            rc.left + s(18),
            rc.top + header_h,
            rc.right - s(18),
            rc.top + header_h + 1,
        ),
        pal.border,
    );
    for (idx, &entry) in st.browser.results.iter().enumerate() {
        let row_top = rc.top + header_h + idx as i32 * s(64);
        let row = rect(
            rc.left + s(6),
            row_top + s(2),
            rc.right - s(6),
            row_top + s(60),
        );
        let selected = st.browser.selected == Some(entry);
        let item = &st.model.entries[entry];
        if selected {
            c.rrect(
                row,
                s(6) as f32,
                Some(mix_color(pal.card, st.accent, 0.14)),
                Some((st.accent, if focused_ctl { 2.0 } else { 1.5 })),
            );
            c.rrect(
                rect(
                    row.left,
                    row.top + s(14),
                    row.left + s(4),
                    row.bottom - s(14),
                ),
                2.0,
                Some(st.accent),
                None,
            );
        } else if idx + 1 < st.browser.results.len() {
            c.fill(
                rect(
                    rc.left + s(18),
                    row.bottom - s(2),
                    rc.right - s(18),
                    row.bottom - s(1),
                ),
                pal.border,
            );
        }
        c.text(
            &label_for(&item.key),
            rect(
                row.left + s(18),
                row.top + s(8),
                saved_right - s(82),
                row.top + s(30),
            ),
            st.fonts.body,
            if selected { st.accent } else { pal.text },
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
        c.text(
            &label_for(&item.section),
            rect(
                row.left + s(18),
                row.top + s(30),
                saved_right - s(82),
                row.top + s(50),
            ),
            st.fonts.small,
            pal.subtext,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
        if st.browser.errors.contains_key(&entry) {
            c.text(
                "Not saved",
                rect(
                    row.left + s(92),
                    row.top + s(30),
                    saved_right - s(82),
                    row.top + s(50),
                ),
                st.fonts.small,
                pal.error,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
        }
        let saved = saved_column(&st.model, entry);
        let default = default_column(&st.model, entry);
        c.text(
            &saved,
            rect(saved_right - s(88), row_top, saved_right, row_top + s(58)),
            if selected {
                st.fonts.body
            } else {
                st.fonts.body
            },
            if st.model.is_saved_non_default(entry) {
                st.accent
            } else {
                pal.text
            },
            DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
        c.text(
            &default,
            rect(
                default_right - s(80),
                row_top,
                default_right,
                row_top + s(58),
            ),
            st.fonts.body,
            pal.subtext,
            DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
    }
}

fn paint_rows(st: &State, c: &Canvas, clip: RECT) {
    let (pal, dpi) = (st.pal, st.dpi);
    let s = |px: i32| mul(px, dpi);
    for row in &st.rows {
        if row.card.bottom < clip.top || row.card.top > clip.bottom {
            continue;
        }
        c.rrect(
            row.card,
            s(4) as f32,
            Some(pal.card),
            Some((pal.border, 1.0)),
        );
        let error = row.err_key.and_then(|k| st.browser.errors.get(&k));
        let lift = if error.is_some() && row.desc.is_empty() {
            s(10)
        } else {
            0
        };
        let up = |r: RECT| rect(r.left, r.top - lift, r.right, r.bottom - lift);
        c.text(
            &row.title,
            up(row.title_rc),
            st.fonts.body,
            pal.text,
            DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
        match error {
            Some(e) => c.text(
                e,
                up(row.desc_rc),
                st.fonts.small,
                pal.error,
                DT_LEFT | DT_WORDBREAK,
            ),
            None if !row.desc.is_empty() => c.text(
                &row.desc,
                row.desc_rc,
                st.fonts.small,
                pal.subtext,
                DT_LEFT | DT_WORDBREAK,
            ),
            None => (),
        }
        let Some(f) = row.field else { continue };
        let own_paint = matches!(
            row.entry.map(|i| control_for(&st.model.entries[i])),
            Some(Control::Choice(_))
        ) || (row.entry.is_none() && !is_edit(row.ctl));
        if own_paint {
            continue; // a drop-down or button paints itself
        }
        let focused = unsafe { GetFocus() } == row.ctl;
        c.rrect(
            f,
            s(4) as f32,
            Some(pal.field),
            Some((
                if error.is_some() {
                    pal.error
                } else {
                    pal.border
                },
                1.0,
            )),
        );
        let line = if error.is_some() {
            pal.error
        } else if focused {
            st.accent
        } else {
            pal.field_line
        };
        c.fill(
            rect(
                f.left + s(3),
                f.bottom - if focused { s(2) } else { 1 },
                f.right - s(3),
                f.bottom,
            ),
            line,
        );
        if let (true, Some(i)) = (row.swatch, row.entry) {
            let hex = st.model.value(i);
            let hex = hex.as_str().unwrap_or("#000000");
            if let Some(color) = theme::hex_to_colorref(hex) {
                c.rrect(
                    rect(
                        f.left + s(10),
                        f.top + (f.bottom - f.top - s(18)) / 2,
                        f.left + s(28),
                        f.top + (f.bottom - f.top - s(18)) / 2 + s(18),
                    ),
                    s(3) as f32,
                    Some(color),
                    Some((pal.field_line, 1.0)),
                );
            }
        }
    }
}

fn paint_page(st: &State, c: &Canvas, clip: RECT) {
    let (pal, _dpi) = (st.pal, st.dpi);
    c.fill(clip, pal.bg);
    paint_header(st, c);
    if st.search_rc.right > st.search_rc.left {
        paint_search_box(st, c);
    }
    match st.browser.mode {
        ViewMode::Sections => {
            if let Some((rc, text)) = &st.section_warning {
                c.rrect(
                    *rc,
                    mul(6, st.dpi) as f32,
                    Some(mix_color(pal.card, pal.error, 0.10)),
                    Some((pal.error, 1.0)),
                );
                c.text(
                    text,
                    rect(rc.left + 14, rc.top + 8, rc.right - 14, rc.bottom - 8),
                    st.fonts.small,
                    pal.error,
                    DT_LEFT | DT_WORDBREAK,
                );
            }
            paint_rows(st, c, clip);
        }
        ViewMode::Results => {
            paint_results_toolbar(st, c);
            if !st.narrow {
                let panel = st.panel_rect;
                let editing = st.browser.editing.is_some();
                paint_preview_panel(st, c, panel, preview_entry(st), editing, false);
            }
        }
        ViewMode::Editor => {
            let panel = st.panel_rect;
            paint_preview_panel(st, c, panel, preview_entry(st), true, true);
        }
    }
}

fn paint_dropdown(st: &State, c: &Canvas, rc: RECT, text: &str, hot: bool) {
    let (pal, dpi) = (st.pal, st.dpi);
    let s = |px: i32| mul(px, dpi);
    c.rrect(
        rc,
        s(4) as f32,
        Some(if hot { pal.hover } else { pal.field }),
        Some((pal.border, 1.0)),
    );
    c.fill(
        rect(rc.left + s(3), rc.bottom - 1, rc.right - s(3), rc.bottom),
        pal.field_line,
    );
    c.text(
        text,
        rect(rc.left + s(12), rc.top, rc.right - s(36), rc.bottom),
        st.fonts.body,
        pal.text,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
    );
    c.text(
        "\u{E70D}",
        rect(rc.right - s(32), rc.top, rc.right - s(10), rc.bottom),
        st.fonts.icon,
        pal.text,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
    );
}
/// A flat text button: accent-coloured text with a hover fill, or (`filled`) an accent-filled button.
fn paint_text_button(st: &State, c: &Canvas, rc: RECT, text: &str, hot: bool, filled: bool) {
    let (pal, dpi) = (st.pal, st.dpi);
    let radius = mul(4, dpi) as f32;
    if filled {
        c.rrect(rc, radius, Some(st.accent), None);
        c.text(
            text,
            rc,
            st.fonts.body,
            if st.dark { 0 } else { 0xFFFFFF },
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
    } else {
        if hot {
            c.rrect(rc, radius, Some(pal.hover), None);
        }
        c.text(
            text,
            rc,
            st.fonts.body,
            st.accent,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
    }
}

/// A Settings-style switch with its On/Off word: accent track and dark knob when on, outline when off.
fn paint_switch(
    st: &State,
    c: &Canvas,
    rc: RECT,
    on: bool,
    hot: bool,
    hover: bool,
    disabled: bool,
) {
    let (pal, dpi) = (st.pal, st.dpi);
    let s = |px: i32| mul(px, dpi);
    let (w, h) = (s(40), s(20));
    let sw = rect(
        rc.right - w,
        rc.top + (rc.bottom - rc.top - h) / 2,
        rc.right,
        rc.top + (rc.bottom - rc.top - h) / 2 + h,
    );
    let word = if on { "On" } else { "Off" };
    c.text(
        word,
        rect(rc.left, rc.top, sw.left - s(10), rc.bottom),
        st.fonts.body,
        if disabled { pal.subtext } else { pal.text },
        DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
    );
    let cy = sw.top + h / 2;
    let knob = if hot && !disabled { s(14) } else { s(12) };
    if disabled {
        c.rrect(sw, (h / 2) as f32, None, Some((pal.border, 1.0)));
        c.circle(
            if on {
                sw.right - s(10)
            } else {
                sw.left + s(10)
            },
            cy,
            knob,
            pal.border,
        );
    } else if on {
        c.rrect(sw, (h / 2) as f32, Some(st.accent), None);
        c.circle(
            sw.right - s(10),
            cy,
            knob,
            if st.dark { 0 } else { 0xFFFFFF },
        );
    } else {
        c.rrect(
            sw,
            (h / 2) as f32,
            if hover { Some(pal.hover) } else { None },
            Some((pal.track, 1.0)),
        );
        c.circle(sw.left + s(10), cy, knob, pal.track);
    }
}
fn paint_disabled_button(st: &State, c: &Canvas, rc: RECT, text: &str, filled: bool) {
    if filled {
        c.rrect(rc, mul(4, st.dpi) as f32, Some(st.pal.hover), None);
    }
    c.text(
        text,
        rc,
        st.fonts.body,
        st.pal.subtext,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
    );
}
fn paint_install(
    st: &State,
    c: &Canvas,
    rc: RECT,
    id: usize,
    hot: bool,
    hover: bool,
    disabled: bool,
) {
    let label = button_states(&st.install).install_label;
    match id - INSTALL_BASE {
        0 if disabled => paint_disabled_button(st, c, rc, label, true),
        0 => paint_text_button(st, c, rc, label, hot, true),
        1 if disabled => paint_disabled_button(st, c, rc, "Uninstall", false),
        1 => paint_text_button(st, c, rc, "Uninstall", hot, false),
        2 => paint_switch(st, c, rc, st.install.autostart, hot, hover, disabled),
        _ => paint_switch(st, c, rc, st.delete_config, hot, hover, disabled),
    }
}

fn paint_filter_button(st: &State, c: &Canvas, rc: RECT, label: &str, active: bool, hot: bool) {
    let (pal, dpi) = (st.pal, st.dpi);
    let s = |px: i32| mul(px, dpi);
    c.fill(rc, pal.field);
    if active {
        c.rrect(rc, s(5) as f32, Some(st.accent), None);
        c.text(
            label,
            rc,
            st.fonts.small,
            if st.dark { 0 } else { 0xFFFFFF },
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
    } else {
        if hot {
            c.rrect(rc, s(5) as f32, Some(pal.hover), None);
        }
        c.text(
            label,
            rc,
            st.fonts.small,
            pal.text,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
    }
}

fn paint_editor_item(st: &State, c: &Canvas, rc: RECT, id: usize, hot: bool, hover: bool) {
    let Some(entry) = editor_entry(st) else {
        return;
    };
    let e = &st.model.entries[entry];
    match id - EDITOR_BASE {
        0 => match control_for(e) {
            Control::Check => paint_switch(
                st,
                c,
                rc,
                st.model.value(entry).as_bool() == Some(true),
                hot,
                hover,
                false,
            ),
            Control::Choice(_) => {
                paint_dropdown(st, c, rc, st.model.value(entry).as_str().unwrap_or(""), hot)
            }
            _ => (),
        },
        1 => {
            let label = format!("Reset to {}", display_value(&e.key, &e.default));
            paint_text_button(st, c, rc, &label, hot, false);
        }
        2 => {
            let label = format!("Restore {} \u{00B7} Esc", saved_column(&st.model, entry));
            paint_text_button(st, c, rc, &label, hot, false);
        }
        3 => paint_text_button(st, c, rc, "Show in Layout", hot, false),
        4 => paint_text_button(st, c, rc, "\u{2039} Back to results", hot, false),
        5 => paint_text_button(st, c, rc, "Edit value \u{00B7} Enter", hot, true),
        _ => (),
    }
}

fn draw_item(st: &State, d: &DRAWITEMSTRUCT) {
    let id = d.CtlID as usize;
    let filter_id = id == FILTER_ALL_ID || id == FILTER_ND_ID;
    if id != MENU_ID && !filter_id && id < ROW_BASE && id < EDITOR_BASE {
        return;
    }
    let (pal, dpi) = (st.pal, st.dpi);
    let s = |px: i32| mul(px, dpi);
    let rc = d.rcItem;
    let hover = st.hover == d.hwndItem;
    let pressed = d.itemState & ODS_SELECTED != 0;
    let hot = hover || pressed;
    let focus = d.itemState & ODS_FOCUS != 0 && d.itemState & ODS_NOFOCUSRECT == 0;
    buffered(d.hDC, rc, |c| {
        c.fill(rc, pal.card);
        if filter_id {
            let active = if id == FILTER_ALL_ID {
                !st.browser.non_default
            } else {
                st.browser.non_default
            };
            paint_filter_button(
                st,
                c,
                rc,
                if id == FILTER_ALL_ID {
                    "All"
                } else {
                    "Non-default"
                },
                active,
                hot,
            );
        } else if id == MENU_ID {
            c.fill(rc, pal.bg);
            if hot {
                c.rrect(rc, s(4) as f32, Some(pal.hover), None);
            }
            c.text(
                "\u{E700}",
                rc,
                st.fonts.icon,
                pal.text,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
        } else if id >= EDITOR_BASE {
            if id == EDITOR_BACK {
                c.fill(rc, pal.bg);
            }
            paint_editor_item(st, c, rc, id, hot, hover);
        } else if id >= NOTE_CLEAR_ID {
            paint_notes(st, c, rc, id, hot);
        } else if id >= DB_BASE {
            paint_db(st, c, rc, id, hot);
        } else if id >= INSTALL_BASE {
            paint_install(st, c, rc, id, hot, hover, d.itemState & ODS_DISABLED != 0);
        } else if id >= ADD_BASE {
            match id - ADD_BASE {
                0 => paint_dropdown(
                    st,
                    c,
                    rc,
                    matcher_names()
                        [(st.new_matcher == crate::settings_model::RuleMatch::Class) as usize],
                    hot,
                ),
                2 => paint_dropdown(
                    st,
                    c,
                    rc,
                    action_names()[crate::settings_model::RuleAction::ALL
                        .iter()
                        .position(|a| *a == st.new_action)
                        .unwrap_or(0)],
                    hot,
                ),
                _ => paint_text_button(st, c, rc, "Add rule", hot, true),
            }
        } else if id >= RULE_BASE {
            let (n, slot) = ((id - RULE_BASE) / 4, (id - RULE_BASE) % 4);
            if slot == 1 {
                paint_text_button(st, c, rc, "Remove", hot, false);
            } else if let Some(r) = st.model.rules().get(n) {
                paint_dropdown(
                    st,
                    c,
                    rc,
                    action_names()[crate::settings_model::RuleAction::ALL
                        .iter()
                        .position(|a| *a == r.action)
                        .unwrap_or(0)],
                    hot,
                );
            }
        } else {
            let (i, slot) = ((id - ROW_BASE) / 4, (id - ROW_BASE) % 4);
            if slot == 1 {
                let label = match st.model.entries.get(i) {
                    Some(e) => format!("Reset to {}", display_value(&e.key, &e.default)),
                    None => "Reset".to_string(),
                };
                paint_text_button(st, c, rc, &label, hot, false);
            } else if let Some(entry) = st.model.entries.get(i) {
                match control_for(entry) {
                    Control::Check => paint_switch(
                        st,
                        c,
                        rc,
                        st.model.value(i).as_bool() == Some(true),
                        hot,
                        hover,
                        false,
                    ),
                    Control::Choice(_) => {
                        paint_dropdown(st, c, rc, st.model.value(i).as_str().unwrap_or(""), hot)
                    }
                    _ => (),
                }
            }
        }
        if focus {
            c.rrect(
                rect(rc.left + 1, rc.top + 1, rc.right - 1, rc.bottom - 1),
                s(4) as f32,
                None,
                Some((pal.text, 2.0)),
            );
        }
    });
}

fn paint_nav_canvas(st: &State, c: &Canvas, rc: RECT) {
    let (pal, dpi) = (st.pal, st.dpi);
    let s = |px: i32| mul(px, dpi);
    c.fill(rc, pal.bg);
    unsafe {
        DrawIconEx(
            c.hdc,
            s(18),
            s(18),
            theme::app_icon(s(28)),
            s(28),
            s(28),
            0,
            std::ptr::null_mut(),
            DI_NORMAL,
        );
    }
    c.text(
        "Planor",
        rect(s(56), s(14), rc.right - s(8), s(14) + s(36)),
        st.fonts.brand,
        pal.text,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE,
    );
    for (n, page) in st.pages.iter().enumerate() {
        let top = s(72) + n as i32 * s(44);
        let item = rect(s(8), top, rc.right - s(8), top + s(40));
        let selected = n == st.selected;
        if selected {
            c.rrect(item, s(4) as f32, Some(pal.nav_sel), None);
            c.rrect(
                rect(item.left, top + s(12), item.left + s(3), top + s(28)),
                1.5,
                Some(st.accent),
                None,
            );
        } else if st.nav_hover == Some(n) {
            c.rrect(item, s(4) as f32, Some(pal.hover), None);
        }
        c.text(
            icon_for(page),
            rect(item.left + s(12), top, item.left + s(36), top + s(40)),
            st.fonts.icon,
            pal.text,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        let vis_w = s(58);
        c.text(
            &label_for(page),
            rect(
                item.left + s(46),
                top,
                item.right - vis_w - s(6),
                top + s(40),
            ),
            st.fonts.body,
            pal.text,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
        paint_vignette(
            st,
            c,
            page,
            rect(
                item.right - vis_w - s(4),
                top + s(6),
                item.right - s(12),
                top + s(34),
            ),
        );
    }
}

fn paint_nav(st: &State, hwnd: HWND) {
    unsafe {
        let mut ps: PAINTSTRUCT = std::mem::zeroed();
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut rc: RECT = std::mem::zeroed();
        GetClientRect(hwnd, &mut rc);
        buffered(hdc, rc, |c| paint_nav_canvas(st, c, rc));
        EndPaint(hwnd, &ps);
    }
}

fn erase(hwnd: HWND, hdc: HDC, brush: HBRUSH) -> LRESULT {
    unsafe {
        let mut rc: RECT = std::mem::zeroed();
        GetClientRect(hwnd, &mut rc);
        FillRect(hdc, &rc, brush);
    }
    1
}

// ---- window procedures ---------------------------------------------------------------------------------

fn track_leave(hwnd: HWND) {
    let mut t = TRACKMOUSEEVENT {
        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    unsafe { TrackMouseEvent(&mut t) };
}

/// Hover highlight for the owner-drawn buttons.
unsafe extern "system" fn hover_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    unsafe {
        let p = STATE.load(Ordering::Relaxed);
        if !p.is_null() {
            let s = &mut *p;
            match msg {
                WM_MOUSEMOVE if s.hover != hwnd => {
                    s.hover = hwnd;
                    track_leave(hwnd);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                WM_MOUSELEAVE => {
                    s.hover = std::ptr::null_mut();
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                _ => (),
            }
        }
        DefSubclassProc(hwnd, msg, wp, lp)
    }
}

/// Up and down arrows in a number box step the value.
unsafe extern "system" fn edit_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _id: usize,
    entry: usize,
) -> LRESULT {
    unsafe {
        let p = STATE.load(Ordering::Relaxed);
        if msg == WM_KEYDOWN && !p.is_null() {
            let s = &mut *p;
            let key = wp as u16 as u32;
            let known = entry < s.model.entries.len();
            if key == VK_ESCAPE_KEY {
                if known {
                    // Deferred: rebuilding the page destroys this edit control inside its own proc.
                    let hwnd_main = s.hwnd as usize;
                    PostMessageW(
                        hwnd_main as HWND,
                        WM_FIELD_ACTION,
                        FA_RESTORE,
                        entry as isize,
                    );
                }
                return 0;
            }
            if key == VK_RETURN_KEY {
                return 0; // autosave already applied; do not trigger a dialog default button
            }
            if key == VK_TAB_KEY
                && GetKeyState(VK_SHIFT as i32) < 0
                && !s.narrow
                && s.browser.editing == Some(entry)
            {
                // Desktop: Shift+Tab from the focused editor field returns to the list.
                let hwnd_main = s.hwnd as usize;
                PostMessageW(
                    hwnd_main as HWND,
                    WM_FIELD_ACTION,
                    FA_SHIFT_TAB,
                    entry as isize,
                );
                return 0;
            }
            if (key == 0x26 || key == 0x28)
                && known
                && matches!(control_for(&s.model.entries[entry]), Control::Number { .. })
            {
                let dir = if key == 0x26 { 1 } else { -1 };
                if let Ok(v) = s.model.stepped(entry, dir) {
                    set_text(hwnd, &v.to_string()); // EN_CHANGE then validates and saves it
                }
                return 0;
            }
        }
        if msg == WM_GETDLGCODE {
            let base = DefSubclassProc(hwnd, msg, wp, lp);
            if lp != 0 {
                let m = &*(lp as *const MSG);
                if m.message == WM_KEYDOWN
                    && matches!(m.wParam as u32, VK_ESCAPE_KEY | VK_RETURN_KEY | 0x26 | 0x28)
                {
                    return base | DLGC_WANTALLKEYS as LRESULT;
                }
            }
            return base;
        }
        DefSubclassProc(hwnd, msg, wp, lp)
    }
}

/// A hotkey box: it records the key combination pressed instead of accepting typed text.
unsafe extern "system" fn hotkey_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _id: usize,
    entry: usize,
) -> LRESULT {
    unsafe {
        match msg {
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                let vk = wp as u32;
                let p = STATE.load(Ordering::Relaxed);
                if vk == VK_ESCAPE_KEY && !p.is_null() {
                    let s = &mut *p;
                    if entry < s.model.entries.len() {
                        let hwnd_main = s.hwnd as usize;
                        PostMessageW(
                            hwnd_main as HWND,
                            WM_FIELD_ACTION,
                            FA_RESTORE,
                            entry as isize,
                        );
                    }
                    return 0;
                }
                let down = |k: u16| GetKeyState(k as i32) < 0;
                if vk == VK_TAB_KEY || (vk == 0x73 && down(VK_MENU)) {
                    return DefSubclassProc(hwnd, msg, wp, lp); // Tab moves on, Alt+F4 still closes
                }
                if matches!(
                    vk as u16,
                    VK_SHIFT | VK_CONTROL | VK_MENU | VK_LWIN | VK_RWIN
                ) {
                    return 0;
                }
                if let Some(text) = hotkey_text(
                    down(VK_CONTROL),
                    down(VK_MENU),
                    down(VK_SHIFT),
                    down(VK_LWIN) || down(VK_RWIN),
                    vk,
                ) {
                    set_text(hwnd, &text); // EN_CHANGE then validates and saves it
                }
                0
            }
            WM_CHAR | WM_SYSCHAR | WM_PASTE | WM_CUT | WM_CLEAR => 0,
            _ => DefSubclassProc(hwnd, msg, wp, lp),
        }
    }
}

/// Open the system colour chooser for a colour setting and, if confirmed, write the chosen `#RRGGBB`.
fn pick_color(i: usize) {
    // No borrow of the window state is held while the chooser runs: it pumps messages (timers, activation).
    let (owner, initial) = {
        let st = state();
        (
            st.hwnd,
            st.model
                .value(i)
                .as_str()
                .and_then(theme::hex_to_colorref)
                .unwrap_or(0),
        )
    };
    let mut custom = [0x00FF_FFFFu32; 16];
    let chosen = unsafe {
        let mut cc: CHOOSECOLORW = std::mem::zeroed();
        cc.lStructSize = std::mem::size_of::<CHOOSECOLORW>() as u32;
        cc.hwndOwner = owner;
        cc.rgbResult = initial;
        cc.lpCustColors = custom.as_mut_ptr();
        cc.Flags = CC_RGBINIT | CC_FULLOPEN;
        (ChooseColorW(&mut cc) != 0).then_some(cc.rgbResult)
    };
    let ctl = entry_control(state(), i);
    if let (Some(color), Some(ctl)) = (chosen, ctl) {
        set_text(ctl, &theme::colorref_to_hex(color)); // EN_CHANGE then validates and saves it
    }
}

/// The colour setting whose swatch (the left part of its field) is at (x, y) on the page.
fn swatch_at(st: &State, x: i32, y: i32) -> Option<usize> {
    let s = |px: i32| mul(px, st.dpi);
    if let Some(i) = st.browser.editing
        && i < st.model.entries.len()
        && matches!(control_for(&st.model.entries[i]), Control::Color)
    {
        let f = st.editor_field_rc;
        if x >= f.left && x < f.left + s(36) && y >= f.top && y < f.bottom {
            return Some(i);
        }
    }
    st.rows.iter().find_map(|r| {
        let (f, i) = (r.field?, r.entry?);
        (r.swatch && x >= f.left && x < f.left + s(36) && y >= f.top && y < f.bottom).then_some(i)
    })
}

fn pt_in(rc: RECT, x: i32, y: i32) -> bool {
    x >= rc.left && x < rc.right && y >= rc.top && y < rc.bottom
}

unsafe extern "system" fn search_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    unsafe {
        let p = STATE.load(Ordering::Relaxed);
        if !p.is_null() {
            let s = &mut *p;
            match msg {
                WM_KEYDOWN => {
                    let key = wp as u16 as u32;
                    match key {
                        VK_ESCAPE_KEY => {
                            clear_search_and_filter(s);
                            return 0;
                        }
                        0x26 | 0x28 => {
                            let delta = if key == 0x28 { 1 } else { -1 };
                            move_selection(s, delta);
                            return 0;
                        }
                        VK_RETURN_KEY => {
                            if let Some(entry) = s.browser.selected {
                                open_editor_action(s, entry);
                            }
                            return 0;
                        }
                        _ => (),
                    }
                }
                WM_SETFOCUS | WM_KILLFOCUS => {
                    InvalidateRect(s.page, &s.search_rc, 0);
                }
                WM_GETDLGCODE => {
                    let base = DefSubclassProc(hwnd, msg, wp, lp);
                    if lp != 0 {
                        let m = &*(lp as *const MSG);
                        if m.message == WM_KEYDOWN
                            && matches!(
                                m.wParam as u32,
                                VK_ESCAPE_KEY | VK_RETURN_KEY | 0x26 | 0x28 | 0x24 | 0x23
                            )
                        {
                            return base | DLGC_WANTALLKEYS as LRESULT;
                        }
                    }
                    return base;
                }
                _ => (),
            }
        }
        DefSubclassProc(hwnd, msg, wp, lp)
    }
}

unsafe extern "system" fn results_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        let p = STATE.load(Ordering::Relaxed);
        if p.is_null() {
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        let s = &mut *p;
        match msg {
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let hdc = BeginPaint(hwnd, &mut ps);
                let mut rc: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &mut rc);
                buffered(hdc, rc, |c| paint_results(s, c, rc));
                EndPaint(hwnd, &ps);
                0
            }
            WM_PRINTCLIENT => {
                let hdc = wp as HDC;
                let mut rc: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &mut rc);
                buffered(hdc, rc, |c| paint_results(s, c, rc));
                0
            }
            WM_GETDLGCODE => {
                let mut code = DLGC_WANTARROWS as LRESULT;
                if lp != 0 {
                    let m = &*(lp as *const MSG);
                    if m.message == WM_KEYDOWN
                        && matches!(
                            m.wParam as u32,
                            VK_ESCAPE_KEY | VK_RETURN_KEY | 0x26 | 0x28 | 0x24 | 0x23
                        )
                    {
                        code |= DLGC_WANTALLKEYS as LRESULT;
                    }
                }
                code
            }
            WM_SETFOCUS | WM_KILLFOCUS => {
                InvalidateRect(hwnd, std::ptr::null(), 0);
                0
            }
            WM_KEYDOWN => {
                let key = wp as u16 as u32;
                let main = s.hwnd;
                match key {
                    0x26 => {
                        PostMessageW(main, WM_RESULTS_ACTION, RA_UP, 0);
                    }
                    0x28 => {
                        PostMessageW(main, WM_RESULTS_ACTION, RA_DOWN, 0);
                    }
                    0x24 => {
                        PostMessageW(main, WM_RESULTS_ACTION, RA_FIRST, 0);
                    }
                    0x23 => {
                        PostMessageW(main, WM_RESULTS_ACTION, RA_LAST, 0);
                    }
                    VK_RETURN_KEY => {
                        PostMessageW(main, WM_RESULTS_ACTION, RA_OPEN, 0);
                    }
                    VK_ESCAPE_KEY => {
                        PostMessageW(main, WM_RESULTS_ACTION, RA_BACK, 0);
                    }
                    _ => (),
                }
                0
            }
            WM_LBUTTONDOWN => {
                let y = ((lp >> 16) & 0xFFFF) as i16 as i32;
                let main = s.hwnd;
                if let Some(entry) = result_row_at(s, y) {
                    PostMessageW(main, WM_RESULTS_ACTION, RA_CLICK, entry as isize);
                } else if s.browser.results.is_empty() {
                    PostMessageW(main, WM_RESULTS_ACTION, RA_BACK, 0);
                }
                0
            }
            WM_LBUTTONDBLCLK => {
                let y = ((lp >> 16) & 0xFFFF) as i16 as i32;
                let main = s.hwnd;
                if let Some(entry) = result_row_at(s, y) {
                    PostMessageW(main, WM_RESULTS_ACTION, RA_DBLCLICK, entry as isize);
                }
                0
            }
            WM_MOUSEWHEEL => SendMessageW(s.viewport, msg, wp, lp),
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

unsafe extern "system" fn page_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        let p = STATE.load(Ordering::Relaxed);
        if p.is_null() {
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        let s = &mut *p;
        match msg {
            WM_COMMAND => {
                row_command(s, lo(wp) as usize, hi(wp));
                0
            }
            WM_DRAWITEM => {
                draw_item(s, &*(lp as *const DRAWITEMSTRUCT));
                1
            }
            WM_CTLCOLOREDIT => {
                SetTextColor(wp as HDC, s.pal.text);
                SetBkColor(wp as HDC, s.pal.field);
                s.brushes.field as LRESULT
            }
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let hdc = BeginPaint(hwnd, &mut ps);
                buffered(hdc, ps.rcPaint, |c| paint_page(s, c, ps.rcPaint));
                EndPaint(hwnd, &ps);
                0
            }
            WM_PRINTCLIENT => {
                let hdc = wp as HDC;
                let mut rc: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &mut rc);
                buffered(hdc, rc, |c| paint_page(s, c, rc));
                0
            }
            WM_LBUTTONDOWN => {
                let x = (lp & 0xFFFF) as i16 as i32;
                let y = ((lp >> 16) & 0xFFFF) as i16 as i32;
                let search = s.search_rc;
                if search.right > search.left && pt_in(search, x, y) {
                    if !s.browser.query.is_empty() && x >= search.right - mul(74, s.dpi) {
                        clear_search_and_filter(s);
                    } else if !s.search_box.is_null() {
                        SetFocus(s.search_box);
                    }
                    return 0;
                }
                if s.browser.mode == ViewMode::Results {
                    if pt_in(s.filter_all_rc, x, y) {
                        set_filter_from_click(s, false);
                        return 0;
                    }
                    if pt_in(s.filter_nd_rc, x, y) {
                        set_filter_from_click(s, true);
                        return 0;
                    }
                    if pt_in(s.back_rc, x, y) {
                        back_to_previous_section_action(s);
                        return 0;
                    }
                }
                if let Some(i) = swatch_at(s, x, y) {
                    pick_color(i);
                }
                0
            }
            WM_MOUSEWHEEL => SendMessageW(s.viewport, msg, wp, lp),
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

unsafe extern "system" fn viewport_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        let p = STATE.load(Ordering::Relaxed);
        if p.is_null() {
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        let s = &mut *p;
        match msg {
            WM_ERASEBKGND => erase(hwnd, wp as HDC, s.brushes.bg),
            WM_PRINTCLIENT => {
                erase(hwnd, wp as HDC, s.brushes.bg);
                0
            }
            WM_VSCROLL | WM_MOUSEWHEEL => {
                let line = mul(40, s.dpi);
                let mut view: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &mut view);
                let delta = ((wp >> 16) as u16 as i16) as i32;
                s.scroll = if msg == WM_MOUSEWHEEL {
                    s.scroll - delta * line * 3 / 120
                } else {
                    match lo(wp) as i32 {
                        SB_LINEUP => s.scroll - line,
                        SB_LINEDOWN => s.scroll + line,
                        SB_PAGEUP => s.scroll - view.bottom,
                        SB_PAGEDOWN => s.scroll + view.bottom,
                        SB_THUMBTRACK | SB_THUMBPOSITION => hi(wp) as i32,
                        _ => s.scroll,
                    }
                };
                apply_scroll(s);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

fn nav_index(st: &State, y: i32) -> Option<usize> {
    let s = |px: i32| mul(px, st.dpi);
    let rel = y - s(72);
    (rel >= 0 && rel % s(44) < s(40) && ((rel / s(44)) as usize) < st.pages.len())
        .then_some((rel / s(44)) as usize)
}

unsafe extern "system" fn nav_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        let p = STATE.load(Ordering::Relaxed);
        if p.is_null() {
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        let s = &mut *p;
        match msg {
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                paint_nav(s, hwnd);
                0
            }
            WM_PRINTCLIENT => {
                let hdc = wp as HDC;
                let mut rc: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &mut rc);
                buffered(hdc, rc, |c| paint_nav_canvas(s, c, rc));
                0
            }
            WM_GETDLGCODE => DLGC_WANTARROWS as LRESULT,
            WM_LBUTTONDOWN => {
                SetFocus(hwnd);
                if let Some(n) = nav_index(s, (lp >> 16) as i16 as i32) {
                    select_page(s, n);
                }
                0
            }
            WM_MOUSEMOVE => {
                let over = nav_index(s, (lp >> 16) as i16 as i32);
                if over != s.nav_hover {
                    s.nav_hover = over;
                    track_leave(hwnd);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                0
            }
            WM_MOUSELEAVE => {
                s.nav_hover = None;
                InvalidateRect(hwnd, std::ptr::null(), 0);
                0
            }
            WM_KEYDOWN => {
                match wp as u16 {
                    VK_UP if s.selected > 0 => select_page(s, s.selected - 1),
                    VK_DOWN => select_page(s, s.selected + 1),
                    _ => (),
                }
                0
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

unsafe extern "system" fn main_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        let p = STATE.load(Ordering::Relaxed);
        if p.is_null() {
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        let s = &mut *p;
        match msg {
            WM_GETMINMAXINFO => {
                let r = DefWindowProcW(hwnd, msg, wp, lp);
                let mm = &mut *(lp as *mut MINMAXINFO);
                let dpi = GetDpiForWindow(hwnd).max(96);
                let mut outer = rect(
                    0,
                    0,
                    mul(MIN_CLIENT_LOGICAL_W, dpi),
                    mul(MIN_CLIENT_LOGICAL_H, dpi),
                );
                AdjustWindowRectEx(
                    &mut outer,
                    WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                    0,
                    WS_EX_CONTROLPARENT,
                );
                mm.ptMinTrackSize.x = mm.ptMinTrackSize.x.max(outer.right - outer.left);
                mm.ptMinTrackSize.y = mm.ptMinTrackSize.y.max(outer.bottom - outer.top);
                r
            }
            WM_SIZE => {
                if wp as u32 != SIZE_MINIMIZED {
                    layout(s);
                    SetTimer(hwnd, TIMER_REBUILD, 120, None);
                }
                0
            }
            WM_TIMER => {
                match wp {
                    TIMER_SAVE if s.scheduler.take_due(Instant::now()) => flush_save(s),
                    TIMER_REBUILD => {
                        KillTimer(hwnd, TIMER_REBUILD);
                        build_page(s);
                    }
                    TIMER_ANIM => {
                        if s.animations && IsWindowVisible(hwnd) != 0 {
                            // Only the sidebar glyphs animate: never repaint the settings rows and
                            // fields at animation cadence.
                            InvalidateRect(s.nav, std::ptr::null(), 0);
                            if !s.results_ctl.is_null() {
                                InvalidateRect(s.results_ctl, std::ptr::null(), 0);
                            }
                        }
                    }
                    _ => (),
                }
                0
            }
            WM_INSTALL_DONE | WM_UNINSTALL_DONE => {
                let text = *Box::from_raw(lp as *mut String);
                job_done(s, msg, wp == 1, text);
                0
            }
            WM_RELOAD_DONE => {
                let text = *Box::from_raw(lp as *mut String);
                let outcome = if wp == 1 { Ok(()) } else { Err(text) };
                s.reload = ReloadState::after_commit_attempt(outcome);
                invalidate_header(s);
                0
            }
            WM_RESULTS_ACTION => {
                match wp {
                    RA_UP => move_selection(s, -1),
                    RA_DOWN => move_selection(s, 1),
                    RA_FIRST => {
                        if let Some(&first) = s.browser.results.first() {
                            select_result_entry(s, first, true);
                            ensure_selected_visible(s);
                        }
                    }
                    RA_LAST => {
                        if let Some(&last) = s.browser.results.last() {
                            select_result_entry(s, last, true);
                            ensure_selected_visible(s);
                        }
                    }
                    RA_OPEN => {
                        if let Some(entry) = s.browser.selected {
                            open_editor_action(s, entry);
                        }
                    }
                    RA_BACK => clear_search_and_filter(s),
                    RA_CLICK => {
                        let entry = lp as usize;
                        select_result_entry(s, entry, true);
                        if s.narrow && s.browser.selected == Some(entry) {
                            open_editor_action(s, entry);
                        }
                    }
                    RA_DBLCLICK => {
                        let entry = lp as usize;
                        select_result_entry(s, entry, true);
                        if s.browser.selected == Some(entry) {
                            open_editor_action(s, entry);
                        }
                    }
                    _ => (),
                }
                0
            }
            WM_FIELD_ACTION => {
                let entry = lp as usize;
                match wp {
                    FA_RESTORE => restore_entry(s, entry),
                    FA_SHIFT_TAB => {
                        if s.browser.editing == Some(entry) {
                            s.browser.editing = None;
                            build_page(s);
                            if !s.results_ctl.is_null() {
                                SetFocus(s.results_ctl);
                            }
                        }
                    }
                    _ => (),
                }
                0
            }
            WM_CTLCOLORSTATIC => {
                SetTextColor(wp as HDC, s.pal.error);
                SetBkColor(wp as HDC, s.pal.bg);
                s.brushes.bg as LRESULT
            }
            WM_ERASEBKGND => erase(hwnd, wp as HDC, s.brushes.bg),
            WM_PRINTCLIENT => {
                erase(hwnd, wp as HDC, s.brushes.bg);
                0
            }
            WM_SETTINGCHANGE => {
                if lp != 0 && wstr(lp as *const u16) == "ImmersiveColorSet" {
                    retheme(s);
                }
                // Windows' animation-effects switch can change while the window is open.
                sync_animations(s);
                0
            }
            WM_DPICHANGED => {
                set_dpi(s, hi(wp));
                let r = &*(lp as *const RECT);
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                let s = &mut *p; // SetWindowPos re-entered this procedure (WM_SIZE): take the state again
                KillTimer(hwnd, TIMER_REBUILD);
                layout(s);
                build_page(s);
                InvalidateRect(s.nav, std::ptr::null(), 1);
                0
            }
            WM_ACTIVATE => {
                if lo(wp) != 0 && !s.scheduler.pending() {
                    if stamp_of(&s.model.path) != s.stamp {
                        refresh_from_disk(s);
                    } else if s.pages.get(s.selected).map(|p| p.as_str()) == Some(NOTES_PAGE) {
                        build_page(s);
                    }
                }
                // Pause the ambient menu animation while another app has focus (budgeted for slow laptops).
                sync_animations(s);
                if s.animations {
                    if lo(wp) != 0 {
                        SetTimer(hwnd, TIMER_ANIM, 40, None);
                        InvalidateRect(s.nav, std::ptr::null(), 0);
                        if !s.results_ctl.is_null() {
                            InvalidateRect(s.results_ctl, std::ptr::null(), 0);
                        }
                    } else {
                        KillTimer(hwnd, TIMER_ANIM);
                    }
                }
                0
            }
            WM_CLOSE => {
                if !close_allowed(s.install_busy) {
                    return 0; // an install or uninstall is still running in this process
                }
                flush_save(s);
                DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

fn register(name: &str, proc: WNDPROC, style: u32, bg: HBRUSH) {
    unsafe {
        let class = wide(name);
        let wc = WNDCLASSW {
            style,
            lpfnWndProc: proc,
            hInstance: GetModuleHandleW(std::ptr::null()),
            hIcon: theme::app_icon(32),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: bg,
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
    }
}

/// Create the settings window and its child controls, hidden until the caller shows it.
/// Used by `run` and by the isolated visual/behaviour tests (temp planor.db, never the owner's).
fn create_settings_window(
    path: &Path,
    width_logical: i32,
    height_logical: i32,
) -> Result<*mut State> {
    let (model, load_problem) = match Model::load(path) {
        Ok(m) => (m, None),
        Err(e) => (Model::from_text(path, crate::EXAMPLE)?, Some(e.to_string())),
    };
    let blocked = Model::load_error(path).or(load_problem);
    let dark = theme::system_is_dark();
    let pal = theme::palette(dark);
    let mut pages: Vec<String> = model.sections.clone();
    pages.push(RULES_PAGE.into());
    pages.push(NOTES_PAGE.into());
    pages.push(INSTALL_PAGE.into());
    let init_bg = unsafe { CreateSolidBrush(pal.bg) };
    register(
        "PlanorSettings",
        Some(main_proc),
        CS_HREDRAW | CS_VREDRAW,
        init_bg,
    );
    register("PlanorViewport", Some(viewport_proc), 0, init_bg);
    register("PlanorPage", Some(page_proc), 0, init_bg);
    register("PlanorNav", Some(nav_proc), 0, init_bg);
    register("PlanorResults", Some(results_proc), CS_DBLCLKS, init_bg);
    unsafe {
        let dpi = GetDpiForSystem();
        let instance = GetModuleHandleW(std::ptr::null());
        let style = WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN;
        let mut outer = rect(0, 0, mul(width_logical, dpi), mul(height_logical, dpi));
        AdjustWindowRectEx(&mut outer, style, 0, WS_EX_CONTROLPARENT);
        let (win_w, win_h) = (outer.right - outer.left, outer.bottom - outer.top);
        // Unit/UI tests create a real top-level window: keep it hidden, off-screen, tool-window
        // and non-activating so it can never cover, steal focus from or appear over the desktop.
        #[cfg(test)]
        let (style, ex_style, win_x, win_y) =
            crate::win32::test_windows::safe_test_window_params(style, WS_EX_CONTROLPARENT)
                .expect("safe settings test window");
        #[cfg(not(test))]
        let (ex_style, win_x, win_y) = (WS_EX_CONTROLPARENT, CW_USEDEFAULT, CW_USEDEFAULT);
        let hwnd = CreateWindowExW(
            ex_style,
            wide("PlanorSettings").as_ptr(),
            wide("Planor Settings").as_ptr(),
            style,
            win_x,
            win_y,
            win_w,
            win_h,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return Err("cannot create the settings window".into());
        }
        #[cfg(test)]
        if let Err(e) = crate::win32::test_windows::certify_test_window(hwnd, "settings-ui", true) {
            DestroyWindow(hwnd);
            return Err(e.into());
        }
        let mk = |class: &str, style: u32, ex: u32, id: usize| {
            CreateWindowExW(
                ex,
                wide(class).as_ptr(),
                wide("").as_ptr(),
                style | WS_CHILD | WS_VISIBLE,
                0,
                0,
                0,
                0,
                hwnd,
                id as isize as HMENU,
                instance,
                std::ptr::null(),
            )
        };
        let nav = mk("PlanorNav", WS_TABSTOP, 0, 100);
        let banner = mk("STATIC", 0, 0, BANNER_ID);
        let viewport = mk(
            "PlanorViewport",
            WS_VSCROLL | WS_CLIPCHILDREN,
            WS_EX_CONTROLPARENT,
            0,
        );
        let page = CreateWindowExW(
            WS_EX_CONTROLPARENT,
            wide("PlanorPage").as_ptr(),
            wide("").as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_CLIPCHILDREN,
            0,
            0,
            0,
            0,
            viewport,
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        );
        let search_box = CreateWindowExW(
            0,
            wide("EDIT").as_ptr(),
            wide("").as_ptr(),
            (ES_AUTOHSCROLL as u32) | WS_CHILD | WS_VISIBLE | WS_TABSTOP,
            0,
            0,
            10,
            10,
            page,
            SEARCH_ID as isize as HMENU,
            instance,
            std::ptr::null(),
        );
        let fonts = make_fonts(dpi);
        SendMessageW(search_box, WM_SETFONT, fonts.body as usize, 1);
        let cue = wide("Search all settings");
        SendMessageW(search_box, EM_SETCUEBANNER, 1, cue.as_ptr() as isize);
        SetWindowSubclass(search_box, Some(search_proc), 4, 0);
        let animations = ui_motion_enabled(
            model_bool(&model, "animation", "follow_reduced_motion").unwrap_or(true),
            crate::win32::os_animations_enabled(),
        );
        let boxed = Box::new(State {
            hwnd,
            nav,
            banner,
            viewport,
            page,
            search_box,
            results_ctl: std::ptr::null_mut(),
            menu_btn: std::ptr::null_mut(),
            model,
            blocked: blocked.clone(),
            banner_text: String::new(),
            pages,
            selected: 0,
            dark,
            pal,
            accent: accent_for(dark),
            brushes: make_brushes(&pal),
            fonts,
            dpi,
            page_w: 0,
            content_h: 0,
            scroll: 0,
            rows: vec![],
            kids: vec![],
            hover: std::ptr::null_mut(),
            nav_hover: None,
            new_matcher: crate::settings_model::RuleMatch::Process,
            new_action: crate::settings_model::RuleAction::Ignore,
            install: install_view(),
            install_note: String::new(),
            db_note: String::new(),
            notes: vec![],
            notes_total: 0,
            notes_note: String::new(),
            install_busy: false,
            delete_config: false,
            scheduler: SaveScheduler::new(Duration::from_millis(250)),
            stamp: stamp_of(path),
            quiet: false,
            animations,
            ambient: Instant::now(),
            browser: BrowserState::new(),
            narrow: false,
            editor_ctl: std::ptr::null_mut(),
            editor_reset: std::ptr::null_mut(),
            editor_restore: std::ptr::null_mut(),
            editor_show: std::ptr::null_mut(),
            editor_edit: std::ptr::null_mut(),
            editor_back: std::ptr::null_mut(),
            editor_field_rc: rect(0, 0, 0, 0),
            reload: ReloadState::Idle,
            last_save_error: None,
            warning_note: None,
            results_rect: rect(0, 0, 0, 0),
            panel_rect: rect(0, 0, 0, 0),
            filter_all_rc: rect(0, 0, 0, 0),
            filter_nd_rc: rect(0, 0, 0, 0),
            filter_outer_rc: rect(0, 0, 0, 0),
            back_rc: rect(0, 0, 0, 0),
            search_rc: rect(0, 0, 0, 0),
            section_warning: None,
        });
        let ptr = Box::into_raw(boxed);
        STATE.store(ptr, Ordering::Relaxed);
        let s = &mut *ptr;
        SendMessageW(banner, WM_SETFONT, s.fonts.body as usize, 1);
        theme::apply_window(hwnd, dark);
        theme::apply_control(viewport, dark);
        if let Some(e) = blocked {
            s.banner_text = format!("{SYNTAX_ERROR}  ({e})");
            set_text(banner, &s.banner_text.clone());
        }
        Ok(ptr)
    }
}

/// Open the settings window and run until it is closed.
pub fn run(path: &Path) -> Result<()> {
    let Some(_guard) = single_instance() else {
        return Ok(());
    };
    theme::enable_app_dark_mode();
    let mut gdiplus_token = 0usize;
    unsafe {
        let input = GdiplusStartupInput {
            GdiplusVersion: 1,
            DebugEventCallback: 0,
            SuppressBackgroundThread: 0,
            SuppressExternalCodecs: 0,
        };
        GdiplusStartup(&mut gdiplus_token, &input, std::ptr::null_mut());
    }
    let ptr = create_settings_window(path, 1100, 760)?;
    unsafe {
        let s = &mut *ptr;
        layout(s);
        build_page(s);
        ShowWindow(s.hwnd, SW_SHOW);
        UpdateWindow(s.hwnd);
        if s.animations {
            SetTimer(s.hwnd, TIMER_ANIM, 40, None);
        }
        if s.narrow {
            SetFocus(s.search_box);
        } else {
            SetFocus(s.nav);
        }
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            if msg.message == WM_KEYDOWN
                && msg.wParam as u32 == VK_F_KEY
                && GetKeyState(VK_CONTROL as i32) < 0
            {
                focus_search(state());
                continue;
            }
            if IsDialogMessageW(s.hwnd, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        GdiplusShutdown(gdiplus_token);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn temp(name: &str, text: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("planor-ui-{name}-{}.toml", std::process::id()));
        std::fs::write(&p, text).unwrap();
        p
    }
    /// Clear the read-only attribute of `p` so the test can write the file again.
    fn make_writable(p: &Path) {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = p
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            windows_sys::Win32::Storage::FileSystem::SetFileAttributesW(
                wide.as_ptr(),
                windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL,
            );
        }
    }
    fn idx(m: &Model, s: &str, k: &str) -> usize {
        m.entries
            .iter()
            .position(|e| e.section == s && e.key == k)
            .unwrap()
    }

    #[test]
    fn control_for_maps_every_example_entry() {
        let m = Model::from_text(Path::new("planor.toml"), crate::EXAMPLE).unwrap();
        for e in &m.entries {
            let c = control_for(e);
            match (&e.default, e.section.as_str()) {
                (toml::Value::Boolean(_), _) => assert_eq!(c, Control::Check, "{}", e.key),
                (toml::Value::Integer(_), _) => {
                    assert_eq!(c, Control::Number { float: false }, "{}", e.key)
                }
                (toml::Value::Float(_), _) => {
                    assert_eq!(c, Control::Number { float: true }, "{}", e.key)
                }
                (_, "hotkeys") => assert_eq!(c, Control::Hotkey, "{}", e.key),
                _ => assert_ne!(
                    c,
                    Control::Text,
                    "{} should have a dedicated control",
                    e.key
                ),
            }
        }
        assert!(matches!(
            control_for(&m.entries[idx(&m, "animation", "curve")]),
            Control::Choice(_)
        ));
        assert_eq!(
            control_for(&m.entries[idx(&m, "borders", "focused_color")]),
            Control::Color
        );
        assert_eq!(
            control_for(&m.entries[idx(&m, "hotkeys", "focus_left")]),
            Control::Hotkey
        );
    }

    #[test]
    fn save_scheduler_coalesces_bursts() {
        let t0 = Instant::now();
        let mut s = SaveScheduler::new(Duration::from_millis(250));
        for ms in [0, 40, 90, 200] {
            s.touch(t0 + Duration::from_millis(ms));
        }
        assert!(!s.take_due(t0 + Duration::from_millis(449)));
        assert!(s.take_due(t0 + Duration::from_millis(450)));
        assert!(
            !s.take_due(t0 + Duration::from_millis(2000)),
            "one save per burst"
        );
    }

    #[test]
    fn apply_change_keeps_external_edit() {
        let p = temp("external", "[layout]\ngap_px = 6\n");
        let mut m = Model::load(&p).unwrap();
        std::fs::write(&p, "[layout]\ngap_px = 9\n").unwrap(); // a hand edit while the window is open
        let width = idx(&m, "borders", "width_px");
        apply_change(&mut m, width, toml::Value::Integer(4)).unwrap();
        save_guarded(&mut m).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("gap_px = 9"), "hand edit kept: {text}");
        assert!(text.contains("width_px = 4"), "window edit saved: {text}");
    }

    #[test]
    fn two_quick_edits_both_survive_until_the_save() {
        let p = temp("burst", "[layout]\ngap_px = 6\n");
        let mut m = Model::load(&p).unwrap();
        let (gap, width) = (idx(&m, "layout", "gap_px"), idx(&m, "borders", "width_px"));
        apply_change(&mut m, gap, toml::Value::Integer(8)).unwrap();
        apply_change(&mut m, width, toml::Value::Integer(5)).unwrap(); // must not reload over the unsaved first edit
        save_guarded(&mut m).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(
            text.contains("gap_px = 8") && text.contains("width_px = 5"),
            "{text}"
        );
    }

    #[test]
    fn invalid_file_blocks_editing() {
        let broken = "[layout\ngap_px = ";
        let p = temp("broken", broken);
        let mut m = Model::from_text(&p, crate::EXAMPLE).unwrap();
        let gap = idx(&m, "layout", "gap_px");
        assert!(apply_change(&mut m, gap, toml::Value::Integer(3)).is_err());
        assert!(save_guarded(&mut m).is_err());
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            broken,
            "the file is never overwritten"
        );
    }

    #[test]
    fn hotkey_text_matches_example_style() {
        assert_eq!(
            hotkey_text(false, true, false, false, 0x25).as_deref(),
            Some("Alt+Left")
        );
        assert_eq!(
            hotkey_text(true, true, true, false, 0x08).as_deref(),
            Some("Ctrl+Alt+Shift+Backspace")
        );
        assert_eq!(
            hotkey_text(false, true, true, false, 0x27).as_deref(),
            Some("Alt+Shift+Right")
        );
        assert_eq!(
            hotkey_text(false, true, false, false, 0xDD).as_deref(),
            Some("Alt+]")
        );
        assert_eq!(
            hotkey_text(false, true, false, false, 0x53).as_deref(),
            Some("Alt+S")
        );
        assert_eq!(
            hotkey_text(true, false, false, true, 0x31).as_deref(),
            Some("Ctrl+Win+1")
        );
    }

    #[test]
    fn hotkey_text_rejects_unsupported_keys_and_bare_keys() {
        assert_eq!(
            hotkey_text(false, true, false, false, 0x74),
            None,
            "F5 cannot be bound"
        );
        assert_eq!(
            hotkey_text(false, false, false, false, 0x41),
            None,
            "a bare key would hijack typing"
        );
        assert_eq!(
            hotkey_text(true, false, false, false, 0x10),
            None,
            "Shift alone is not a key"
        );
    }

    #[test]
    fn hotkey_text_always_valid() {
        let vks = [0x25, 0x26, 0x27, 0x28, 0x08, 0xDB, 0xDD]
            .into_iter()
            .chain(0x30..=0x39)
            .chain(0x41..=0x5A);
        for vk in vks {
            for mods in 0..16u8 {
                let (c, a, s, w) = (mods & 1 != 0, mods & 2 != 0, mods & 4 != 0, mods & 8 != 0);
                if let Some(t) = hotkey_text(c, a, s, w, vk) {
                    assert!(crate::settings_model::hotkey_valid(&t), "{t}");
                } else {
                    assert_eq!(mods, 0, "vk {vk:#x} with modifiers {mods} must be accepted");
                }
            }
        }
    }

    #[test]
    fn a_bad_hotkey_is_rejected_by_apply_change() {
        let p = temp("hotkey", "[hotkeys]\nfocus_left = \"Alt+Left\"\n");
        let mut m = Model::load(&p).unwrap();
        let i = idx(&m, "hotkeys", "focus_left");
        assert!(apply_change(&mut m, i, toml::Value::String("Banana".into())).is_err());
        assert!(!m.dirty);
        apply_change(&mut m, i, toml::Value::String("Alt+H".into())).unwrap();
        assert!(m.dirty);
    }

    #[test]
    fn apply_rules_keeps_external_edits_and_refuses_a_broken_file() {
        use crate::settings_model::{Rule, RuleAction, RuleMatch};
        let p = temp("rules", "[layout]\ngap_px = 6\n");
        let mut m = Model::load(&p).unwrap();
        std::fs::write(&p, "[layout]\ngap_px = 9\n").unwrap();
        let rule = Rule {
            matcher: RuleMatch::Process,
            value: "Calc.exe".into(),
            action: RuleAction::Float,
        };
        apply_rules(&mut m, &[rule]).unwrap();
        save_guarded(&mut m).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(
            text.contains("gap_px = 9") && text.contains("Calc.exe"),
            "{text}"
        );
        let broken = temp("rules-broken", "[layout\n");
        let mut m2 = Model::from_text(&broken, crate::EXAMPLE).unwrap();
        assert!(apply_rules(&mut m2, &[]).is_err());
    }

    #[test]
    fn autostart_disabled_until_running_from_install() {
        let v = InstallView {
            installed: true,
            running_installed: false,
            autostart: false,
        };
        let b = button_states(&v);
        assert!(!b.autostart_enabled);
        assert!(!b.note.is_empty(), "the reason is shown");
        let b = button_states(&InstallView {
            installed: false,
            running_installed: false,
            autostart: false,
        });
        assert!(
            !b.autostart_enabled && b.note.contains("Install Planor"),
            "{}",
            b.note
        );
        let b = button_states(&InstallView {
            installed: true,
            running_installed: true,
            autostart: true,
        });
        assert!(b.autostart_enabled);
    }

    #[test]
    fn uninstall_enabled_only_when_installed() {
        assert!(
            !button_states(&InstallView {
                installed: false,
                running_installed: false,
                autostart: false
            })
            .uninstall_enabled
        );
        assert!(
            button_states(&InstallView {
                installed: true,
                running_installed: false,
                autostart: false
            })
            .uninstall_enabled
        );
        assert!(
            button_states(&InstallView {
                installed: true,
                running_installed: true,
                autostart: false
            })
            .uninstall_enabled
        );
    }

    #[test]
    fn install_button_label_reinstalls() {
        let label = |installed, running_installed| {
            button_states(&InstallView {
                installed,
                running_installed,
                autostart: false,
            })
        };
        assert_eq!(label(false, false).install_label, "Install");
        assert_eq!(label(true, false).install_label, "Reinstall");
        let running = label(true, true);
        assert_eq!(running.install_label, "Installed");
        assert!(
            !running.install_enabled,
            "cannot copy the running installed exe over itself"
        );
        assert!(label(true, false).install_enabled && label(false, false).install_enabled);
    }

    #[test]
    fn a_failed_save_forgets_the_pending_edit_so_later_hand_edits_survive() {
        let p = temp("failsave", "[layout]\ngap_px = 6\n");
        let mut m = Model::load(&p).unwrap();
        let gap = idx(&m, "layout", "gap_px");
        apply_change(&mut m, gap, toml::Value::Integer(8)).unwrap();
        let mut perms = std::fs::metadata(&p).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&p, perms.clone()).unwrap();
        assert!(save_guarded(&mut m).is_err(), "the file is locked");
        assert!(
            !m.dirty,
            "the unsaved edit is dropped, not kept to overwrite the file later"
        );
        make_writable(&p);
        std::fs::write(&p, "[layout]\ngap_px = 6\n[borders]\nwidth_px = 3\n").unwrap(); // edited in Notepad meanwhile
        let peek = idx(&m, "layout", "peek_width_px");
        apply_change(&mut m, peek, toml::Value::Integer(50)).unwrap();
        save_guarded(&mut m).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(
            text.contains("width_px = 3") && text.contains("peek_width_px = 50"),
            "{text}"
        );
    }

    #[test]
    fn the_window_stays_open_while_an_install_job_runs() {
        assert!(!close_allowed(true));
        assert!(close_allowed(false));
    }
    #[test]
    fn invalid_value_is_rejected_and_not_saved() {
        let p = temp("invalid", "[layout]\ngap_px = 6\n");
        let mut m = Model::load(&p).unwrap();
        let gap = idx(&m, "layout", "gap_px");
        assert!(apply_change(&mut m, gap, toml::Value::Integer(-1)).is_err());
        assert!(!m.dirty);
    }

    #[test]
    fn note_formatting_helpers_handle_whitespace_empty_and_counts() {
        assert_eq!(
            format_note_title("  line one\n\tline two  "),
            "line one line two"
        );
        assert_eq!(format_note_title("   \n  "), "(empty note)");

        let row = crate::db::NoteRow {
            id: 42,
            session_id: 1,
            incident_id: Some(7),
            created_at_ms: 0,
            created_local: "2026-12-08 13:04:55".into(),
            slug: "glitch".into(),
            text: "glitch".into(),
            status: "open".into(),
            has_screenshot: true,
            trace_count: 1,
            mark_count: 3,
            video_frame_count: 12,
        };
        assert_eq!(
            format_note_meta(&row),
            "#42 \u{00B7} 2026-12-08 13:04 \u{00B7} screenshot \u{00B7} 1 trace \u{00B7} 3 marks \u{00B7} 12 video frames"
        );

        assert!(format_notes_summary(0, 0).contains("No saved notes"));
        assert!(format_notes_summary(1, 1).starts_with("1 saved note."));
        assert!(format_notes_summary(5, 5).starts_with("5 saved notes."));
        assert!(format_notes_summary(250, 200).contains("Showing newest 200 of 250"));
    }

    /// #197: only startup-only settings carry a restart note; it is shown in the card description.
    #[test]
    fn restart_exceptions_are_explained_and_everything_else_is_live() {
        let m = Model::from_text(Path::new("planor.toml"), crate::EXAMPLE).unwrap();
        for e in &m.entries {
            let note = restart_note(&e.key);
            let desc = description_for(e);
            if let Some(n) = note {
                assert!(
                    desc.contains(n),
                    "{}: description carries the restart note",
                    e.key
                );
            }
            if e.key == "tile_existing_on_startup" {
                assert!(note.is_some(), "startup-only setting explains itself");
            } else {
                assert!(note.is_none(), "{} hot-applies", e.key);
            }
        }
    }

    /// #202: reduced motion keeps the menu visuals static; active motion varies over time.
    #[test]
    fn menu_motion_honours_reduced_motion_and_stays_static() {
        assert!(ui_motion_enabled(true, true));
        assert!(!ui_motion_enabled(true, false));
        assert!(
            ui_motion_enabled(false, false),
            "following off keeps motion"
        );
        for page in [
            "layout",
            "borders",
            "animation",
            "touchpad",
            "mouse",
            "diagnostics",
            "hotkeys",
            NOTES_PAGE,
            INSTALL_PAGE,
            RULES_PAGE,
        ] {
            let a = vignette_shift(page, 0.2, false);
            let b = vignette_shift(page, 0.7, false);
            assert!(
                (a - b).abs() > 1e-4,
                "{page}: active motion changes over time"
            );
            assert_eq!(
                vignette_shift(page, 0.2, true),
                0.0,
                "{page}: reduced static"
            );
            assert_eq!(
                vignette_shift(page, 0.7, true),
                0.0,
                "{page}: reduced static"
            );
        }
        assert!((0.0..=1.0).contains(&nav_wave(0.33, 1.2)));
        assert_eq!(vignette_clock(3.5, true), 0.0);
        assert_eq!(vignette_clock(3.5, false), 3.5);
        for i in 0..5 {
            let a = diagnostic_bar_height(i, 0.2, false);
            let b = diagnostic_bar_height(i, 0.7, false);
            assert!((a - b).abs() > 1e-4, "diagnostics bar {i} animates");
            assert_eq!(
                diagnostic_bar_height(i, 0.2, true),
                diagnostic_bar_height(i, 0.7, true),
                "diagnostics bar {i} is static under reduced motion"
            );
        }
    }

    #[test]
    fn model_bool_reads_the_effective_setting() {
        let p = temp("model-bool", "[animation]\nfollow_reduced_motion = false\n");
        let m = Model::load(&p).unwrap();
        assert_eq!(
            model_bool(&m, "animation", "follow_reduced_motion"),
            Some(false)
        );
        assert_eq!(model_bool(&m, "animation", "missing"), None);
    }
    // ---- isolated visual and behaviour checks (hidden windows, temp planor.db) ------------------------

    /// The hidden-window tests share the window STATE pointer and env; run them one at a time.
    static WINDOW_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn temp_db(name: &str) -> PathBuf {
        let p =
            std::env::temp_dir().join(format!("planor-ui-visual-{name}-{}.db", std::process::id()));
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", p.display()));
        }
        p
    }

    fn seed_visual_db(path: &Path) {
        let _ = crate::db::open_or_create(path).unwrap();
        let set = |section: &str, key: &str, v: toml::Value| {
            crate::db::set_setting(path, section, key, &v).unwrap();
        };
        set("layout", "gap_px", toml::Value::Integer(8));
        set(
            "layout",
            "drag_edge_scroll_percent",
            toml::Value::Integer(12),
        );
        set("animation", "drag_opacity", toml::Value::Float(0.7));
        set("touchpad", "swipe_drag_gain", toml::Value::Float(8.0));
    }

    fn start_gdiplus() -> usize {
        let mut token = 0usize;
        unsafe {
            let input = GdiplusStartupInput {
                GdiplusVersion: 1,
                DebugEventCallback: 0,
                SuppressBackgroundThread: 0,
                SuppressExternalCodecs: 0,
            };
            GdiplusStartup(&mut token, &input, std::ptr::null_mut());
        }
        token
    }

    /// RAII guard restoring the environment variables `isolated_env` overrides, so a settings
    /// test never leaks PLANOR_INSTANCE / PLANOR_THEME / PLANOR_TEST_MODE into parallel tests
    /// (sim_tests reads PLANOR_INSTANCE through `crate::instance()`).
    struct IsolatedEnvGuard {
        saved: [(&'static str, Option<std::ffi::OsString>); 3],
    }

    impl Drop for IsolatedEnvGuard {
        fn drop(&mut self) {
            unsafe {
                for (key, value) in &self.saved {
                    match value {
                        Some(v) => std::env::set_var(key, v),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
    }

    fn isolated_env() -> IsolatedEnvGuard {
        let keys = ["PLANOR_INSTANCE", "PLANOR_THEME", "PLANOR_TEST_MODE"];
        let saved = [
            (keys[0], std::env::var_os(keys[0])),
            (keys[1], std::env::var_os(keys[1])),
            (keys[2], std::env::var_os(keys[2])),
        ];
        unsafe {
            std::env::set_var("PLANOR_INSTANCE", format!("uitest-{}", std::process::id()));
            std::env::set_var("PLANOR_THEME", "light");
            std::env::set_var("PLANOR_TEST_MODE", "1");
        }
        IsolatedEnvGuard { saved }
    }

    unsafe fn destroy_settings(ptr: *mut State) {
        let s = unsafe { &mut *ptr };
        if !s.hwnd.is_null() {
            crate::win32::test_windows::verify_test_window_safe(s.hwnd as isize, "settings-ui");
            unsafe { DestroyWindow(s.hwnd) };
            crate::win32::test_windows::forget_test_window(s.hwnd as isize);
        }
        STATE.store(std::ptr::null_mut(), Ordering::Relaxed);
        drop(unsafe { Box::from_raw(ptr) });
    }

    /// A child control's rectangle in its page's client coordinates.
    fn control_rect(st: &State, hwnd: HWND) -> RECT {
        unsafe {
            let mut wr: RECT = std::mem::zeroed();
            let mut pr: RECT = std::mem::zeroed();
            GetWindowRect(hwnd, &mut wr);
            GetWindowRect(st.page, &mut pr);
            rect(
                wr.left - pr.left,
                wr.top - pr.top,
                wr.right - pr.left,
                wr.bottom - pr.top,
            )
        }
    }

    fn draw_field_text(st: &State, c: &Canvas, f: RECT, text: &str, swatch: bool, error: bool) {
        let s = |px: i32| mul(px, st.dpi);
        let x = f.left + s(12) + if swatch { s(28) } else { 0 };
        let color = if error { st.pal.text } else { st.pal.text };
        c.text(
            text,
            rect(x, f.top, f.right - s(10), f.bottom),
            st.fonts.body,
            color,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
    }

    /// Draw the native/owner-drawn controls that WM_PRINT cannot paint on a hidden window, using
    /// the same paint helpers the real window uses for owner-draw buttons and fields.
    fn overlay_native_controls(st: &State, c: &Canvas) {
        let s = |px: i32| mul(px, st.dpi);
        let pal = st.pal;
        // Search box: border/icons are painted by paint_page; the EDIT text/cue is native.
        if st.search_rc.right > st.search_rc.left {
            let rc = st.search_rc;
            let edit = rect(
                rc.left + s(34),
                rc.top + s(7),
                (rc.right - s(74)).max(rc.left + s(80)),
                rc.bottom - s(7),
            );
            let (text, color) = if st.browser.query.is_empty() {
                ("Search all settings".to_string(), pal.subtext)
            } else {
                (st.browser.query.clone(), pal.text)
            };
            c.text(
                &text,
                edit,
                if st.browser.query.is_empty() {
                    st.fonts.body
                } else {
                    st.fonts.body
                },
                color,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
        }
        if st.browser.mode == ViewMode::Results {
            if st.filter_all_rc.right > st.filter_all_rc.left {
                paint_filter_button(
                    st,
                    c,
                    st.filter_all_rc,
                    "All",
                    !st.browser.non_default,
                    false,
                );
            }
            if st.filter_nd_rc.right > st.filter_nd_rc.left {
                paint_filter_button(
                    st,
                    c,
                    st.filter_nd_rc,
                    "Non-default",
                    st.browser.non_default,
                    false,
                );
            }
        }
        if !st.menu_btn.is_null() && style_visible(st.menu_btn) {
            let rc = control_rect(st, st.menu_btn);
            c.fill(rc, pal.bg);
            c.text(
                "\u{E700}",
                rc,
                st.fonts.icon,
                pal.text,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
        }
        // Section cards and dedicated rows.
        for row in &st.rows {
            if let Some(i) = row.entry {
                let control = control_for(&st.model.entries[i]);
                if let Some(f) = row.field {
                    match control {
                        Control::Choice(_) => {
                            paint_dropdown(
                                st,
                                c,
                                f,
                                st.model.value(i).as_str().unwrap_or(""),
                                false,
                            );
                        }
                        Control::Check => (),
                        _ => {
                            let text = st
                                .browser
                                .drafts
                                .get(&i)
                                .cloned()
                                .unwrap_or_else(|| input_text(&st.model.value(i)));
                            let has_err = st.browser.errors.contains_key(&i);
                            draw_field_text(st, c, f, &text, row.swatch, has_err);
                        }
                    }
                }
                if !row.ctl.is_null() && matches!(control, Control::Check) {
                    let rc = control_rect(st, row.ctl);
                    let on = st.model.value(i).as_bool() == Some(true);
                    paint_switch(st, c, rc, on, false, false, false);
                }
                if !row.reset.is_null() && style_visible(row.reset) {
                    let rc = control_rect(st, row.reset);
                    let label = format!(
                        "Reset to {}",
                        display_value(&st.model.entries[i].key, &st.model.entries[i].default)
                    );
                    paint_text_button(st, c, rc, &label, false, false);
                }
            } else if !row.ctl.is_null() {
                let label = text_of(row.ctl);
                let rc = control_rect(st, row.ctl);
                if !label.is_empty() && is_edit(row.ctl) {
                    draw_field_text(st, c, rc, &label, false, false);
                } else if !label.is_empty() {
                    paint_text_button(st, c, rc, &label, false, false);
                }
                if !row.reset.is_null() && style_visible(row.reset) {
                    let rlabel = text_of(row.reset);
                    if !rlabel.is_empty() {
                        let rrc = control_rect(st, row.reset);
                        paint_text_button(st, c, rrc, &rlabel, false, false);
                    }
                }
            }
        }
        // Editor panel field and owner-drawn buttons.
        if let Some(entry) = preview_entry(st) {
            let editing = st.browser.editing == Some(entry);
            if editing && !st.editor_ctl.is_null() {
                let f = st.editor_field_rc;
                let control = control_for(&st.model.entries[entry]);
                match control {
                    Control::Choice(_) => paint_dropdown(
                        st,
                        c,
                        f,
                        st.model.value(entry).as_str().unwrap_or(""),
                        false,
                    ),
                    Control::Check => {
                        let on = st.model.value(entry).as_bool() == Some(true);
                        paint_switch(st, c, f, on, false, false, false);
                    }
                    _ => {
                        let text = st
                            .browser
                            .drafts
                            .get(&entry)
                            .cloned()
                            .unwrap_or_else(|| input_text(&st.model.value(entry)));
                        let has_err = st.browser.errors.contains_key(&entry);
                        draw_field_text(
                            st,
                            c,
                            f,
                            &text,
                            matches!(control, Control::Color),
                            has_err,
                        );
                    }
                }
            }
            for (hwnd, id) in [
                (st.editor_edit, EDITOR_EDIT),
                (st.editor_reset, EDITOR_RESET),
                (st.editor_restore, EDITOR_RESTORE),
                (st.editor_show, EDITOR_SHOW),
                (st.editor_back, EDITOR_BACK),
            ] {
                if !hwnd.is_null() && style_visible(hwnd) {
                    let rc = control_rect(st, hwnd);
                    if id == EDITOR_BACK {
                        c.fill(rc, pal.bg);
                    }
                    paint_editor_item(st, c, rc, id, false, false);
                }
            }
            if editing {
                // The hidden window cannot hold keyboard focus; draw the focus ring the real
                // window paints around the focused editor field.
                let f = st.editor_field_rc;
                if f.right > f.left {
                    c.rrect(
                        rect(f.left - s(4), f.top - s(4), f.right + s(4), f.bottom + s(4)),
                        s(8) as f32,
                        None,
                        Some((st.accent, 2.0)),
                    );
                }
            }
        }
    }

    /// Render the hidden settings window into a PNG: compose the page canvas, the results control
    /// canvas, the rail and the owner-drawn/native controls. Returns the client size used.
    unsafe fn capture_png(st: &mut State, out: &Path) -> std::result::Result<(), String> {
        use windows_sys::Win32::Graphics::Gdi::{
            BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC,
            CreateSolidBrush, DIB_RGB_COLORS, DeleteDC, DeleteObject, FillRect, GetDC, GetDIBits,
            ReleaseDC, SRCCOPY, SelectObject,
        };
        unsafe {
            let mut main_rc: RECT = std::mem::zeroed();
            GetClientRect(st.hwnd, &mut main_rc);
            let (w, h) = (main_rc.right, main_rc.bottom);
            if w <= 0 || h <= 0 {
                return Err("empty client rect".into());
            }
            let dpi = st.dpi;
            let s = |px: i32| mul(px, dpi);
            let banner_h = if st.banner_text.is_empty() { 0 } else { s(44) };
            let nav_w = if st.narrow { 0 } else { s(228) };
            let (page_w, page_h) = (st.page_w.max(1), st.content_h.max(1));

            let screen = GetDC(std::ptr::null_mut());
            let make_dc = |bw: i32, bh: i32| -> (HDC, HBITMAP, HGDIOBJ) {
                let dc = CreateCompatibleDC(screen);
                let bmp = CreateCompatibleBitmap(screen, bw.max(1), bh.max(1));
                let old = SelectObject(dc, bmp as HGDIOBJ);
                // White/background fill.
                let brush = CreateSolidBrush(st.pal.bg);
                let full = rect(0, 0, bw.max(1), bh.max(1));
                FillRect(dc, &full, brush);
                DeleteObject(brush as HGDIOBJ);
                (dc, bmp, old)
            };

            // Page canvas (title, search box, rows/toolbar/panel, then results list).
            let (page_dc, page_bmp, page_old) = make_dc(page_w, page_h);
            {
                let canvas = Canvas::new(page_dc, 0, 0);
                paint_page(st, &canvas, rect(0, 0, page_w, page_h));
                if !st.results_ctl.is_null() {
                    paint_results(st, &canvas, st.results_rect);
                }
                overlay_native_controls(st, &canvas);
            }
            // Main client canvas.
            let (main_dc, main_bmp, main_old) = make_dc(w, h);
            // Rail.
            if !st.narrow && nav_w > 0 {
                let (nav_dc, nav_bmp, nav_old) = make_dc(nav_w, (h - banner_h).max(1));
                {
                    let canvas = Canvas::new(nav_dc, 0, 0);
                    paint_nav_canvas(st, &canvas, rect(0, 0, nav_w, h - banner_h));
                }
                BitBlt(
                    main_dc,
                    0,
                    banner_h,
                    nav_w,
                    h - banner_h,
                    nav_dc,
                    0,
                    0,
                    SRCCOPY,
                );
                SelectObject(nav_dc, nav_old);
                DeleteObject(nav_bmp as HGDIOBJ);
                DeleteDC(nav_dc);
            }
            // Visible part of the page inside the viewport, at its scroll offset.
            let view_h = (h - banner_h).max(0);
            let src_y = st.scroll.max(0);
            let visible_h = (page_h - src_y).min(view_h).max(0);
            if visible_h > 0 && page_w > 0 && w - nav_w > 0 {
                let copy_w = page_w.min(w - nav_w);
                BitBlt(
                    main_dc, nav_w, banner_h, copy_w, visible_h, page_dc, 0, src_y, SRCCOPY,
                );
            }
            if !st.banner_text.is_empty() {
                let canvas = Canvas::new(main_dc, 0, 0);
                canvas.text(
                    &st.banner_text,
                    rect(s(16), s(6), w - s(16), s(44)),
                    st.fonts.body,
                    st.pal.error,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
            }
            let mut bmi: BITMAPINFO = std::mem::zeroed();
            bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            bmi.bmiHeader.biWidth = w;
            bmi.bmiHeader.biHeight = -h;
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 32;
            bmi.bmiHeader.biCompression = BI_RGB;
            let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
            let lines = GetDIBits(
                main_dc,
                main_bmp,
                0,
                h as u32,
                buf.as_mut_ptr() as *mut _,
                &mut bmi,
                DIB_RGB_COLORS,
            );
            SelectObject(main_dc, main_old);
            DeleteObject(main_bmp as HGDIOBJ);
            DeleteDC(main_dc);
            SelectObject(page_dc, page_old);
            DeleteObject(page_bmp as HGDIOBJ);
            DeleteDC(page_dc);
            ReleaseDC(std::ptr::null_mut(), screen);
            if lines == 0 {
                return Err("GetDIBits failed".into());
            }
            let mut rgba = vec![0u8; buf.len()];
            for i in (0..buf.len()).step_by(4) {
                rgba[i] = buf[i + 2];
                rgba[i + 1] = buf[i + 1];
                rgba[i + 2] = buf[i];
                rgba[i + 3] = 255;
            }
            if let Some(dir) = out.parent() {
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            }
            let file = std::fs::File::create(out).map_err(|e| e.to_string())?;
            let mut enc = png::Encoder::new(file, w as u32, h as u32);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().map_err(|e| e.to_string())?;
            writer.write_image_data(&rgba).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn entry_index(m: &Model, section: &str, key: &str) -> usize {
        m.entries
            .iter()
            .position(|e| e.section == section && e.key == key)
            .unwrap()
    }

    fn pump_posted_messages() {
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    fn send_command(st: &State, id: usize) {
        unsafe {
            SendMessageW(
                st.page,
                WM_COMMAND,
                (BN_CLICKED as usize) << 16 | (id & 0xFFFF),
                std::ptr::null_mut::<std::ffi::c_void>() as isize,
            );
        }
    }

    /// Hidden-window keyboard and message path: search, arrows, Enter editor, typing 45, Esc,
    /// Back to results. Never shows the window and never writes the owner's database.
    #[test]
    #[ignore]
    fn keyboard_results_editor_escape_and_back_work_through_window_messages() {
        let _lock = WINDOW_TEST_LOCK.lock().unwrap();
        let _env = isolated_env();
        let token = start_gdiplus();
        let db = temp_db("keyboard");
        seed_visual_db(&db);
        let ptr = create_settings_window(&db, 390, 844).unwrap();
        let s = unsafe { &mut *ptr };
        layout(s);
        build_page(s);
        assert!(s.narrow);
        // Typing in the search box reaches the page through EN_CHANGE.
        let text = wide("drag");
        unsafe { SendMessageW(s.search_box, WM_SETTEXT, 0, text.as_ptr() as isize) };
        assert_eq!(s.browser.query, "drag");
        assert_eq!(s.browser.mode, ViewMode::Results);
        assert_eq!(s.browser.results.len(), 7);
        // Native filter button click toggles Non-default.
        send_command(s, FILTER_ND_ID);
        assert!(s.browser.non_default);
        assert_eq!(s.browser.results.len(), 3);
        let first = s.browser.selected.expect("first selected");
        // Arrow keys in the search box move the result selection.
        unsafe { SendMessageW(s.search_box, WM_KEYDOWN, 0x28, 0) };
        assert_ne!(s.browser.selected, Some(first));
        unsafe { SendMessageW(s.search_box, WM_KEYDOWN, 0x26, 0) };
        assert_eq!(s.browser.selected, Some(first));
        // Enter opens the narrow editor and focuses its control.
        let before = s.scroll;
        unsafe { SendMessageW(s.search_box, WM_KEYDOWN, VK_RETURN_KEY as usize, 0) };
        assert_eq!(s.browser.mode, ViewMode::Editor);
        assert_eq!(s.browser.editing, Some(first));
        assert_eq!(s.browser.saved_results_scroll, before);
        assert!(!s.editor_ctl.is_null());
        // Typing an invalid 45 through the EDIT control records an error and a local draft.
        let bad = wide("45");
        unsafe { SendMessageW(s.editor_ctl, WM_SETTEXT, 0, bad.as_ptr() as isize) };
        assert!(s.browser.errors.contains_key(&first));
        assert_eq!(s.browser.drafts.get(&first).map(String::as_str), Some("45"));
        assert_eq!(s.model.saved_value(first), toml::Value::Integer(12));
        assert_eq!(current_save_status(s).main, "1 unsaved field");
        // Esc posts a restore and returns to the saved 12%.
        unsafe { SendMessageW(s.editor_ctl, WM_KEYDOWN, VK_ESCAPE_KEY as usize, 0) };
        pump_posted_messages();
        assert!(!s.browser.errors.contains_key(&first));
        assert!(!s.browser.drafts.contains_key(&first));
        assert_eq!(s.model.value(first), toml::Value::Integer(12));
        assert_eq!(s.browser.mode, ViewMode::Editor);
        // Type 45 again, then click Back to results: draft/error and view state come back.
        let bad = wide("45");
        let ctl = s.editor_ctl;
        unsafe { SendMessageW(ctl, WM_SETTEXT, 0, bad.as_ptr() as isize) };
        assert!(s.browser.errors.contains_key(&first));
        send_command(s, EDITOR_BACK);
        assert_eq!(s.browser.mode, ViewMode::Results);
        assert_eq!(s.browser.query, "drag");
        assert!(s.browser.non_default);
        assert_eq!(s.browser.selected, Some(first));
        assert_eq!(s.browser.drafts.get(&first).map(String::as_str), Some("45"));
        assert!(s.browser.errors.contains_key(&first));
        assert_eq!(s.scroll, before, "Back preserves the results scroll");
        // The result list keyboard Enter posts an open action; pumping opens the editor again.
        unsafe { SendMessageW(s.results_ctl, WM_KEYDOWN, VK_RETURN_KEY as usize, 0) };
        pump_posted_messages();
        assert_eq!(s.browser.mode, ViewMode::Editor);
        assert_eq!(s.browser.editing, Some(first));
        assert_eq!(
            s.browser.drafts.get(&first).map(String::as_str),
            Some("45"),
            "reopening returns to the preserved draft"
        );
        unsafe { destroy_settings(ptr) };
        unsafe { GdiplusShutdown(token) };
    }

    /// Real hidden-window behaviour: typing 4 then 45 must not commit 4, while another key still saves.
    #[test]
    #[ignore]
    fn draft_guard_and_restore_work_through_the_settings_ui() {
        let _lock = WINDOW_TEST_LOCK.lock().unwrap();
        let _env = isolated_env();
        let token = start_gdiplus();
        let db = temp_db("behavior");
        seed_visual_db(&db);
        let ptr = create_settings_window(&db, 1100, 760).unwrap();
        let s = unsafe { &mut *ptr };
        layout(s);
        build_page(s);
        let drag = entry_index(&s.model, "layout", "drag_edge_scroll_percent");
        let width = entry_index(&s.model, "borders", "width_px");
        text_edited(s, drag, "4".into());
        assert_eq!(s.model.saved_value(drag), toml::Value::Integer(12));
        assert!(s.model.is_pending(drag));
        text_edited(s, width, "4".into());
        assert!(s.model.is_pending(width));
        // Typing 5 makes 45 invalid: the pending 4 for this key is cancelled, width stays pending.
        text_edited(s, drag, "45".into());
        assert!(!s.model.is_pending(drag));
        assert_eq!(s.model.saved_value(drag), toml::Value::Integer(12));
        assert_eq!(s.model.value(drag), toml::Value::Integer(12));
        assert!(s.model.is_pending(width), "unrelated key save continues");
        assert!(s.browser.errors.contains_key(&drag));
        assert_eq!(s.browser.drafts.get(&drag).map(String::as_str), Some("45"));
        let status = current_save_status(s);
        assert_eq!(status.main, "1 unsaved field");
        assert!(s.browser.errors.len() == 1);
        flush_save(s);
        let conn = crate::db::open_or_create(&db).unwrap();
        let cfg = crate::db::load_config_toml(&conn).unwrap();
        assert_eq!(
            cfg["layout"]["drag_edge_scroll_percent"].as_integer(),
            Some(12),
            "the invalid draft's prefix 4 was never written"
        );
        assert_eq!(
            cfg["borders"]["width_px"].as_integer(),
            Some(4),
            "the unrelated key saved"
        );
        // Esc / Restore discards the invalid draft and reads back the saved value.
        restore_entry(s, drag);
        assert!(!s.browser.errors.contains_key(&drag));
        assert!(!s.browser.drafts.contains_key(&drag));
        assert_eq!(s.model.saved_value(drag), toml::Value::Integer(12));
        unsafe { destroy_settings(ptr) };
        unsafe { GdiplusShutdown(token) };
    }

    /// Representative desktop and narrow snapshots, written to build/settings-visual (ignored by git).
    #[test]
    #[ignore]
    fn visual_snapshots_desktop_and_narrow_use_an_isolated_db() {
        let _lock = WINDOW_TEST_LOCK.lock().unwrap();
        let _env = isolated_env();
        let token = start_gdiplus();
        let out = Path::new("build/settings-visual");
        let db = temp_db("visual");
        seed_visual_db(&db);

        // Desktop: Layout section, results for "drag", and the focused invalid editor.
        let ptr = create_settings_window(&db, 1120, 800).unwrap();
        let s = unsafe { &mut *ptr };
        unsafe {
            layout(s);
            build_page(s);
            capture_png(s, &out.join("desktop-layout.png")).unwrap();
        }
        apply_search_query(s, "drag".into());
        unsafe { capture_png(s, &out.join("desktop-search.png")).unwrap() };
        let drag = entry_index(&s.model, "layout", "drag_edge_scroll_percent");
        open_editor_action(s, drag);
        text_edited(s, drag, "45".into());
        if !s.editor_ctl.is_null() {
            let edit = s.editor_ctl;
            s.quiet = true;
            set_text(edit, "45");
            s.quiet = false;
        }
        unsafe {
            SetFocus(s.editor_ctl);
            capture_png(s, &out.join("desktop-editor.png")).unwrap();
            destroy_settings(ptr);
        }

        // Narrow 390 x 844: filtered results, editor with 45, Back to the same results.
        let ptr = create_settings_window(&db, 390, 844).unwrap();
        let s = unsafe { &mut *ptr };
        layout(s);
        build_page(s);
        assert!(s.narrow, "390 logical px is narrow");
        unsafe { capture_png(s, &out.join("narrow-layout.png")).unwrap() };
        apply_search_query(s, "drag".into());
        set_filter_from_click(s, true);
        assert_eq!(s.browser.results.len(), 3);
        assert_eq!(s.browser.selected, Some(drag));
        s.scroll = 40;
        apply_scroll(s);
        let before = (
            s.browser.query.clone(),
            s.browser.non_default,
            s.browser.selected,
            s.scroll,
        );
        unsafe { capture_png(s, &out.join("narrow-results.png")).unwrap() };
        open_editor_action(s, drag);
        text_edited(s, drag, "45".into());
        if !s.editor_ctl.is_null() {
            let edit = s.editor_ctl;
            s.quiet = true;
            set_text(edit, "45");
            s.quiet = false;
        }
        unsafe {
            SetFocus(s.editor_ctl);
            capture_png(s, &out.join("narrow-editor.png")).unwrap();
        }
        back_to_results_action(s);
        assert_eq!(s.browser.mode, ViewMode::Results);
        assert_eq!(s.browser.query, before.0);
        assert_eq!(s.browser.non_default, before.1);
        assert_eq!(s.browser.selected, before.2);
        assert_eq!(s.scroll, before.3, "Back restores the results scroll");
        assert_eq!(s.browser.drafts.get(&drag).map(String::as_str), Some("45"));
        assert!(s.browser.errors.contains_key(&drag));
        unsafe {
            capture_png(s, &out.join("narrow-back.png")).unwrap();
            destroy_settings(ptr);
        }

        // Diagnostics paused-video warning: master off, saved video preference on.
        let db2 = temp_db("diagnostics");
        let _ = crate::db::open_or_create(&db2).unwrap();
        crate::db::set_setting(&db2, "diagnostics", "enabled", &toml::Value::Boolean(false))
            .unwrap();
        crate::db::set_setting(
            &db2,
            "diagnostics",
            "video_recorder_enabled",
            &toml::Value::Boolean(true),
        )
        .unwrap();
        let ptr = create_settings_window(&db2, 1120, 800).unwrap();
        let s = unsafe { &mut *ptr };
        assert!(s.browser.query.is_empty());
        let diag = s
            .pages
            .iter()
            .position(|p| p == "diagnostics")
            .expect("diagnostics page");
        s.selected = diag;
        unsafe {
            layout(s);
            build_page(s);
            capture_png(s, &out.join("desktop-diagnostics-video.png")).unwrap();
            destroy_settings(ptr);
        }
        unsafe { GdiplusShutdown(token) };
        println!("SETTINGS_VISUAL_OUT {}", out.display());
    }
    /// The illustration preview rectangle stays inside its panel and is taller beside the results.
    #[test]
    fn preview_rect_stays_inside_the_panel_and_scales_with_dpi() {
        let panel = rect(20, 100, 420, 500);
        let narrow = preview_rect_for(panel, true, 96);
        assert_eq!(
            (narrow.left, narrow.top, narrow.right, narrow.bottom),
            (38, 196, 402, 336)
        );
        let desktop = preview_rect_for(panel, false, 96);
        assert_eq!(
            (desktop.left, desktop.top, desktop.right, desktop.bottom),
            (38, 184, 402, 344)
        );
        // 200% DPI doubles every inset and height.
        let hi = preview_rect_for(rect(0, 0, 1000, 1000), false, 192);
        assert_eq!(
            (hi.left, hi.top, hi.right, hi.bottom),
            (36, 168, 964, 488),
            "the inset scales with dpi inside a panel of the same physical size"
        );
        // A very narrow panel still leaves room for the illustration.
        let tiny = preview_rect_for(rect(0, 0, 90, 300), false, 96);
        assert_eq!(
            (tiny.left, tiny.right),
            (18, 78),
            "the right edge keeps a minimum 60 px inner width"
        );
    }

    #[test]
    fn colour_helpers_mix_channels_and_swap_red_and_blue() {
        assert_eq!(mix_color(0x112233, 0xFFFFFF, 0.0), 0x112233);
        assert_eq!(mix_color(0x112233, 0xFFFFFF, 2.0), 0xFFFFFF);
        assert_eq!(mix_color(0x000000, 0xFFFFFF, 0.5), 0x808080);
        assert_eq!(
            argb(theme::rgb(0x12, 0x34, 0x56)),
            0xFF12_3456,
            "a GDI colour becomes an opaque 0xAARRGGBB value"
        );
        assert_eq!(hi(0x1234_5678), 0x1234);
    }

    #[test]
    fn rule_editor_names_match_the_model_enums() {
        use crate::settings_model::{RuleAction, RuleMatch};
        assert_eq!(matcher_names(), ["Process", "Class"]);
        assert_eq!(matcher_at(0), RuleMatch::Process);
        assert_eq!(matcher_at(1), RuleMatch::Class);
        assert_eq!(matcher_at(0).key(), "process");
        assert_eq!(matcher_at(1).key(), "class");
        assert_eq!(action_names(), ["Ignore", "Float", "Tile"]);
        for (n, action) in RuleAction::ALL.iter().enumerate() {
            assert!(
                action.word().eq_ignore_ascii_case(action_names()[n]),
                "{} vs {}",
                action.word(),
                action_names()[n]
            );
        }
    }

    #[test]
    fn description_for_empty_help_is_only_the_restart_note() {
        let startup = Entry {
            section: "layout".into(),
            key: "tile_existing_on_startup".into(),
            default: toml::Value::Boolean(true),
            help: String::new(),
        };
        assert_eq!(
            description_for(&startup),
            restart_note("tile_existing_on_startup").unwrap()
        );
        let live = Entry {
            key: "gap_px".into(),
            default: toml::Value::Integer(6),
            help: "Space between tiles.".into(),
            ..startup.clone()
        };
        assert_eq!(description_for(&live), "Space between tiles.");
        let note_with_help = Entry {
            help: "Tile windows that already exist.".into(),
            ..startup
        };
        let text = description_for(&note_with_help);
        assert!(text.starts_with("Tile windows that already exist."));
        assert!(text.contains("Restart: "));
    }

    #[test]
    fn save_scheduler_reports_pending_until_due() {
        let t0 = Instant::now();
        let mut s = SaveScheduler::new(Duration::from_millis(100));
        assert!(!s.pending());
        assert!(!s.take_due(t0), "nothing touched, nothing to save");
        s.touch(t0);
        assert!(s.pending());
        assert!(!s.take_due(t0 + Duration::from_millis(99)));
        assert!(s.pending(), "the burst is still waiting");
        assert!(s.take_due(t0 + Duration::from_millis(100)));
        assert!(!s.pending());
        assert!(!s.take_due(t0 + Duration::from_millis(101)));
    }

    #[test]
    fn model_bool_returns_none_for_non_boolean_and_missing_keys() {
        let m = Model::from_text(Path::new("planor.toml"), crate::EXAMPLE).unwrap();
        assert_eq!(model_bool(&m, "layout", "peek_enabled"), Some(true));
        assert_eq!(model_bool(&m, "layout", "gap_px"), None);
        assert_eq!(model_bool(&m, "layout", "missing"), None);
        assert_eq!(model_bool(&m, "missing", "peek_enabled"), None);
    }

    /// Resize the hidden window so its client rect is exactly `cw` x `ch` pixels.
    fn resize_client(st: &mut State, cw: i32, ch: i32) {
        unsafe {
            let mut wr: RECT = std::mem::zeroed();
            let mut cr: RECT = std::mem::zeroed();
            GetWindowRect(st.hwnd, &mut wr);
            GetClientRect(st.hwnd, &mut cr);
            let fw = (wr.right - wr.left) - cr.right;
            let fh = (wr.bottom - wr.top) - cr.bottom;
            SetWindowPos(
                st.hwnd,
                std::ptr::null_mut(),
                0,
                0,
                cw + fw,
                ch + fh,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    /// Dispatch queued messages (including the 120 ms rebuild timer) for `ms` milliseconds.
    fn pump_messages_for(ms: u64) {
        let start = Instant::now();
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while start.elapsed() < Duration::from_millis(ms) {
                while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    /// Every place where the page built at `client_w` x `client_h` puts a control outside the
    /// visible viewport, or where the vertical scroll range cannot reach it. Empty means sound.
    fn page_problems(st: &State, client_w: i32, client_h: i32, label: &str) -> Vec<String> {
        let mut probs: Vec<String> = Vec::new();
        unsafe {
            let mut vc: RECT = std::mem::zeroed();
            GetClientRect(st.viewport, &mut vc);
            let vis_w = vc.right;
            let view_h = vc.bottom;
            let banner_h = if st.banner_text.is_empty() {
                0
            } else {
                mul(44, st.dpi)
            };
            let nav_w = if st.narrow { 0 } else { mul(228, st.dpi) };
            if nav_w + vis_w > client_w {
                probs.push(format!(
                    "{label}: nav {nav_w} + viewport {vis_w} > client {client_w}"
                ));
            }
            if view_h + banner_h != client_h {
                probs.push(format!(
                    "{label}: viewport height {view_h} + banner {banner_h} != client {client_h}"
                ));
            }
            if st.page_w != vis_w {
                probs.push(format!(
                    "{label}: page_w {} != viewport client width {vis_w}",
                    st.page_w
                ));
            }
            let max_scroll = (st.content_h - view_h).max(0);
            // The scrollbar must expose exactly the scrollable range.
            let mut si: SCROLLINFO = std::mem::zeroed();
            si.cbSize = std::mem::size_of::<SCROLLINFO>() as u32;
            si.fMask = SIF_RANGE | SIF_PAGE | SIF_POS;
            if GetScrollInfo(st.viewport, SB_VERT, &mut si) != 0 {
                if max_scroll > 0 && si.nPage as i32 != view_h {
                    probs.push(format!(
                        "{label}: scroll page {} != view height {view_h}",
                        si.nPage
                    ));
                }
                if max_scroll > 0 && si.nMax < st.content_h {
                    probs.push(format!(
                        "{label}: scroll max {} < content_h {}",
                        si.nMax, st.content_h
                    ));
                }
            }
            fn check(
                probs: &mut Vec<String>,
                label: &str,
                what: &str,
                r: RECT,
                vis_w: i32,
                max_scroll: i32,
                view_h: i32,
                content_h: i32,
            ) {
                if r.left < 0 || r.right > vis_w || r.right <= r.left || r.bottom <= r.top {
                    probs.push(format!(
                        "{label}: {what} {},{}..{},{} outside visible 0..{vis_w}",
                        r.left, r.top, r.right, r.bottom
                    ));
                }
                if r.bottom - max_scroll > view_h {
                    probs.push(format!("{label}: {what} bottom {} unreachable (max scroll {max_scroll}, view {view_h})", r.bottom));
                }
                if r.bottom > content_h {
                    probs.push(format!(
                        "{label}: {what} bottom {} > content_h {content_h}",
                        r.bottom
                    ));
                }
            }
            if !(st.narrow && st.browser.mode == ViewMode::Editor) {
                check(
                    &mut probs,
                    label,
                    "search box",
                    st.search_rc,
                    vis_w,
                    max_scroll,
                    view_h,
                    st.content_h,
                );
            }
            for (i, row) in st.rows.iter().enumerate() {
                check(
                    &mut probs,
                    label,
                    &format!("row {i} card"),
                    row.card,
                    vis_w,
                    max_scroll,
                    view_h,
                    st.content_h,
                );
                check(
                    &mut probs,
                    label,
                    &format!("row {i} title"),
                    row.title_rc,
                    vis_w,
                    max_scroll,
                    view_h,
                    st.content_h,
                );
                check(
                    &mut probs,
                    label,
                    &format!("row {i} description"),
                    row.desc_rc,
                    vis_w,
                    max_scroll,
                    view_h,
                    st.content_h,
                );
                if row.title_rc.right > row.card.right - mul(4, st.dpi)
                    || row.desc_rc.right > row.card.right - mul(4, st.dpi)
                {
                    probs.push(format!("{label}: row {i} text crosses the card edge"));
                }
                if !row.ctl.is_null() && style_visible(row.ctl) {
                    let r = control_rect(st, row.ctl);
                    check(
                        &mut probs,
                        label,
                        &format!("row {i} control"),
                        r,
                        vis_w,
                        max_scroll,
                        view_h,
                        st.content_h,
                    );
                    if r.left < row.card.left
                        || r.right > row.card.right
                        || r.top < row.card.top
                        || r.bottom > row.card.bottom
                    {
                        probs.push(format!(
                            "{label}: row {i} control {},{}..{},{} outside card {},{}..{},{}",
                            r.left,
                            r.top,
                            r.right,
                            r.bottom,
                            row.card.left,
                            row.card.top,
                            row.card.right,
                            row.card.bottom
                        ));
                    }
                }
                if !row.reset.is_null() && style_visible(row.reset) {
                    let r = control_rect(st, row.reset);
                    check(
                        &mut probs,
                        label,
                        &format!("row {i} reset"),
                        r,
                        vis_w,
                        max_scroll,
                        view_h,
                        st.content_h,
                    );
                    if r.left < row.card.left || r.right > row.card.right {
                        probs.push(format!("{label}: row {i} reset outside card"));
                    }
                }
            }
            for &k in &st.kids {
                if !k.is_null() && style_visible(k) {
                    check(
                        &mut probs,
                        label,
                        "control",
                        control_rect(st, k),
                        vis_w,
                        max_scroll,
                        view_h,
                        st.content_h,
                    );
                }
            }
            for (what, r) in [("results list", st.results_rect), ("panel", st.panel_rect)] {
                if r.right > r.left && r.bottom > r.top {
                    check(
                        &mut probs,
                        label,
                        what,
                        r,
                        vis_w,
                        max_scroll,
                        view_h,
                        st.content_h,
                    );
                }
            }
            for (what, r) in [
                ("filter all", st.filter_all_rc),
                ("filter non-default", st.filter_nd_rc),
                ("filter bar", st.filter_outer_rc),
                ("back arrow", st.back_rc),
            ] {
                if r.right > r.left {
                    check(
                        &mut probs,
                        label,
                        what,
                        r,
                        vis_w,
                        max_scroll,
                        view_h,
                        st.content_h,
                    );
                }
            }
        }
        probs
    }

    /// Lay out the hidden window at a virtual client size (bigger than the test desktop is allowed
    /// to be) and rebuild the page exactly as a resize does.
    fn lay_out_at(st: &mut State, logical_w: i32, logical_h: i32, dpi: u32) {
        set_dpi(st, dpi);
        layout_for(st, mul(logical_w, dpi), mul(logical_h, dpi));
        build_page(st);
    }

    fn section_index(st: &State, name: &str) -> usize {
        st.pages
            .iter()
            .position(|p| p == name)
            .expect("section page")
    }

    /// Every control of every page, in Sections, Results and Editor views, must sit inside the
    /// visible viewport (never clipped by the window or its scrollbar) for client widths 700, 900,
    /// 1100, 1400 and 1920 logical pixels at 100, 125, 150 and 200 percent DPI.
    #[test]
    fn layout_keeps_every_control_inside_the_viewport_at_every_size_and_dpi() {
        let _lock = WINDOW_TEST_LOCK.lock().unwrap();
        let _env = isolated_env();
        let token = start_gdiplus();
        let db = temp_db("bounds");
        seed_visual_db(&db);
        let ptr = create_settings_window(&db, 1100, 760).unwrap();
        let s = unsafe { &mut *ptr };
        let pages = s.pages.clone();
        let mut failures: Vec<String> = Vec::new();
        let mut cases = 0usize;
        for dpi in [96u32, 120, 144, 192] {
            for logical_w in [700i32, 900, 1100, 1400, 1920] {
                for logical_h in [760i32, 520] {
                    let (cw, ch) = (mul(logical_w, dpi), mul(logical_h, dpi));
                    cases += 1;
                    // Sections: every page of the settings window.
                    for pi in 0..pages.len() {
                        s.selected = pi;
                        s.browser.mode = ViewMode::Sections;
                        s.scroll = 0;
                        lay_out_at(s, logical_w, logical_h, dpi);
                        if s.narrow != is_narrow_logical_width(logical_w) {
                            failures.push(format!(
                                "dpi {dpi} {logical_w}x{logical_h} {}: narrow={} for logical width {logical_w}",
                                pages[pi], s.narrow
                            ));
                        }
                        failures.extend(page_problems(
                            s,
                            cw,
                            ch,
                            &format!("dpi {dpi} {logical_w}x{logical_h} section {}", pages[pi]),
                        ));
                    }
                    // Results and the editor, in the wide and the narrow layout.
                    let mouse = section_index(s, "mouse");
                    s.selected = mouse;
                    s.browser.mode = ViewMode::Sections;
                    s.scroll = 0;
                    lay_out_at(s, logical_w, logical_h, dpi);
                    apply_search_query(s, "wheel".into());
                    lay_out_at(s, logical_w, logical_h, dpi);
                    failures.extend(page_problems(
                        s,
                        cw,
                        ch,
                        &format!("dpi {dpi} {logical_w}x{logical_h} results"),
                    ));
                    let entry = s
                        .model
                        .entries
                        .iter()
                        .position(|e| e.section == "mouse" && e.key == "win_wheel_step_px")
                        .expect("mouse wheel step setting");
                    open_editor_action(s, entry);
                    lay_out_at(s, logical_w, logical_h, dpi);
                    failures.extend(page_problems(
                        s,
                        cw,
                        ch,
                        &format!("dpi {dpi} {logical_w}x{logical_h} editor"),
                    ));
                    clear_search_and_filter(s);
                }
            }
        }
        assert!(cases >= 40, "all size and DPI combinations ran: {cases}");
        assert!(
            failures.is_empty(),
            "{} layout violations:\n{}",
            failures.len(),
            failures.join("\n")
        );
        unsafe {
            destroy_settings(ptr);
            GdiplusShutdown(token);
        }
    }

    /// A real resize (WM_SIZE, then the rebuild timer) and a DPI change (WM_DPICHANGED) lay out
    /// every control again inside the new client rect, without clipping.
    #[test]
    fn resize_and_dpi_change_relayout_every_control_inside_the_client() {
        let _lock = WINDOW_TEST_LOCK.lock().unwrap();
        let _env = isolated_env();
        let token = start_gdiplus();
        let db = temp_db("resize");
        seed_visual_db(&db);
        let ptr = create_settings_window(&db, 1100, 760).unwrap();
        let s = unsafe { &mut *ptr };
        let base_dpi = s.dpi;
        let mouse = section_index(s, "mouse");
        let borders = section_index(s, "borders");
        s.selected = mouse;
        s.browser.mode = ViewMode::Sections;
        s.scroll = 0;
        lay_out_at(s, 1100, 760, base_dpi);
        // Only widths that fit the desktop can be given to a real window.
        let mut tried = 0;
        for logical_w in [700i32, 900, 1100] {
            let (cw, ch) = (mul(logical_w, base_dpi), mul(520, base_dpi));
            if cw > 1860 || ch > 1100 {
                continue;
            }
            tried += 1;
            resize_client(s, cw, ch);
            pump_messages_for(250);
            let mut rc: RECT = unsafe { std::mem::zeroed() };
            unsafe { GetClientRect(s.hwnd, &mut rc) };
            assert_eq!(
                rc.right, cw,
                "resize delivered the requested width {logical_w}"
            );
            assert_eq!(
                rc.bottom, ch,
                "resize delivered the requested height {logical_w}"
            );
            assert_eq!(
                s.narrow,
                is_narrow_logical_width(logical_w),
                "the narrow rule compares the logical width {logical_w}"
            );
            let probs = page_problems(
                s,
                rc.right,
                rc.bottom,
                &format!("resize to {logical_w} logical"),
            );
            assert!(probs.is_empty(), "{probs:?}");
            // A section tall enough to show the scrollbar after the resize: the page must be
            // rebuilt at the narrower viewport width, never a scrollbar wider than the view.
            s.selected = borders;
            s.scroll = 0;
            build_page(s);
            let probs = page_problems(
                s,
                rc.right,
                rc.bottom,
                &format!("borders section after resize to {logical_w} logical"),
            );
            assert!(probs.is_empty(), "{probs:?}");
            s.selected = mouse;
            build_page(s);
        }
        assert!(tried >= 2, "at least two real resize sizes were exercised");

        // DPI change through the real message: new fonts, new layout, page rebuilt.
        let new_dpi = match base_dpi {
            96 => 120,
            120 => 144,
            _ => 96,
        };
        let mut outer = rect(0, 0, mul(900, new_dpi), mul(560, new_dpi));
        unsafe {
            AdjustWindowRectEx(
                &mut outer,
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                0,
                WS_EX_CONTROLPARENT,
            );
            SendMessageW(
                s.hwnd,
                WM_DPICHANGED,
                ((new_dpi << 16) | (new_dpi & 0xFFFF)) as usize,
                &outer as *const RECT as isize,
            );
            pump_messages_for(250);
        }
        let s = unsafe { &mut *ptr }; // the message dispatched through STATE
        assert_eq!(
            s.dpi, new_dpi,
            "WM_DPICHANGED scaled the window to the new DPI"
        );
        let mut rc: RECT = unsafe { std::mem::zeroed() };
        unsafe { GetClientRect(s.hwnd, &mut rc) };
        let probs = page_problems(s, rc.right, rc.bottom, &format!("dpi change to {new_dpi}"));
        let logical = logical_width(rc.right, new_dpi);
        assert!(probs.is_empty(), "{probs:?}");
        assert_eq!(
            s.narrow,
            is_narrow_logical_width(logical),
            "the narrow rule compares the logical width at {new_dpi} dpi"
        );
        assert_eq!(
            !s.menu_btn.is_null(),
            s.narrow,
            "the narrow menu button exists exactly in the narrow layout"
        );
        let mouse = section_index(s, "mouse");
        s.selected = mouse;
        s.browser.mode = ViewMode::Sections;
        s.scroll = 0;
        layout(s);
        build_page(s);
        let probs = page_problems(s, rc.right, rc.bottom, "sections after dpi change");
        assert!(probs.is_empty(), "{probs:?}");
        // A section that scrolls at the new DPI: still every control inside the viewport.
        s.selected = borders;
        s.scroll = 0;
        build_page(s);
        let probs = page_problems(s, rc.right, rc.bottom, "scrolling section after dpi change");
        assert!(probs.is_empty(), "{probs:?}");
        unsafe {
            destroy_settings(ptr);
            GdiplusShutdown(token);
        }
    }

    /// A page taller than the window scrolls vertically: the scroll range covers the whole page and
    /// the last row's control is reachable at the bottom of the scroll.
    #[test]
    fn content_scrolls_vertically_and_the_last_control_is_reachable() {
        let _lock = WINDOW_TEST_LOCK.lock().unwrap();
        let _env = isolated_env();
        let token = start_gdiplus();
        let db = temp_db("scroll");
        seed_visual_db(&db);
        let ptr = create_settings_window(&db, 1100, 760).unwrap();
        let s = unsafe { &mut *ptr };
        let layout_page = section_index(s, "layout");
        for (dpi, logical_w) in [(120u32, 700i32), (120, 1100), (192, 700), (192, 1920)] {
            s.selected = layout_page;
            s.browser.mode = ViewMode::Sections;
            s.scroll = 0;
            lay_out_at(s, logical_w, 420, dpi);
            let mut vc: RECT = unsafe { std::mem::zeroed() };
            unsafe { GetClientRect(s.viewport, &mut vc) };
            let view_h = vc.bottom;
            assert!(
                s.content_h > view_h,
                "dpi {dpi} width {logical_w}: the layout page is taller than the view ({0} > {view_h})",
                s.content_h
            );
            let mut si: SCROLLINFO = unsafe { std::mem::zeroed() };
            si.cbSize = std::mem::size_of::<SCROLLINFO>() as u32;
            si.fMask = SIF_RANGE | SIF_PAGE;
            assert_ne!(unsafe { GetScrollInfo(s.viewport, SB_VERT, &mut si) }, 0);
            assert_eq!(
                si.nPage as i32, view_h,
                "the scroll page is the view height"
            );
            assert!(
                si.nMax >= s.content_h,
                "the scroll range covers the content height"
            );
            // Find the end of the page and check the last row became visible.
            s.scroll = i32::MAX;
            assert!(!apply_scroll(s));
            let last = s.rows.last().expect("rows on the layout page");
            assert_eq!(
                s.scroll,
                (s.content_h - view_h).max(0),
                "clamped to the end of the page"
            );
            let card = last.card;
            assert!(
                card.top >= s.scroll && card.bottom - s.scroll <= view_h,
                "dpi {dpi} width {logical_w}: last card {},{}..{} not inside the view at scroll {} (view {view_h})",
                card.top,
                card.bottom,
                card.right,
                s.scroll
            );
            let ctl = unsafe {
                let mut wr: RECT = std::mem::zeroed();
                let mut pr: RECT = std::mem::zeroed();
                GetWindowRect(last.ctl, &mut wr);
                GetWindowRect(s.page, &mut pr);
                rect(
                    wr.left - pr.left,
                    wr.top - pr.top,
                    wr.right - pr.left,
                    wr.bottom - pr.top,
                )
            };
            assert!(
                ctl.bottom - s.scroll <= view_h && ctl.top >= s.scroll,
                "dpi {dpi} width {logical_w}: last control {}..{} not inside the view at scroll {}",
                ctl.top,
                ctl.bottom,
                s.scroll
            );
        }
        unsafe {
            destroy_settings(ptr);
            GdiplusShutdown(token);
        }
    }
}
