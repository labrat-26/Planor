#![allow(dead_code, unused_imports)]
include!("common/helpers.rs");

// Live real-application scenarios on the multi-screen desktop: an aspect-ratio-locked app (the
// Android emulator), a Chromium browser (Edge) with disposable windows, and a native Explorer
// window, each tiled by a test daemon whose only rule tiles that one program. Every scenario leaves
// the owner's windows and the display topology as it found them (journal restore + DisplayGuard).
//
// Run with the owner's planor.exe stopped (these apps would otherwise be tiled by two daemons):
//   target\release\planor.exe stop
//   cargo test --test scn_apps -- --ignored --test-threads=1 --nocapture
//   target\release\planor.exe start

use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};

fn animated_app_daemon(label: &str, ms: &str, process: &str) -> Daemon {
    let d = Daemon::new_animated(label);
    let path = d.dir.join("planor/planor.toml");
    let mut cfg = config_for_test(include_str!("../planor.example.toml"), true)
        .replace("duration_ms = 180", &format!("duration_ms = {ms}"))
        .replace(
            "follow_reduced_motion = true",
            "follow_reduced_motion = false",
        );
    // Tile only the app under test; every other window (the owner's apps) is left alone.
    cfg.push_str(&format!(
        "\n[[rules]]\nprocess = {process:?}\naction = \"tile\"\n[[rules]]\nclass = \"*\"\naction = \"ignore\"\n"
    ));
    fs::write(&path, cfg).unwrap();
    d
}

struct TopWin {
    hwnd: isize,
    class: String,
    title: String,
    process: String,
}

fn process_name(pid: u32) -> String {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return String::new();
        }
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(h);
        if ok == 0 {
            return String::new();
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        full.rsplit(['\\', '/'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase()
    }
}

fn top_windows() -> Vec<TopWin> {
    unsafe extern "system" fn cb(h: HWND, l: isize) -> i32 {
        unsafe {
            if IsWindowVisible(h) == 0 {
                return 1;
            }
            let mut title = [0u16; 512];
            let tl = GetWindowTextW(h, title.as_mut_ptr(), title.len() as i32);
            let mut class = [0u16; 256];
            let cl = GetClassNameW(h, class.as_mut_ptr(), class.len() as i32);
            let mut pid = 0u32;
            GetWindowThreadProcessId(h, &mut pid);
            let v = &mut *(l as *mut Vec<TopWin>);
            v.push(TopWin {
                hwnd: h as isize,
                class: String::from_utf16_lossy(&class[..cl.max(0) as usize]),
                title: String::from_utf16_lossy(&title[..tl.max(0) as usize]),
                process: process_name(pid),
            });
        }
        1
    }
    let mut v: Vec<TopWin> = Vec::new();
    unsafe { EnumWindows(Some(cb), &mut v as *mut _ as isize) };
    v
}

/// Visible (DWM extended) frame of a window as [left, top, right, bottom].
fn visible_frame(hwnd: isize) -> Option<[i32; 4]> {
    let mut r = RECT::default();
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd as _,
            DWMWA_EXTENDED_FRAME_BOUNDS as _,
            (&mut r as *mut RECT).cast(),
            size_of::<RECT>() as _,
        )
    };
    (hr >= 0).then_some([r.left, r.top, r.right, r.bottom])
}

fn state_json(d: &Daemon) -> Option<serde_json::Value> {
    let out = d.call_output(&["state", "--json"]);
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

fn tile_of(d: &Daemon, id: isize) -> Option<serde_json::Value> {
    let v = state_json(d)?;
    v["tiles"]
        .as_array()?
        .iter()
        .find(|t| t["id"].as_i64() == Some(id as i64))
        .cloned()
}

fn json_rect(v: &serde_json::Value) -> Option<[i32; 4]> {
    let o = v.as_object()?;
    let x = o.get("x")?.as_i64()? as i32;
    let y = o.get("y")?.as_i64()? as i32;
    let w = o.get("w")?.as_i64()? as i32;
    let h = o.get("h")?.as_i64()? as i32;
    Some([x, y, x + w, y + h])
}

fn app_window(process: &str, class_prefix: &str, title_prefix: &str) -> Option<TopWin> {
    top_windows().into_iter().find(|w| {
        w.process == process
            && w.class.starts_with(class_prefix)
            && w.title.starts_with(title_prefix)
    })
}

fn is_iconic(hwnd: isize) -> bool {
    unsafe { IsIconic(hwnd as _) != 0 }
}

fn rect_near(a: [i32; 4], b: [i32; 4], tol: i32) -> bool {
    (0..4).all(|k| (a[k] - b[k]).abs() <= tol)
}

fn monitor_containing(r: [i32; 4]) -> Option<(RECT, RECT)> {
    let cx = (r[0] + r[2]) / 2;
    let cy = (r[1] + r[3]) / 2;
    mons()
        .into_iter()
        .find(|(m, _)| cx >= m.left && cx < m.right && cy >= m.top && cy < m.bottom)
}

fn on_some_monitor(hwnd: isize) -> bool {
    visible_frame(hwnd).is_some_and(|r| monitor_containing(r).is_some())
}

// ---- 0. harmless inventory check (runs beside any daemon; the app scenarios below need planor.exe stopped) ----

#[test]
#[ignore]
fn visible_top_level_windows_are_enumerable() {
    let wins = top_windows();
    assert!(
        wins.iter()
            .any(|w| w.class == "Shell_TrayWnd" || w.class == "Progman"),
        "expected the shell's taskbar or desktop window among {} visible top-level windows",
        wins.len()
    );
    assert!(
        wins.iter().any(|w| !w.process.is_empty()),
        "expected process names for visible top-level windows"
    );
}

// ---- 1. Android emulator: aspect-ratio-locked phone window adopts its real tile ----

#[test]
#[ignore]
fn android_emulator_window_matches_its_tile_and_survives_hotplug() {
    aware();
    let Some(emu) = app_window("qemu-system-x86_64.exe", "Qt", "Android Emulator") else {
        println!("SKIPPED_NO_VISIBLE_ANDROID_EMULATOR");
        return;
    };
    let orig = visible_frame(emu.hwnd).expect("emulator visible frame");
    let (mon_bounds, mon_work) = monitor_containing(orig).expect("emulator starts on a monitor");
    let landscape = mon_bounds.right - mon_bounds.left >= mon_bounds.bottom - mon_bounds.top;

    let mut d = animated_app_daemon("app-android-emu", "180", "qemu-system-x86_64.exe");
    d.start();

    // The emulator accepts the requested width for ~300 ms and then snaps back to its phone aspect
    // ratio. The daemon must observe the settled frame and adopt it as the tile instead of leaving
    // half the tile empty.
    let adopted = eventually(12, || {
        let (Some(t), Some(r)) = (tile_of(&d, emu.hwnd), visible_frame(emu.hwnd)) else {
            return false;
        };
        let (Some(exp), Some(os)) = (json_rect(&t["expected_rect"]), json_rect(&t["os_rect"]))
        else {
            return false;
        };
        let (exp_w, exp_h) = (exp[2] - exp[0], exp[3] - exp[1]);
        let (r_w, r_h) = (r[2] - r[0], r[3] - r[1]);
        let axis_ok = if landscape {
            (exp_w - r_w).abs() <= 4 && (exp_h - (mon_work.bottom - mon_work.top)).abs() <= 6
        } else {
            (exp_h - r_h).abs() <= 4
        };
        axis_ok && rect_near(exp, os, 4) && os[0] >= mon_work.left - 4 && os[1] >= mon_work.top - 4
    });
    let t = tile_of(&d, emu.hwnd).expect("emulator tile in daemon state");
    let r = visible_frame(emu.hwnd).expect("emulator frame");
    let exp = json_rect(&t["expected_rect"]).unwrap();
    let os = json_rect(&t["os_rect"]).unwrap();
    assert!(
        adopted,
        "Android emulator: the tile must adopt the app's real frame (landscape={landscape}): expected tile {:?} ({:?}), real window frame {:?}, os_rect {:?}, work area {:?}",
        exp,
        (exp[2] - exp[0], exp[3] - exp[1]),
        r,
        os,
        (mon_work.left, mon_work.top, mon_work.right, mon_work.bottom)
    );
    // No tug of war: the layout stays adopted over the next second.
    thread::sleep(Duration::from_millis(1100));
    let os2 = json_rect(&tile_of(&d, emu.hwnd).expect("tile still there")["os_rect"]).unwrap();
    let r2 = visible_frame(emu.hwnd).unwrap();
    assert!(
        rect_near(os, os2, 2) && rect_near(r, r2, 2),
        "Android emulator: layout must stay put after adoption; os {os:?} -> {os2:?}, frame {r:?} -> {r2:?}"
    );

    // Hotplug: remove the external screens and bring them back while the emulator is tiled. Its
    // home monitor (the primary) stays attached, so it must stay reachable and keep its adopted
    // tile, and nothing may be lost.
    {
        let guard = DisplayGuard::internal_only();
        assert!(
            eventually(10, || mons().len() == 1),
            "after /internal: expected 1 monitor, observed {}",
            mons().len()
        );
        let ok = eventually(6, || on_some_monitor(emu.hwnd) && !is_iconic(emu.hwnd));
        assert!(
            ok,
            "Android emulator during the outage of the external screens: expected reachable and not minimized; frame {:?} iconic={}",
            visible_frame(emu.hwnd),
            is_iconic(emu.hwnd)
        );
        drop(guard);
        assert!(
            eventually(10, || mons().len() >= 2),
            "after /extend: expected the external screens back, observed {}",
            mons().len()
        );
        thread::sleep(Duration::from_millis(500));
    }
    let restored = eventually(10, || {
        let (Some(t), Some(r)) = (tile_of(&d, emu.hwnd), visible_frame(emu.hwnd)) else {
            return false;
        };
        let (Some(exp), Some(os)) = (json_rect(&t["expected_rect"]), json_rect(&t["os_rect"]))
        else {
            return false;
        };
        let (r_w, r_h) = (r[2] - r[0], r[3] - r[1]);
        let (exp_w, exp_h) = (exp[2] - exp[0], exp[3] - exp[1]);
        let axis_ok = if landscape {
            (exp_w - r_w).abs() <= 4
        } else {
            (exp_h - r_h).abs() <= 4
        };
        on_some_monitor(emu.hwnd) && !is_iconic(emu.hwnd) && axis_ok && rect_near(exp, os, 4)
    });
    assert!(
        restored,
        "Android emulator after hotplug round trip: expected reachable with its adopted tile again; tile {:?} frame {:?} iconic={}",
        tile_of(&d, emu.hwnd),
        visible_frame(emu.hwnd),
        is_iconic(emu.hwnd)
    );

    // Stopping the daemon puts the emulator back where it was (journal restore, not minimized).
    d.stop();
    assert!(
        eventually(6, || !is_iconic(emu.hwnd)
            && visible_frame(emu.hwnd).is_some_and(|f| rect_near(f, orig, 12))),
        "Android emulator after daemon stop: expected its original frame {orig:?}, observed {:?} iconic={}",
        visible_frame(emu.hwnd),
        is_iconic(emu.hwnd)
    );
}

// ---- 2. Chromium browser (Edge) with disposable windows: new window, close, no lost window ----

const EDGE_PATHS: [&str; 2] = [
    "C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe",
    "C:\\Program Files\\Microsoft\\Edge\\Application\\msedge.exe",
];

fn edge_exe() -> Option<&'static str> {
    EDGE_PATHS.iter().copied().find(|p| Path::new(p).is_file())
}

#[test]
#[ignore]
fn browser_disposable_windows_are_tiled_animated_and_closed_cleanly() {
    aware();
    let Some(edge) = edge_exe() else {
        println!("SKIPPED_NO_EDGE");
        return;
    };
    if mons().len() < 2 {
        println!("SKIPPED_SINGLE_MONITOR");
        return;
    }
    let m0 = mons();
    let prof = std::env::temp_dir().join(format!("planor-live-edge-{}", std::process::id()));
    let _ = fs::remove_dir_all(&prof);
    fs::create_dir_all(&prof).unwrap();
    let title = format!("PlanorLiveEdge{}", std::process::id());
    let page = prof.join("page.html");
    fs::write(
        &page,
        format!("<!doctype html><title>{title}</title><h1>planor live</h1>"),
    )
    .unwrap();
    let url = format!("file:///{}", page.to_string_lossy().replace('\\', "/"));
    let prof_arg = format!("--user-data-dir={}", prof.to_string_lossy());
    let launch = |url: &str| {
        Command::new(edge)
            .args([
                prof_arg.as_str(),
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-session-crashed-bubble",
                "--hide-crash-restore-bubble",
                "--new-window",
                "--window-size=900,700",
                url,
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start Edge")
    };
    let mut child = launch(&url);
    let first = (0..80).find_map(|_| {
        thread::sleep(Duration::from_millis(250));
        app_window("msedge.exe", "Chrome_WidgetWin_1", &title)
    });
    let Some(first) = first else {
        let _ = child.kill();
        let _ = fs::remove_dir_all(&prof);
        panic!("Edge window with title {title:?} did not appear");
    };
    let first_hwnd = first.hwnd;

    let mut d = animated_app_daemon("app-edge", "180", "msedge.exe");
    d.start();
    let tiled = eventually(10, || {
        let (Some(t), Some(r)) = (tile_of(&d, first_hwnd), visible_frame(first_hwnd)) else {
            return false;
        };
        let (Some(exp), Some(os)) = (json_rect(&t["expected_rect"]), json_rect(&t["os_rect"]))
        else {
            return false;
        };
        rect_near(exp, os, 4) && rect_near(os, r, 4)
    });
    assert!(
        tiled,
        "browser window {:#x}: expected it tiled in its slot (expected == os == real frame); tile {:?} frame {:?}",
        first_hwnd,
        tile_of(&d, first_hwnd),
        visible_frame(first_hwnd)
    );
    let first_rect = json_rect(&tile_of(&d, first_hwnd).unwrap()["expected_rect"]).unwrap();
    assert!(
        monitor_containing(first_rect).is_some(),
        "browser window must be inside a monitor: {first_rect:?}"
    );

    // A second disposable window opens in the same browser: the daemon tiles it as a new window.
    let _ = launch(&url);
    let second = (0..80).find_map(|_| {
        thread::sleep(Duration::from_millis(250));
        app_window("msedge.exe", "Chrome_WidgetWin_1", &title).filter(|w| w.hwnd != first_hwnd)
    });
    let Some(second) = second else {
        let _ = child.kill();
        let _ = fs::remove_dir_all(&prof);
        panic!("second Edge window did not appear");
    };
    let second_hwnd = second.hwnd;
    let both = eventually(10, || {
        [first_hwnd, second_hwnd].iter().all(|&h| {
            let (Some(t), Some(r)) = (tile_of(&d, h), visible_frame(h)) else {
                return false;
            };
            let (Some(exp), Some(os)) = (json_rect(&t["expected_rect"]), json_rect(&t["os_rect"]))
            else {
                return false;
            };
            rect_near(exp, os, 4) && rect_near(os, r, 4)
        })
    });
    assert!(
        both,
        "both browser windows must be tiled and placed: first {:?} / {:?}, second {:?} / {:?}",
        tile_of(&d, first_hwnd),
        visible_frame(first_hwnd),
        tile_of(&d, second_hwnd),
        visible_frame(second_hwnd)
    );
    // Neither window overlaps the other: the strip gives each its own rect.
    let r1 = json_rect(&tile_of(&d, first_hwnd).unwrap()["expected_rect"]).unwrap();
    let r2 = json_rect(&tile_of(&d, second_hwnd).unwrap()["expected_rect"]).unwrap();
    let overlap =
        (r1[2].min(r2[2]) - r1[0].max(r2[0])).max(0) * (r1[3].min(r2[3]) - r1[1].max(r2[1])).max(0);
    assert_eq!(overlap, 0, "browser tiles overlap: {r1:?} vs {r2:?}");

    // Hotplug round trip with the browser windows: both survive and come back placed.
    {
        let guard = DisplayGuard::internal_only();
        assert!(
            eventually(10, || mons().len() == 1),
            "after /internal: expected 1 monitor, observed {}",
            mons().len()
        );
        let alive = eventually(6, || {
            [first_hwnd, second_hwnd]
                .iter()
                .all(|&h| on_some_monitor(h) && !is_iconic(h))
        });
        assert!(
            alive,
            "browser windows during the outage: expected both reachable on the primary; first {:?} second {:?}",
            visible_frame(first_hwnd),
            visible_frame(second_hwnd)
        );
        drop(guard);
        assert!(
            eventually(10, || {
                mons()
                    .iter()
                    .map(|(rc, _)| [rc.left, rc.top, rc.right, rc.bottom])
                    .collect::<Vec<_>>()
                    == m0
                        .iter()
                        .map(|(rc, _)| [rc.left, rc.top, rc.right, rc.bottom])
                        .collect::<Vec<_>>()
            }),
            "after /extend: the original monitor layout must return"
        );
        thread::sleep(Duration::from_millis(500));
    }
    let back = eventually(10, || {
        [first_hwnd, second_hwnd]
            .iter()
            .all(|&h| on_some_monitor(h) && !is_iconic(h))
    });
    assert!(back, "browser windows lost after hotplug round trip");

    // Close the second window: the daemon drops its tile and keeps the first one placed.
    unsafe {
        PostMessageW(second_hwnd as _, WM_CLOSE, 0, 0);
    }
    let gone = eventually(8, || tile_of(&d, second_hwnd).is_none());
    assert!(
        gone,
        "closed browser window must leave the daemon's tile list: {:?}",
        tile_of(&d, second_hwnd)
    );
    let first_ok = eventually(6, || {
        let (Some(t), Some(r)) = (tile_of(&d, first_hwnd), visible_frame(first_hwnd)) else {
            return false;
        };
        let (Some(exp), Some(os)) = (json_rect(&t["expected_rect"]), json_rect(&t["os_rect"]))
        else {
            return false;
        };
        rect_near(exp, os, 4) && rect_near(os, r, 4)
    });
    assert!(
        first_ok,
        "surviving browser window must stay placed after the other closes: tile {:?} frame {:?}",
        tile_of(&d, first_hwnd),
        visible_frame(first_hwnd)
    );
    d.stop();
    // Clean up our own disposable browser windows and profile.
    unsafe {
        PostMessageW(first_hwnd as _, WM_CLOSE, 0, 0);
    }
    thread::sleep(Duration::from_millis(600));
    let _ = Command::new("taskkill")
        .args(["/PID", &child.id().to_string(), "/T", "/F"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = child.kill();
    let _ = child.wait();
    for _ in 0..10 {
        if fs::remove_dir_all(&prof).is_ok() {
            break;
        }
        thread::sleep(Duration::from_millis(300));
    }
}

// ---- 3. Native Windows Explorer folder window: open animation, tiled, closes cleanly ----

#[test]
#[ignore]
fn native_explorer_window_opens_tiled_and_closes_cleanly() {
    aware();
    let folder = std::env::temp_dir().join(format!("planor-live-folder-{}", std::process::id()));
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder).unwrap();
    let folder_name = folder.file_name().unwrap().to_string_lossy().to_string();
    let mut d = animated_app_daemon("app-explorer", "180", "explorer.exe");
    d.start();
    let spawned = Command::new("explorer.exe")
        .arg(&folder)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let spawned_ok = spawned.is_ok();
    let win = (0..60).find_map(|_| {
        thread::sleep(Duration::from_millis(250));
        app_window("explorer.exe", "CabinetWClass", &folder_name)
    });
    let Some(win) = win else {
        d.stop();
        let _ = fs::remove_dir_all(&folder);
        println!("SKIPPED_NO_EXPLORER_WINDOW (spawned={spawned_ok})");
        return;
    };
    let hwnd = win.hwnd;

    // The Explorer window is tiled (fills its slot) and focused.
    let tiled = eventually(10, || {
        let (Some(t), Some(r)) = (tile_of(&d, hwnd), visible_frame(hwnd)) else {
            return false;
        };
        let (Some(exp), Some(os)) = (json_rect(&t["expected_rect"]), json_rect(&t["os_rect"]))
        else {
            return false;
        };
        rect_near(exp, os, 4) && rect_near(os, r, 4)
    });
    assert!(
        tiled,
        "Explorer window {hwnd:#x}: expected tiled in its slot (expected == os == real frame); tile {:?} frame {:?}",
        tile_of(&d, hwnd),
        visible_frame(hwnd)
    );
    let rect = json_rect(&tile_of(&d, hwnd).unwrap()["expected_rect"]).unwrap();
    assert!(
        monitor_containing(rect).is_some(),
        "Explorer window must be inside a monitor: {rect:?}"
    );

    // Close it: the daemon removes the tile and stays alive.
    unsafe {
        PostMessageW(hwnd as _, WM_CLOSE, 0, 0);
    }
    let gone = eventually(8, || tile_of(&d, hwnd).is_none());
    assert!(
        gone,
        "closed Explorer window must leave the daemon's tile list: {:?}",
        tile_of(&d, hwnd)
    );
    assert!(
        d.p.as_mut()
            .is_some_and(|p| p.try_wait().unwrap().is_none())
            && d.call("reload"),
        "daemon must stay alive after the Explorer window closes"
    );
    d.stop();
    let _ = fs::remove_dir_all(&folder);
}
