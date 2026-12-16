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
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, mouse_event,
};

fn animated_app_daemon(label: &str, ms: &str, process: &str) -> Daemon {
    animated_app_daemon_rules(
        label,
        ms,
        &format!(
            "\n[[rules]]\nprocess = {process:?}\naction = \"tile\"\n[[rules]]\nclass = \"*\"\naction = \"ignore\"\n"
        ),
    )
}

/// Same, but also tiles `PlanorSentinel_p*` windows so a sentinel neighbour can sit beside the app.
fn animated_app_daemon_with_sentinel(label: &str, ms: &str, process: &str) -> Daemon {
    // Class rules match exactly (only the special catch-all  is a wildcard), so the sentinel
    // class of this test process is spliced in by name.
    let cls = format!("PlanorSentinel_p{}", std::process::id());
    animated_app_daemon_rules(
        label,
        ms,
        &format!(
            "\n[[rules]]\nprocess = {process:?}\naction = \"tile\"\n[[rules]]\nclass = {cls:?}\naction = \"tile\"\n[[rules]]\nclass = \"*\"\naction = \"ignore\"\n"
        ),
    )
}

fn animated_app_daemon_rules(label: &str, ms: &str, rules: &str) -> Daemon {
    let d = Daemon::new_animated(label);
    let path = d.dir.join("planor/planor.toml");
    let mut cfg = config_for_test(include_str!("../planor.example.toml"), true)
        .replace("duration_ms = 180", &format!("duration_ms = {ms}"))
        .replace(
            "follow_reduced_motion = true",
            "follow_reduced_motion = false",
        );
    // Tile only the app under test; every other window (the owner's apps) is left alone.
    cfg.push_str(rules);
    fs::write(&path, cfg).unwrap();
    d
}

struct TopWin {
    hwnd: isize,
    owner: isize,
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
                owner: GetWindow(h, GW_OWNER) as isize,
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

/// Visible frames of the top-level windows owned by `owner` (dockable tool palettes, e.g. the
/// Android emulator's side toolbar).
fn owned_frames(owner: isize) -> Vec<[i32; 4]> {
    top_windows()
        .into_iter()
        .filter(|w| w.owner == owner && w.hwnd != owner)
        .filter_map(|w| visible_frame(w.hwnd))
        .collect()
}

fn intersect_area(a: [i32; 4], b: [i32; 4]) -> i64 {
    let w = (a[2].min(b[2]) - a[0].max(b[0])).max(0) as i64;
    let h = (a[3].min(b[3]) - a[1].max(b[1])).max(0) as i64;
    w * h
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

    let mut d =
        animated_app_daemon_with_sentinel("app-android-emu", "180", "qemu-system-x86_64.exe");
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
        // The phone aspect lock makes the settled frame narrower than the work area: the app
        // accepts the full width only transiently (~300 ms) before snapping back, so a full-width
        // match is not the settled adoption yet.
        let narrow_ok = r_w + 8 < (mon_work.right - mon_work.left);
        let axis_ok = if landscape {
            (exp_w - r_w).abs() <= 4 && (exp_h - (mon_work.bottom - mon_work.top)).abs() <= 6
        } else {
            (exp_h - r_h).abs() <= 4
        };
        narrow_ok
            && axis_ok
            && rect_near(exp, os, 4)
            && os[0] >= mon_work.left - 4
            && os[1] >= mon_work.top - 4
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

    // Palette + neighbour: the emulator's side toolbar is an owned tool window that sticks out past
    // the phone window's right edge. A second window on the same monitor must sit far enough away
    // that its tile never covers the toolbar, while the emulator's own tile stays its real frame.
    {
        let (mon_b, _) = monitor_containing(r).expect("emulator monitor for neighbour");
        unsafe {
            SetCursorPos(
                (mon_b.left + mon_b.right) / 2,
                (mon_b.top + mon_b.bottom) / 2,
            );
        }
        thread::sleep(Duration::from_millis(80));
        let nb = Sentinel::at(0, 0, mon_b.left + 120, mon_b.top + 160);
        let nb_hwnd = nb.hwnd;
        let both = eventually(10, || {
            let (Some(te), Some(tn)) = (tile_of(&d, emu.hwnd), tile_of(&d, nb_hwnd)) else {
                return false;
            };
            let ok = |t: &serde_json::Value| {
                let (Some(exp), Some(os)) =
                    (json_rect(&t["expected_rect"]), json_rect(&t["os_rect"]))
                else {
                    return false;
                };
                rect_near(exp, os, 4)
            };
            ok(&te) && ok(&tn)
        });
        let te = tile_of(&d, emu.hwnd).expect("emulator tile");
        let tn = tile_of(&d, nb_hwnd).expect("neighbour tile");
        let ph_exp = json_rect(&te["expected_rect"]).unwrap();
        let nb_exp = json_rect(&tn["expected_rect"]).unwrap();
        assert!(
            both,
            "emulator + neighbour on monitor {:?}: both must settle with expected == os; emulator {:?} neighbour {:?}",
            (mon_b.left, mon_b.top, mon_b.right, mon_b.bottom),
            te,
            tn
        );
        let ph_frame = visible_frame(emu.hwnd).unwrap();
        assert!(
            (ph_exp[2] - ph_exp[0] - (ph_frame[2] - ph_frame[0])).abs() <= 4,
            "emulator tile must stay its real frame width beside a neighbour: tile {ph_exp:?} frame {ph_frame:?}"
        );
        assert_eq!(
            intersect_area(ph_exp, nb_exp),
            0,
            "neighbour tile {nb_exp:?} overlaps the emulator tile {ph_exp:?}"
        );
        let palettes = owned_frames(emu.hwnd);
        assert!(
            !palettes.is_empty(),
            "expected the emulator's owned side toolbar to be a visible top-level window"
        );
        for p in &palettes {
            assert_eq!(
                intersect_area(*p, nb_exp),
                0,
                "neighbour tile {nb_exp:?} covers the emulator palette {p:?}; emulator tile {ph_exp:?}"
            );
        }
        drop(nb);
        assert!(
            eventually(6, || tile_of(&d, nb_hwnd).is_none()),
            "closed neighbour window must leave the daemon's tile list"
        );
        thread::sleep(Duration::from_millis(200));
    }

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
        let narrow_ok = r_w + 8 < (mon_work.right - mon_work.left);
        let axis_ok = if landscape {
            (exp_w - r_w).abs() <= 4
        } else {
            (exp_h - r_h).abs() <= 4
        };
        on_some_monitor(emu.hwnd)
            && !is_iconic(emu.hwnd)
            && narrow_ok
            && axis_ok
            && rect_near(exp, os, 4)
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

    // Portrait monitor: the phone window keeps the full work height and is narrower than the work
    // area. Its tile must be clamped to the real width (not the full monitor width) and match it.
    if let Some((pbound, pwork)) = mons().into_iter().find(|(b, _)| is_portrait(b)) {
        let mut outer = RECT::default();
        assert_ne!(unsafe { GetWindowRect(emu.hwnd as _, &mut outer) }, 0);
        let (ow, oh) = (outer.right - outer.left, outer.bottom - outer.top);
        let px = pwork.left + ((pwork.right - pwork.left) - ow).max(0) / 2;
        let py = pwork.top + 100;
        unsafe {
            SetWindowPos(
                emu.hwnd as _,
                null_mut(),
                px,
                py,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        thread::sleep(Duration::from_millis(400));
        let mut d2 =
            animated_app_daemon("app-android-emu-portrait", "180", "qemu-system-x86_64.exe");
        d2.start();
        let on_portrait = eventually(12, || {
            let (Some(t), Some(fr)) = (tile_of(&d2, emu.hwnd), visible_frame(emu.hwnd)) else {
                return false;
            };
            let (Some(exp), Some(os)) = (json_rect(&t["expected_rect"]), json_rect(&t["os_rect"]))
            else {
                return false;
            };
            let inside = exp[0] >= pbound.left - 4
                && exp[1] >= pbound.top - 4
                && exp[2] <= pbound.right + 4
                && exp[3] <= pbound.bottom + 4;
            inside && rect_near(exp, os, 4) && rect_near(os, fr, 4)
        });
        let t = tile_of(&d2, emu.hwnd);
        let fr = visible_frame(emu.hwnd);
        assert!(
            on_portrait,
            "Android emulator on the portrait monitor {:?}: expected its tile clamped to the real frame and inside the monitor; tile {:?} frame {:?}",
            (pbound.left, pbound.top, pbound.right, pbound.bottom),
            t,
            fr
        );
        let exp = json_rect(&t.unwrap()["expected_rect"]).unwrap();
        let fr = fr.unwrap();
        assert!(
            (exp[2] - exp[0] - (fr[2] - fr[0])).abs() <= 4,
            "portrait tile width must equal the real frame width: tile {exp:?} frame {fr:?}"
        );
        d2.stop();
        // Put the disposable emulator back at its starting place.
        unsafe {
            SetWindowPos(
                emu.hwnd as _,
                null_mut(),
                outer.left,
                outer.top,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        let _ = oh;
    }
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
        let _ = kill_verified_tree(child.id(), "msedge.exe", &prof);
        let _ = child.kill();
        let _ = fs::remove_dir_all(&prof);
        panic!("Edge window with title {title:?} did not appear");
    };
    let first_hwnd = first.hwnd;
    let first_pid = window_process_id(first_hwnd).unwrap_or(0);
    assert!(
        pid_in_process_tree(first_pid, child.id())
            && process_runs_identity(first_pid, "msedge.exe", &prof),
        "Edge window {first_hwnd:#x} (pid {first_pid}) is not the test's own Edge with profile {}; it was not touched",
        prof.display()
    );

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
        let _ = kill_verified_tree(child.id(), "msedge.exe", &prof);
        let _ = child.kill();
        let _ = fs::remove_dir_all(&prof);
        panic!("second Edge window did not appear");
    };
    let second_hwnd = second.hwnd;
    assert_eq!(
        window_process_id(second_hwnd),
        Some(first_pid),
        "second Edge window {second_hwnd:#x} must belong to the test's verified Edge process {first_pid}"
    );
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
    assert!(
        close_window_of_verified_process(second_hwnd, "msedge.exe", &prof),
        "second Edge window {second_hwnd:#x} is not owned by the test's verified Edge; it was not closed"
    );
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
    // Clean up our own disposable browser windows and profile only.
    assert!(
        close_window_of_verified_process(first_hwnd, "msedge.exe", &prof),
        "first Edge window {first_hwnd:#x} is not owned by the test's verified Edge; it was not closed"
    );
    thread::sleep(Duration::from_millis(600));
    let _ = kill_verified_tree(first_pid, "msedge.exe", &prof);
    let _ = kill_verified_tree(child.id(), "msedge.exe", &prof);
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

// ---- 4. Chromium tab tear-out/reparent with a disposable Chrome profile and a sentinel neighbour ----

fn root_at_point(x: i32, y: i32) -> isize {
    unsafe { GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT) as isize }
}

fn sample_primary(cap: &Capture, samples: &mut usize, blank: &mut usize) {
    if let Ok((_t, _w, _h, boxes)) = cap.boxes() {
        *samples += 1;
        let seen = boxes[0].is_some_and(|r| r.2 - r.0 > 20 && r.3 - r.1 > 20);
        if !seen {
            *blank += 1;
        }
    }
}

#[test]
#[ignore]
fn browser_tab_tear_out_reparents_without_blanking_or_neighbour_jump() {
    aware();
    let Some(chrome) = [
        "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe",
        "C:\\Program Files (x86)\\Google\\Chrome\\Application\\chrome.exe",
    ]
    .into_iter()
    .find(|p| Path::new(p).is_file()) else {
        println!("SKIPPED_NO_CHROME");
        return;
    };
    let ms = mons();
    if ms.len() < 2 {
        println!("SKIPPED_SINGLE_MONITOR");
        return;
    }
    let primary = ms[0].0;
    let target = ms[1].0;
    // The test daemon's rule tiles chrome.exe, so a visible window of the owner's Chrome would be tiled into the
    // test's strip. The test never minimizes, restores or closes a Chrome window it did not launch: it refuses to
    // run beside the owner's Chrome windows (the same rule as scn_video's real-browser tests).
    let foreign = visible_tileable_windows_of_exe("chrome.exe", "Chrome_WidgetWin_1");
    assert!(
        foreign.is_empty(),
        "close the open Chrome windows first (windows {:?}); the test's tile rule would tile them too",
        foreign
            .iter()
            .map(|w| format!("{:#x} {:?}", w.hwnd, w.title))
            .collect::<Vec<_>>()
    );

    let dir = std::env::temp_dir().join(format!("planor-live-tearout-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let prog = std::process::id();
    let title_a = format!("PlanorTearA{prog}");
    let title_b = format!("PlanorTearB{prog}");
    let a = dir.join("a.html");
    let b = dir.join("b.html");
    fs::write(
        &a,
        format!("<!doctype html><title>{title_a}</title><h1>tab A</h1>"),
    )
    .unwrap();
    fs::write(
        &b,
        format!("<!doctype html><title>{title_b}</title><h1>tab B</h1>"),
    )
    .unwrap();
    let url = |p: &Path| format!("file:///{}", p.to_string_lossy().replace('\\', "/"));
    let prof_dir = dir.join("prof");
    let prof_arg = format!("--user-data-dir={}", prof_dir.to_string_lossy());
    let mut child = Command::new(chrome)
        .args([
            prof_arg.as_str(),
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-session-crashed-bubble",
            "--hide-crash-restore-bubble",
            "--new-window",
            "--window-size=900,700",
            &url(&a),
            &url(&b),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start Chrome");
    let Some(win) = (0..60).find_map(|_| {
        thread::sleep(Duration::from_millis(250));
        app_window("chrome.exe", "Chrome_WidgetWin_1", &title_a)
    }) else {
        // Clean up only the Chrome tree this test launched: never by image name.
        let _ = kill_verified_tree(child.id(), "chrome.exe", &prof_dir);
        let _ = child.kill();
        let _ = child.wait();
        let _ = fs::remove_dir_all(&dir);
        panic!("disposable Chrome window with title {title_a:?} did not appear");
    };
    let chrome_hwnd = win.hwnd;
    let chrome_pid = window_process_id(chrome_hwnd).unwrap_or(0);
    assert!(
        pid_in_process_tree(chrome_pid, child.id())
            && process_runs_identity(chrome_pid, "chrome.exe", &prof_dir),
        "disposable Chrome window {chrome_hwnd:#x} (pid {chrome_pid}) is not the test's own Chrome with profile {}; \
         it was not touched",
        prof_dir.display()
    );
    let sentinel = Sentinel::new(0, 0);
    let sent_hwnd = sentinel.hwnd;
    let mut d = animated_app_daemon_with_sentinel("app-tearout", "180", "chrome.exe");
    d.start();
    let settled = eventually(12, || {
        [chrome_hwnd, sent_hwnd].iter().all(|&h| {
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
        settled,
        "browser + sentinel neighbour must settle tiled: chrome {:?} sentinel {:?}",
        tile_of(&d, chrome_hwnd),
        tile_of(&d, sent_hwnd)
    );
    thread::sleep(Duration::from_millis(500));
    let before_chrome = json_rect(&tile_of(&d, chrome_hwnd).unwrap()["expected_rect"]).unwrap();
    let before_sent = json_rect(&tile_of(&d, sent_hwnd).unwrap()["expected_rect"]).unwrap();

    // Real mouse tear-out of the second tab, dropped on the second monitor.
    let mut outer = RECT::default();
    assert_ne!(unsafe { GetWindowRect(chrome_hwnd as _, &mut outer) }, 0);
    let start = (outer.left + 497, outer.top + 28);
    assert_eq!(
        root_at_point(start.0, start.1),
        chrome_hwnd,
        "precondition: the tear-out press point {start:?} must be on the disposable Chrome window's tab strip (outer rect {:?})",
        [outer.left, outer.top, outer.right, outer.bottom]
    );
    let target_pt = (
        (target.left + target.right) / 2,
        (target.top + target.bottom) / 2,
    );
    let mut saved = POINT::default();
    unsafe { GetCursorPos(&mut saved) };
    let cap = Capture::open_primary_auto().expect("DXGI duplication of the primary monitor");
    let mut samples = 0usize;
    let mut blank = 0usize;
    unsafe {
        SetCursorPos(start.0, start.1);
    }
    thread::sleep(Duration::from_millis(120));
    unsafe { mouse_event(MOUSEEVENTF_LEFTDOWN, 0, 0, 0, 0) };
    thread::sleep(Duration::from_millis(120));
    let steps = 30;
    for i in 1..=steps {
        let x = start.0 + (target_pt.0 - start.0) * i / steps;
        let y = start.1 + (target_pt.1 - start.1) * i / steps;
        unsafe {
            SetCursorPos(x, y);
        }
        sample_primary(&cap, &mut samples, &mut blank);
        thread::sleep(Duration::from_millis(20));
    }
    // While the button is still held, the torn-out window must be held back (not tiled yet) and
    // the neighbour tiles on the primary must not move.
    let mut tiles_while_held = Vec::new();
    for _ in 0..4 {
        sample_primary(&cap, &mut samples, &mut blank);
        let held_state = state_json(&d).expect("daemon state while holding");
        let tiles = held_state["tiles"].as_array().cloned().unwrap_or_default();
        tiles_while_held.push(tiles.len());
        let exp_of = |h: isize| {
            tiles
                .iter()
                .find(|t| t["id"].as_i64() == Some(h as i64))
                .and_then(|t| json_rect(&t["expected_rect"]))
        };
        assert_eq!(
            exp_of(chrome_hwnd),
            Some(before_chrome),
            "the browser's neighbour tile must not jump while the tab is being torn out"
        );
        assert_eq!(
            exp_of(sent_hwnd),
            Some(before_sent),
            "the sentinel neighbour tile must not jump while the tab is being torn out"
        );
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        tiles_while_held.iter().all(|&n| n == 2),
        "the torn-out window must be held until the mouse button is released, tile counts while held: {tiles_while_held:?}"
    );
    // Release: the torn tab becomes a new window on the drop monitor.
    unsafe { mouse_event(MOUSEEVENTF_LEFTUP, 0, 0, 0, 0) };
    unsafe {
        SetCursorPos(saved.x, saved.y);
    }
    let torn = (0..60).find_map(|_| {
        thread::sleep(Duration::from_millis(200));
        app_window("chrome.exe", "Chrome_WidgetWin_1", &title_b)
    });
    let Some(torn) = torn else {
        let _ = fs::remove_dir_all(&dir);
        panic!("the torn-out tab window {title_b:?} did not appear");
    };
    let torn_hwnd = torn.hwnd;
    assert_eq!(
        window_process_id(torn_hwnd),
        Some(chrome_pid),
        "the torn-out window {torn_hwnd:#x} must belong to the test's launched Chrome process {chrome_pid}"
    );
    assert!(
        process_runs_identity(chrome_pid, "chrome.exe", &prof_dir),
        "pid {chrome_pid} does not run the test's Chrome profile {}; its window was not touched",
        prof_dir.display()
    );
    let placed = eventually(12, || {
        let Some(st) = state_json(&d) else {
            return false;
        };
        let tiles = st["tiles"].as_array().cloned().unwrap_or_default();
        if tiles.len() != 3 {
            return false;
        }
        let ok = |h: isize| {
            let (Some(t), Some(r)) = (
                tiles
                    .iter()
                    .find(|t| t["id"].as_i64() == Some(h as i64))
                    .cloned(),
                visible_frame(h),
            ) else {
                return false;
            };
            let (Some(exp), Some(os)) = (json_rect(&t["expected_rect"]), json_rect(&t["os_rect"]))
            else {
                return false;
            };
            rect_near(exp, os, 4) && rect_near(os, r, 4)
        };
        ok(chrome_hwnd) && ok(sent_hwnd) && ok(torn_hwnd)
    });
    assert!(
        placed,
        "after tear-out: expected 3 tiled windows placed (chrome {:?}, sentinel {:?}, torn {:?})",
        tile_of(&d, chrome_hwnd),
        tile_of(&d, sent_hwnd),
        tile_of(&d, torn_hwnd)
    );
    let torn_exp = json_rect(&tile_of(&d, torn_hwnd).unwrap()["expected_rect"]).unwrap();
    let after_chrome = json_rect(&tile_of(&d, chrome_hwnd).unwrap()["expected_rect"]).unwrap();
    let after_sent = json_rect(&tile_of(&d, sent_hwnd).unwrap()["expected_rect"]).unwrap();
    assert_eq!(
        after_chrome, before_chrome,
        "the original browser tile must not change after the tear-out lands on another monitor"
    );
    assert_eq!(
        after_sent, before_sent,
        "the sentinel neighbour tile must stay exactly where it was (no neighbour jump)"
    );
    let (tb, _) = monitor_containing(torn_exp).expect("torn window on a monitor");
    assert_eq!(
        (tb.left, tb.top, tb.right, tb.bottom),
        (target.left, target.top, target.right, target.bottom),
        "the torn-out window must be tiled on the monitor it was dropped on: tile {torn_exp:?}"
    );
    assert_eq!(
        intersect_area(torn_exp, before_chrome),
        0,
        "the torn-out tile {torn_exp:?} overlaps the primary browser tile {before_chrome:?}"
    );
    for _ in 0..8 {
        sample_primary(&cap, &mut samples, &mut blank);
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        samples >= 30,
        "expected at least 30 captured frames during the tear-out, observed {samples}"
    );
    assert_eq!(
        blank, 0,
        "the sentinel neighbour went blank in {blank} of {samples} captured frames during the tear-out"
    );

    d.stop();
    drop(sentinel);
    for h in [chrome_hwnd, torn_hwnd] {
        if window_state(h).is_some() {
            assert!(
                close_window_of_verified_process(h, "chrome.exe", &prof_dir),
                "window {h:#x} is not owned by the test's disposable Chrome (profile {}); it was not closed",
                prof_dir.display()
            );
        }
    }
    thread::sleep(Duration::from_millis(500));
    if chrome_pid != 0 && !kill_verified_tree(chrome_pid, "chrome.exe", &prof_dir) {
        let _ = kill_verified_tree(child.id(), "chrome.exe", &prof_dir);
    }
    let _ = child.kill();
    let _ = child.wait();
    for _ in 0..10 {
        if fs::remove_dir_all(&dir).is_ok() {
            break;
        }
        thread::sleep(Duration::from_millis(300));
    }
    let _ = primary;
}

// ---- 5/6. Real Electron (VS Code) and JetBrains IntelliJ IDEA windows in disposable isolated setups ----

fn move_window_center(hwnd: isize, work: RECT) {
    let mut outer = RECT::default();
    if unsafe { GetWindowRect(hwnd as _, &mut outer) } == 0 {
        return;
    }
    let w = outer.right - outer.left;
    let h = outer.bottom - outer.top;
    let x = work.left + ((work.right - work.left) - w).max(0) / 2;
    let y = work.top + ((work.bottom - work.top) - h).max(0) / 2;
    unsafe {
        SetWindowPos(
            hwnd as _,
            null_mut(),
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

fn tiled_now(d: &Daemon, hwnd: isize, bounds: Option<RECT>) -> bool {
    let (Some(t), Some(fr)) = (tile_of(d, hwnd), visible_frame(hwnd)) else {
        return false;
    };
    let (Some(exp), Some(os)) = (json_rect(&t["expected_rect"]), json_rect(&t["os_rect"])) else {
        return false;
    };
    if !(rect_near(exp, os, 4) && rect_near(os, fr, 4)) {
        return false;
    }
    match bounds {
        Some(b) => {
            exp[0] >= b.left - 4
                && exp[1] >= b.top - 4
                && exp[2] <= b.right + 4
                && exp[3] <= b.bottom + 4
        }
        None => true,
    }
}

fn copy_tree(src: &Path, dst: &Path) {
    let _ = fs::create_dir_all(dst);
    if let Ok(rd) = fs::read_dir(src) {
        for e in rd.flatten() {
            let from = e.path();
            let to = dst.join(e.file_name());
            if from.is_dir() {
                copy_tree(&from, &to);
            } else {
                let _ = fs::copy(&from, &to);
            }
        }
    }
}

#[test]
#[ignore]
fn vscode_electron_window_tiles_animates_and_survives_hotplug() {
    aware();
    let Some(local) = std::env::var_os("LOCALAPPDATA") else {
        println!("SKIPPED_NO_LOCALAPPDATA");
        return;
    };
    let exe = PathBuf::from(&local).join("Programs/Microsoft VS Code/Code.exe");
    if !exe.is_file() {
        println!("SKIPPED_NO_VSCODE");
        return;
    }
    let ms = mons();
    if ms.len() < 2 {
        println!("SKIPPED_SINGLE_MONITOR");
        return;
    }
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("planor-live-vscode-{pid}"));
    let _ = fs::remove_dir_all(&dir);
    let folder = format!("planorvscode{pid}");
    let proj = dir.join(&folder);
    fs::create_dir_all(&proj).unwrap();
    fs::write(proj.join("README.md"), "# planor scratch\n").unwrap();
    let mut child = Command::new(&exe)
        .args([
            format!("--user-data-dir={}", dir.join("data").display()),
            format!("--extensions-dir={}", dir.join("ext").display()),
            "--new-window".into(),
            "--skip-welcome".into(),
            "--skip-release-notes".into(),
            "--disable-workspace-trust".into(),
            proj.to_string_lossy().to_string(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start VS Code");
    let Some(win) = (0..80).find_map(|_| {
        thread::sleep(Duration::from_millis(250));
        app_window("code.exe", "Chrome_WidgetWin_1", &folder)
    }) else {
        let _ = child.kill();
        let _ = fs::remove_dir_all(&dir);
        panic!("VS Code window titled {folder:?} did not appear within 20 s");
    };
    let hwnd = win.hwnd;
    let wpid = window_process_id(hwnd).unwrap_or(0);
    assert!(
        pid_in_process_tree(wpid, child.id()) && process_runs_identity(wpid, "code.exe", &proj),
        "VS Code window {hwnd:#x} (pid {wpid}) is not the test's own VS Code for {}; it was not touched",
        proj.display()
    );

    // Pre-position on the second monitor before the daemon starts, so it tiles there.
    move_window_center(hwnd, ms[1].1);
    thread::sleep(Duration::from_millis(350));
    let mut d = animated_app_daemon("app-vscode", "180", "code.exe");
    d.start();
    assert!(
        eventually(12, || tiled_now(&d, hwnd, Some(ms[1].0))),
        "VS Code must tile on the second monitor {:?}: tile {:?} frame {:?}",
        rect_of(ms[1].0),
        tile_of(&d, hwnd),
        visible_frame(hwnd)
    );

    // Minimize / restore: the Electron window comes back to its tile on the same monitor.
    unsafe { ShowWindow(hwnd as _, SW_MINIMIZE) };
    assert!(
        eventually(4, || is_iconic(hwnd)),
        "VS Code minimize did not take effect"
    );
    unsafe { ShowWindow(hwnd as _, SW_RESTORE) };
    assert!(
        eventually(10, || !is_iconic(hwnd)
            && tiled_now(&d, hwnd, Some(ms[1].0))),
        "VS Code restore must land on its tile on monitor 1: tile {:?} frame {:?} iconic={}",
        tile_of(&d, hwnd),
        visible_frame(hwnd),
        is_iconic(hwnd)
    );

    // Hotplug: remove the external monitors (its monitor goes away -> orphan) and bring them back.
    {
        let guard = DisplayGuard::internal_only();
        assert!(
            eventually(10, || mons().len() == 1),
            "after /internal: expected 1 monitor, observed {}",
            mons().len()
        );
        let ok = eventually(6, || is_iconic(hwnd) || on_some_monitor(hwnd));
        assert!(
            ok,
            "VS Code during the outage of its monitor: expected minimized orphan or reachable; frame {:?} iconic={}",
            visible_frame(hwnd),
            is_iconic(hwnd)
        );
        drop(guard);
        assert!(
            eventually(10, || mons().len() >= 2),
            "after /extend: expected the external monitors back"
        );
        thread::sleep(Duration::from_millis(500));
    }
    assert!(
        eventually(12, || !is_iconic(hwnd)
            && tiled_now(&d, hwnd, Some(ms[1].0))),
        "VS Code after hotplug round trip: expected reachable on monitor 1 at its tile: tile {:?} frame {:?} iconic={}",
        tile_of(&d, hwnd),
        visible_frame(hwnd),
        is_iconic(hwnd)
    );

    // Portrait monitor: re-tile it there after moving the window before a fresh daemon scan.
    d.stop();
    thread::sleep(Duration::from_millis(300));
    let (pb, pw) = ms
        .iter()
        .find(|(b, _)| is_portrait(b))
        .copied()
        .unwrap_or(ms[ms.len() - 1]);
    move_window_center(hwnd, pw);
    thread::sleep(Duration::from_millis(350));
    let mut d2 = animated_app_daemon("app-vscode-portrait", "180", "code.exe");
    d2.start();
    assert!(
        eventually(12, || tiled_now(&d2, hwnd, Some(pb))),
        "VS Code must tile on the portrait monitor {:?}: tile {:?} frame {:?}",
        rect_of(pb),
        tile_of(&d2, hwnd),
        visible_frame(hwnd)
    );
    d2.stop();
    if window_state(hwnd).is_some() {
        assert!(
            close_window_of_verified_process(hwnd, "code.exe", &proj),
            "VS Code window {hwnd:#x} is not owned by the test's VS Code; it was not closed"
        );
    }
    thread::sleep(Duration::from_millis(600));
    let _ = kill_verified_tree(wpid, "code.exe", &proj);
    let _ = kill_verified_tree(child.id(), "code.exe", &proj);
    let _ = child.kill();
    let _ = child.wait();
    for _ in 0..10 {
        if fs::remove_dir_all(&dir).is_ok() {
            break;
        }
        thread::sleep(Duration::from_millis(300));
    }
}

fn rect_of(r: RECT) -> [i32; 4] {
    [r.left, r.top, r.right, r.bottom]
}

#[test]
#[ignore]
fn intellij_idea_window_tiles_animates_and_survives_hotplug() {
    aware();
    let Some(local) = std::env::var_os("LOCALAPPDATA") else {
        println!("SKIPPED_NO_LOCALAPPDATA");
        return;
    };
    let idea_bin = PathBuf::from(&local).join("Programs/IntelliJ IDEA/bin/idea64.exe");
    if !idea_bin.is_file() {
        println!("SKIPPED_NO_INTELLIJ");
        return;
    }
    let ms = mons();
    if ms.len() < 2 {
        println!("SKIPPED_SINGLE_MONITOR");
        return;
    }
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("planor-live-idea-{pid}"));
    let _ = fs::remove_dir_all(&dir);
    for sub in ["config", "system", "log", "plugins"] {
        fs::create_dir_all(dir.join(sub)).unwrap();
    }
    // Copy the owner's IntelliJ configuration (license, settings) into the scratch config dir so no
    // first-run dialog appears and the owner's real config directory is never written to.
    let mut copied_config = false;
    if let Some(roaming) = std::env::var_os("APPDATA") {
        let jb = PathBuf::from(roaming).join("JetBrains");
        if let Ok(rd) = fs::read_dir(&jb) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with("IntelliJIdea") && e.path().is_dir() {
                    copy_tree(&e.path(), &dir.join("config"));
                    copied_config = true;
                }
            }
        }
    }
    if !copied_config {
        println!(
            "NOTE_IDEA_CONFIG_NOT_FOUND: launching with an empty scratch config (first-run dialogs may appear)"
        );
    }
    let props = dir.join("idea.properties");
    // Java properties treat a backslash as an escape: the paths must use forward slashes.
    let prop_path = |p: PathBuf| p.display().to_string().replace('\\', "/");
    fs::write(
        &props,
        format!(
            "idea.config.path={}\nidea.system.path={}\nidea.log.path={}\nidea.plugins.path={}\nidea.trust.all.projects=true\n",
            prop_path(dir.join("config")),
            prop_path(dir.join("system")),
            prop_path(dir.join("log")),
            prop_path(dir.join("plugins"))
        ),
    )
    .unwrap();
    let folder = format!("planoridea{pid}");
    let proj = dir.join(&folder);
    fs::create_dir_all(&proj).unwrap();
    fs::write(proj.join("README.md"), "# planor scratch\n").unwrap();
    let mut child = Command::new(&idea_bin)
        .env("IDEA_PROPERTIES", &props)
        .arg(&proj)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start IntelliJ IDEA");
    let Some(win) = (0..300).find_map(|_| {
        thread::sleep(Duration::from_millis(300));
        app_window("idea64.exe", "SunAwtFrame", &folder)
    }) else {
        let _ = kill_verified_tree(child.id(), "idea64.exe", &proj);
        let _ = child.kill();
        let _ = fs::remove_dir_all(&dir);
        println!(
            "SKIPPED_IDEA_DID_NOT_OPEN_PROJECT_WINDOW (no SunAwtFrame titled {folder:?} within 90 s)"
        );
        return;
    };
    let hwnd = win.hwnd;
    let wpid = window_process_id(hwnd).unwrap_or(0);
    assert!(
        pid_in_process_tree(wpid, child.id()) && process_runs_identity(wpid, "idea64.exe", &proj),
        "IntelliJ window {hwnd:#x} (pid {wpid}) is not the test's own IntelliJ for {}; it was not touched",
        proj.display()
    );

    move_window_center(hwnd, ms[1].1);
    thread::sleep(Duration::from_millis(400));
    let mut d = animated_app_daemon("app-idea", "180", "idea64.exe");
    d.start();
    assert!(
        eventually(12, || tiled_now(&d, hwnd, Some(ms[1].0))),
        "IntelliJ IDEA must tile on the second monitor {:?}: tile {:?} frame {:?}",
        rect_of(ms[1].0),
        tile_of(&d, hwnd),
        visible_frame(hwnd)
    );

    unsafe { ShowWindow(hwnd as _, SW_MINIMIZE) };
    assert!(
        eventually(4, || is_iconic(hwnd)),
        "IntelliJ minimize did not take effect"
    );
    unsafe { ShowWindow(hwnd as _, SW_RESTORE) };
    assert!(
        eventually(10, || !is_iconic(hwnd)
            && tiled_now(&d, hwnd, Some(ms[1].0))),
        "IntelliJ restore must land on its tile on monitor 1: tile {:?} frame {:?} iconic={}",
        tile_of(&d, hwnd),
        visible_frame(hwnd),
        is_iconic(hwnd)
    );

    {
        let guard = DisplayGuard::internal_only();
        assert!(
            eventually(10, || mons().len() == 1),
            "after /internal: expected 1 monitor, observed {}",
            mons().len()
        );
        let ok = eventually(6, || is_iconic(hwnd) || on_some_monitor(hwnd));
        assert!(
            ok,
            "IntelliJ during the outage of its monitor: expected minimized orphan or reachable; frame {:?} iconic={}",
            visible_frame(hwnd),
            is_iconic(hwnd)
        );
        drop(guard);
        assert!(
            eventually(10, || mons().len() >= 2),
            "after /extend: expected the external monitors back"
        );
        thread::sleep(Duration::from_millis(500));
    }
    assert!(
        eventually(12, || !is_iconic(hwnd)
            && tiled_now(&d, hwnd, Some(ms[1].0))),
        "IntelliJ after hotplug round trip: expected reachable on monitor 1 at its tile: tile {:?} frame {:?} iconic={}",
        tile_of(&d, hwnd),
        visible_frame(hwnd),
        is_iconic(hwnd)
    );

    d.stop();
    thread::sleep(Duration::from_millis(300));
    let (pb, pw) = ms
        .iter()
        .find(|(b, _)| is_portrait(b))
        .copied()
        .unwrap_or(ms[ms.len() - 1]);
    move_window_center(hwnd, pw);
    thread::sleep(Duration::from_millis(400));
    let mut d2 = animated_app_daemon("app-idea-portrait", "180", "idea64.exe");
    d2.start();
    assert!(
        eventually(12, || tiled_now(&d2, hwnd, Some(pb))),
        "IntelliJ IDEA must tile on the portrait monitor {:?}: tile {:?} frame {:?}",
        rect_of(pb),
        tile_of(&d2, hwnd),
        visible_frame(hwnd)
    );
    d2.stop();
    if window_state(hwnd).is_some() {
        assert!(
            close_window_of_verified_process(hwnd, "idea64.exe", &proj),
            "IntelliJ window {hwnd:#x} is not owned by the test's IntelliJ; it was not closed"
        );
    }
    thread::sleep(Duration::from_millis(800));
    let _ = kill_verified_tree(wpid, "idea64.exe", &proj);
    let _ = kill_verified_tree(child.id(), "idea64.exe", &proj);
    let _ = child.kill();
    let _ = child.wait();
    for _ in 0..15 {
        if fs::remove_dir_all(&dir).is_ok() {
            break;
        }
        thread::sleep(Duration::from_millis(400));
    }
}
