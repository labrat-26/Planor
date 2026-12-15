//! Windows theme helpers for the tray menu and the settings window: system light/dark, dark title bar and
//! Mica, dark classic controls, accent colour. Every OS call degrades silently to the classic look.
use crate::wide;
use windows_sys::Win32::{
    Foundation::HWND,
    Graphics::Dwm::{DwmGetColorizationColor, DwmSetWindowAttribute},
    System::{
        LibraryLoader::{GetProcAddress, LoadLibraryW},
        Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
    },
    UI::Controls::SetWindowTheme,
};

const SPI_GETHIGHCONTRAST: u32 = 0x0042;
const HCF_HIGHCONTRASTON: u32 = 0x0000_0001;

const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
const DWMWA_SYSTEMBACKDROP_TYPE: u32 = 38;
const BACKDROP_MAIN_WINDOW: i32 = 2; // Mica

/// `AppsUseLightTheme` registry value to "is the app theme light": missing means light.
pub fn parse_light_theme(value: Option<u32>) -> bool {
    value.is_none_or(|v| v != 0)
}
/// Whether apps should draw dark (Settings > Personalization > Colors > Choose your mode).
pub fn system_is_dark() -> bool {
    // Screenshots and tests can force a theme without touching the user's system setting.
    match std::env::var("PLANOR_THEME").as_deref() {
        Ok("dark") => return true,
        Ok("light") => return false,
        _ => (),
    }
    let mut data = 0u32;
    let mut len = 4u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize").as_ptr(),
            wide("AppsUseLightTheme").as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&mut data as *mut u32).cast(),
            &mut len,
        )
    };
    !parse_light_theme((status == 0).then_some(data))
}

/// `HIGHCONTRASTW.dwFlags` says whether a high contrast theme is active.
pub fn parse_high_contrast(flags: Option<u32>) -> bool {
    flags.is_some_and(|f| f & HCF_HIGHCONTRASTON != 0)
}
/// Whether Windows is in a high contrast theme (Settings > Accessibility > Contrast themes).
pub fn high_contrast() -> bool {
    match std::env::var("PLANOR_HIGH_CONTRAST").as_deref() {
        Ok("1") | Ok("true") => return true,
        Ok("0") | Ok("false") => return false,
        _ => (),
    }
    #[repr(C)]
    struct HighContrast {
        cb_size: u32,
        dw_flags: u32,
        lpsz_default_scheme: *mut u16,
    }
    let mut hc = HighContrast {
        cb_size: std::mem::size_of::<HighContrast>() as u32,
        dw_flags: 0,
        lpsz_default_scheme: std::ptr::null_mut(),
    };
    let ok = unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            hc.cb_size,
            (&mut hc as *mut HighContrast).cast(),
            0,
        )
    };
    parse_high_contrast((ok != 0).then_some(hc.dw_flags))
}

/// A GDI system color (`GetSysColor`: `0x00BBGGRR`) as `0xRRGGBB`, the byte order Direct2D brushes use.
pub fn colorref_to_rgb(c: u32) -> u32 {
    ((c & 0xFF) << 16) | (c & 0xFF00) | ((c >> 16) & 0xFF)
}

/// The system colours a high contrast placeholder card uses, read through `GetSysColor`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemColors {
    pub window: u32,
    pub window_text: u32,
    pub gray_text: u32,
    pub highlight: u32,
}
/// The current system colours in `0xRRGGBB` (for the high contrast placeholder card).
pub fn system_colors() -> SystemColors {
    use windows_sys::Win32::Graphics::Gdi::{
        COLOR_GRAYTEXT, COLOR_HIGHLIGHT, COLOR_WINDOW, COLOR_WINDOWTEXT, GetSysColor,
    };
    unsafe {
        SystemColors {
            window: colorref_to_rgb(GetSysColor(COLOR_WINDOW)),
            window_text: colorref_to_rgb(GetSysColor(COLOR_WINDOWTEXT)),
            gray_text: colorref_to_rgb(GetSysColor(COLOR_GRAYTEXT)),
            highlight: colorref_to_rgb(GetSysColor(COLOR_HIGHLIGHT)),
        }
    }
}

/// Colours of the placeholder card the overlay paints over a starting window (`src/render.rs`), as
/// `0xRRGGBB`. It must belong to the Windows theme: a black card in the light theme reads as a black
/// overlay flash, so light is a white card, dark is the dark card, and high contrast uses system colours.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoverPalette {
    pub base: u32,
    pub rim: u32,
    pub track: u32,
    pub dot: u32,
}
impl CoverPalette {
    /// The dark theme card (navy black, matches the dark matte `0x191919`).
    pub const DARK: Self = Self {
        base: 0x161B26,
        rim: 0x2A3347,
        track: 0x334155,
        dot: 0x60A5FA,
    };
    /// The light theme card (white, with a light grey rim and the Windows blue spinner).
    pub const LIGHT: Self = Self {
        base: 0xFFFFFF,
        rim: 0xCBD5E1,
        track: 0xCFD8E3,
        dot: 0x2563EB,
    };
}
/// The placeholder card palette: `high_contrast` carries the system colours when a contrast theme is on
/// (`None` for the normal light/dark theme).
pub fn cover_palette(dark: bool, high_contrast: Option<SystemColors>) -> CoverPalette {
    match high_contrast {
        Some(c) => CoverPalette {
            base: c.window,
            rim: c.window_text,
            track: c.gray_text,
            dot: c.highlight,
        },
        None if dark => CoverPalette::DARK,
        None => CoverPalette::LIGHT,
    }
}
/// The placeholder card palette for the current Windows theme (light, dark or high contrast).
pub fn system_cover_palette() -> CoverPalette {
    cover_palette(system_is_dark(), high_contrast().then(system_colors))
}

/// Let this process's menus and common controls follow the system theme (uxtheme ordinals 135 and 136,
/// undocumented; absent or failing means the classic light look).
pub fn enable_app_dark_mode() {
    unsafe {
        let lib = LoadLibraryW(wide("uxtheme.dll").as_ptr());
        if lib.is_null() {
            return;
        }
        // 1 = AllowDark: follow the system setting rather than forcing dark.
        if let Some(set) = GetProcAddress(lib, 135usize as *const u8) {
            let set: extern "system" fn(i32) -> i32 = std::mem::transmute(set);
            set(1);
        }
        if let Some(flush) = GetProcAddress(lib, 136usize as *const u8) {
            let flush: extern "system" fn() = std::mem::transmute(flush);
            flush();
        }
    }
}

/// Dark or light title bar, plus Mica behind the title bar (the client area is painted opaque).
pub fn apply_window(hwnd: HWND, dark: bool) {
    unsafe {
        let on = dark as i32;
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&on as *const i32).cast(),
            4,
        );
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            (&BACKDROP_MAIN_WINDOW as *const i32).cast(),
            4,
        );
    }
}
/// Windows 11 rounded corners and a hairline border in "border" (a COLORREF) for a popup window.
pub fn round_popup(hwnd: HWND, border: u32) {
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWA_BORDER_COLOR: u32 = 34;
    const DWMWCP_ROUND: i32 = 2;
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&DWMWCP_ROUND as *const i32).cast(),
            4,
        );
        DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, (&border as *const u32).cast(), 4);
    }
}
/// Give a classic control (button, edit, combo, list, scroll bar, tooltip) the dark or light Explorer theme.
pub fn apply_control(hwnd: HWND, dark: bool) {
    let theme = wide(if dark {
        "DarkMode_Explorer"
    } else {
        "Explorer"
    });
    unsafe { SetWindowTheme(hwnd, theme.as_ptr(), std::ptr::null()) };
}
/// DWM colorization `0xAARRGGBB` to a GDI `COLORREF` (`0x00BBGGRR`).
pub fn argb_to_colorref(argb: u32) -> u32 {
    let (r, g, b) = ((argb >> 16) & 0xFF, (argb >> 8) & 0xFF, argb & 0xFF);
    r | (g << 8) | (b << 16)
}
/// The user's accent colour as a `COLORREF` (Windows blue when unavailable).
pub fn accent_color() -> u32 {
    let (mut argb, mut opaque) = (0u32, 0i32);
    if unsafe { DwmGetColorizationColor(&mut argb, &mut opaque) } < 0 {
        return rgb(0x00, 0x78, 0xD4);
    }
    argb_to_colorref(argb)
}

/// The app icon embedded as resource 1 (see `planor.rc`) at `size` x `size` pixels. Shared (cached by the system), so
/// it is never freed and repeated calls do not leak USER objects.
#[allow(clippy::manual_dangling_ptr)] // MAKEINTRESOURCE: resource id 1, not a pointer
pub fn app_icon(size: i32) -> windows_sys::Win32::UI::WindowsAndMessaging::HICON {
    use windows_sys::Win32::{
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::{IMAGE_ICON, LR_DEFAULTCOLOR, LR_SHARED, LoadImageW},
    };
    unsafe {
        LoadImageW(
            GetModuleHandleW(std::ptr::null()),
            1usize as *const u16,
            IMAGE_ICON,
            size,
            size,
            LR_DEFAULTCOLOR | LR_SHARED,
        ) as _
    }
}

pub const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}
/// `#RRGGBB` to a GDI `COLORREF`; `None` for anything else.
pub fn hex_to_colorref(s: &str) -> Option<u32> {
    let h = s.strip_prefix('#')?;
    (h.len() == 6 && h.bytes().all(|b| b.is_ascii_hexdigit())).then(|| {
        let n = u32::from_str_radix(h, 16).unwrap();
        rgb((n >> 16) as u8, (n >> 8) as u8, n as u8)
    })
}
/// A GDI `COLORREF` to `#RRGGBB` (uppercase).
pub fn colorref_to_hex(c: u32) -> String {
    format!(
        "#{:02X}{:02X}{:02X}",
        c & 0xFF,
        (c >> 8) & 0xFF,
        (c >> 16) & 0xFF
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub bg: u32,
    /// Setting cards.
    pub card: u32,
    /// Edit boxes and drop-downs sitting on a card.
    pub field: u32,
    /// The thin line under a field (replaced by the accent while it has focus).
    pub field_line: u32,
    pub text: u32,
    pub subtext: u32,
    pub border: u32,
    /// Selected navigation item.
    pub nav_sel: u32,
    /// Hovered navigation item or button.
    pub hover: u32,
    /// A switch's outline and knob when off.
    pub track: u32,
    pub error: u32,
}
/// Window colours matching Windows 11 Settings in light and dark.
pub fn palette(dark: bool) -> Palette {
    if dark {
        Palette {
            bg: rgb(0x20, 0x20, 0x20),
            card: rgb(0x2B, 0x2B, 0x2B),
            field: rgb(0x33, 0x33, 0x33),
            field_line: rgb(0x9A, 0x9A, 0x9A),
            text: rgb(0xFF, 0xFF, 0xFF),
            subtext: rgb(0xC8, 0xC8, 0xC8),
            border: rgb(0x36, 0x36, 0x36),
            nav_sel: rgb(0x2D, 0x2D, 0x2D),
            hover: rgb(0x3A, 0x3A, 0x3A),
            track: rgb(0xCF, 0xCF, 0xCF),
            error: rgb(0xFF, 0x99, 0xA4),
        }
    } else {
        Palette {
            bg: rgb(0xF3, 0xF3, 0xF3),
            card: rgb(0xFB, 0xFB, 0xFB),
            field: rgb(0xFF, 0xFF, 0xFF),
            field_line: rgb(0x8A, 0x8A, 0x8A),
            text: rgb(0x1A, 0x1A, 0x1A),
            subtext: rgb(0x5F, 0x5F, 0x5F),
            border: rgb(0xE5, 0xE5, 0xE5),
            nav_sel: rgb(0xE6, 0xE6, 0xE6),
            hover: rgb(0xEE, 0xEE, 0xEE),
            track: rgb(0x5F, 0x5F, 0x5F),
            error: rgb(0xC4, 0x2B, 0x1C),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn luminance(c: u32) -> f64 {
        let lin = |v: u32| {
            let s = v as f64 / 255.0;
            if s <= 0.03928 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(c & 0xFF) + 0.7152 * lin((c >> 8) & 0xFF) + 0.0722 * lin((c >> 16) & 0xFF)
    }
    fn contrast(a: u32, b: u32) -> f64 {
        let (x, y) = (luminance(a), luminance(b));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    }

    #[test]
    fn parse_light_theme_defaults_to_light() {
        assert!(parse_light_theme(None));
        assert!(!parse_light_theme(Some(0)));
        assert!(parse_light_theme(Some(1)));
    }

    #[test]
    fn palette_text_contrasts_background() {
        for dark in [false, true] {
            let p = palette(dark);
            for (name, fg, bg) in [
                ("text/bg", p.text, p.bg),
                ("text/card", p.text, p.card),
                ("text/field", p.text, p.field),
                ("text/nav", p.text, p.nav_sel),
                ("subtext/bg", p.subtext, p.bg),
                ("subtext/card", p.subtext, p.card),
                ("error/card", p.error, p.card),
            ] {
                assert!(
                    contrast(fg, bg) >= 4.5,
                    "dark={dark} {name}: {:.2}",
                    contrast(fg, bg)
                );
            }
        }
    }

    #[test]
    fn hex_colorref_round_trip() {
        assert_eq!(hex_to_colorref("#3B82F6"), Some(rgb(0x3B, 0x82, 0xF6)));
        assert_eq!(colorref_to_hex(rgb(0x3B, 0x82, 0xF6)), "#3B82F6");
        for bad in ["3B82F6", "#GGGGGG", "#FFF", "", "#3B82F6A"] {
            assert_eq!(hex_to_colorref(bad), None, "{bad:?}");
        }
    }
    #[test]
    fn dwm_argb_becomes_colorref() {
        assert_eq!(argb_to_colorref(0xC40078D4), rgb(0x00, 0x78, 0xD4));
    }

    fn relative_luminance(c: u32) -> f64 {
        let chan = |shift: u32| {
            let s = ((c >> shift) & 0xFF) as f64 / 255.0;
            if s <= 0.03928 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * chan(16) + 0.7152 * chan(8) + 0.0722 * chan(0)
    }

    #[test]
    fn placeholder_card_follows_the_windows_theme() {
        // Light theme: a white card, never the dark (near black) one.
        let light = cover_palette(false, None);
        assert_eq!(light, CoverPalette::LIGHT);
        assert!(
            relative_luminance(light.base) > 0.9,
            "light placeholder must be white-ish: {:#08X}",
            light.base
        );
        // Dark theme: the dark card (owner: dark/black in the dark theme).
        let dark = cover_palette(true, None);
        assert_eq!(dark, CoverPalette::DARK);
        assert_eq!(dark.base, 0x161B26);
        assert!(relative_luminance(dark.base) < 0.03);
        // The rim and spinner stay visible on their card in both themes.
        for p in [light, dark] {
            let base = relative_luminance(p.base);
            for (name, c) in [("rim", p.rim), ("track", p.track), ("dot", p.dot)] {
                let ratio = (relative_luminance(c).max(base) + 0.05)
                    / (relative_luminance(c).min(base) + 0.05);
                assert!(
                    ratio > 1.2,
                    "{name}: contrast {ratio:.2} on {:#08X}",
                    p.base
                );
            }
        }
    }

    #[test]
    fn high_contrast_placeholder_uses_system_colors() {
        let sys = SystemColors {
            window: 0x000000,
            window_text: 0xFFFFFF,
            gray_text: 0x808080,
            highlight: 0x00FF00,
        };
        for dark in [false, true] {
            let p = cover_palette(dark, Some(sys));
            assert_eq!(p.base, sys.window);
            assert_eq!(p.rim, sys.window_text);
            assert_eq!(p.track, sys.gray_text);
            assert_eq!(p.dot, sys.highlight);
        }
        // A high contrast theme overrides the dark card even on a dark Windows theme.
        assert_ne!(cover_palette(true, Some(sys)), CoverPalette::DARK);
    }

    #[test]
    fn high_contrast_flag_and_colorref_order() {
        assert!(parse_high_contrast(Some(0x1)));
        assert!(parse_high_contrast(Some(0x1 | 0x80)));
        assert!(!parse_high_contrast(Some(0x0)));
        assert!(!parse_high_contrast(Some(0x2)));
        assert!(!parse_high_contrast(None));
        // GetSysColor returns COLORREF 0x00BBGGRR; Direct2D brushes take 0xRRGGBB.
        assert_eq!(colorref_to_rgb(0x804020), 0x204080);
        assert_eq!(colorref_to_rgb(0x000000), 0x000000);
        assert_eq!(colorref_to_rgb(0xFFFFFF), 0xFFFFFF);
    }
}
