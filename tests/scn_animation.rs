#![allow(dead_code, unused_imports)]
include!("common/helpers.rs");

// Window animations Planor draws itself (docs/ANIMATION_DECISIONS.md). Live: real windows, DXGI capture.
// Run with: cargo test --test scn_animation -- --ignored --test-threads=1 --nocapture
// Colour boxes come from `Capture::boxes`: sentinel i has colour SENTINEL_RGB[i % 3], so at most 3 sentinels.

const N: usize = 3;

type Boxes = [BBox; N];

fn bw(b: BBox) -> i32 {
    b.map_or(0, |r| r.2 - r.0)
}

/// A daemon with animations and the replacement switch on.
fn animated_daemon(label: &str) -> Daemon {
    let d = Daemon::new_animated(label);
    let path = d.dir.join("planor/planor.toml");
    let cfg = fs::read_to_string(&path).unwrap();
    assert!(
        cfg.contains("native_replacement = false"),
        "example config key missing"
    );
    // 600 ms instead of 180: the capture loop reads whole frames on the CPU (~25 ms each), and the colour boxes only
    // see a window above ~78% opacity. A slower run samples the same animation more densely; its shape is unchanged.
    let cfg = cfg
        .replace("native_replacement = false", "native_replacement = true")
        .replace("duration_ms = 180", "duration_ms = 600");
    assert!(
        cfg.contains("duration_ms = 600"),
        "example duration key missing"
    );
    fs::write(&path, cfg).unwrap();
    d
}

/// Sample the primary output for `ms` and return every frame's boxes.
fn frames(cap: &Capture, ms: u64) -> Vec<Boxes> {
    let until = Instant::now() + Duration::from_millis(ms);
    let mut out = Vec::new();
    while Instant::now() < until {
        if let Ok((_t, _w, _h, boxes)) = cap.boxes() {
            out.push(boxes);
        }
    }
    out
}

fn primary_rect() -> (i32, i32, i32, i32) {
    let r = unsafe {
        let mut r = RECT::default();
        GetWindowRect(GetDesktopWindow(), &mut r);
        r
    };
    (r.left, r.top, r.right, r.bottom)
}

/// Two settled windows; returns them with the daemon and a capture of the primary output.
fn two_settled(label: &str) -> (Vec<Sentinel>, Daemon, Capture) {
    aware();
    let ws: Vec<Sentinel> = (0..2).map(|i| Sentinel::new(i, 0)).collect();
    let mut d = animated_daemon(label);
    d.start();
    assert!(
        wait_settled(&d, 1, Duration::from_millis(2500)),
        "animation daemon did not settle within 2.5 s"
    );
    thread::sleep(Duration::from_millis(300));
    let cap = Capture::open(0).expect("DXGI primary output duplication");
    (ws, d, cap)
}

#[test]
#[ignore]
fn open_grows_a_snapshot_into_the_slot() {
    let (mut ws, mut d, cap) = two_settled("anim-open");
    // Create the window 100 ms into the sampling so the first frames show the desktop before it.
    let maker = thread::spawn(|| {
        thread::sleep(Duration::from_millis(100));
        Sentinel::new(2, 0)
    });
    let seen = frames(&cap, 800);
    ws.push(maker.join().unwrap());
    let last = seen.last().expect("no frames captured");
    let final_w = bw(last[2]);
    assert!(
        final_w > 100,
        "expected the new window visible when settled, observed width {final_w} (boxes {last:?})"
    );
    let partial = seen
        .iter()
        .filter(|f| {
            let w = bw(f[2]);
            w > final_w / 10 && w < final_w * 95 / 100
        })
        .count();
    assert!(
        partial >= 2,
        "expected at least 2 frames where the new window is partly grown (open animation), observed {partial} of {} frames; widths {:?}",
        seen.len(),
        seen.iter().map(|f| bw(f[2])).collect::<Vec<_>>()
    );
    d.stop();
}

#[test]
#[ignore]
fn close_shrinks_the_snapshot_away() {
    let (mut ws, mut d, cap) = two_settled("anim-close");
    ws.push(Sentinel::new(2, 0));
    thread::sleep(Duration::from_millis(900));
    let settled = frames(&cap, 100);
    let full = bw(settled.last().unwrap()[2]);
    assert!(
        full > 100,
        "precondition: window 2 visible, observed width {full}"
    );
    let w = ws.pop().unwrap();
    drop(w);
    let seen = frames(&cap, 700);
    let partial = seen
        .iter()
        .filter(|f| {
            let w = bw(f[2]);
            w > full / 10 && w < full * 95 / 100
        })
        .count();
    assert!(
        partial >= 2,
        "expected at least 2 frames where the closing window is partly shrunk, observed {partial} of {} frames; widths {:?}",
        seen.len(),
        seen.iter().map(|f| bw(f[2])).collect::<Vec<_>>()
    );
    assert_eq!(
        bw(seen.last().unwrap()[2]),
        0,
        "expected the closed window gone when settled"
    );
    d.stop();
}
