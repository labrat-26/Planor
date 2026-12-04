#![allow(dead_code, unused_imports)]
//! Probe (live, read-mostly): does DWM accept `DWMWA_TRANSITIONS_FORCEDISABLED` for the real browsers' top-level
//! windows? The switch is put back to its previous value (false) straight away. Prints one line per program.
//! Run: cargo test --test native_switch_probe -- --ignored --nocapture
use std::collections::BTreeMap;
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::*;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

fn exe_of(hwnd: HWND) -> String {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return "?(no access)".into();
        }
        let mut buf = [0u16; 520];
        let mut n = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut n);
        CloseHandle(h);
        if ok == 0 {
            return "?".into();
        }
        let full = String::from_utf16_lossy(&buf[..n as usize]);
        full.rsplit(['\\', '/'])
            .next()
            .unwrap_or("?")
            .to_lowercase()
    }
}

unsafe extern "system" fn each(hwnd: HWND, lp: LPARAM) -> i32 {
    unsafe {
        let out = &mut *(lp as *mut Vec<(String, isize)>);
        if IsWindowVisible(hwnd) != 0 && GetWindow(hwnd, GW_OWNER).is_null() {
            out.push((exe_of(hwnd), hwnd as isize));
        }
    }
    1
}

fn set(hwnd: isize, on: bool) -> i32 {
    let v: i32 = on.into();
    unsafe {
        DwmSetWindowAttribute(
            hwnd as _,
            DWMWA_TRANSITIONS_FORCEDISABLED as _,
            (&v as *const i32).cast(),
            4,
        )
    }
}

#[test]
#[ignore]
fn per_window_switch_is_accepted_by_browsers_and_electron() {
    let mut wins: Vec<(String, isize)> = Vec::new();
    unsafe { EnumWindows(Some(each), &mut wins as *mut _ as LPARAM) };
    let mut by: BTreeMap<String, (u32, u32, i32)> = BTreeMap::new();
    for (exe, h) in &wins {
        let hr = set(*h, true);
        if hr >= 0 {
            set(*h, false);
        }
        let e = by.entry(exe.clone()).or_insert((0, 0, 0));
        if hr >= 0 {
            e.0 += 1;
        } else {
            e.1 += 1;
            e.2 = hr;
        }
    }
    for (exe, (ok, refused, hr)) in &by {
        println!("PROBE {exe}: accepted={ok} refused={refused} last_hresult={hr:#x}");
    }
    let known = ["chrome.exe", "msedge.exe", "firefox.exe"];
    for k in known {
        if let Some((ok, refused, _)) = by.get(k) {
            assert!(
                *ok > 0,
                "{k}: DWM refused the per-window switch for all {refused} top-level windows"
            );
        }
    }
}
