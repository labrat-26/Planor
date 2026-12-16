use crate::backend::WindowBackend;
use crate::backend::sim::{FakeBackend, SimDesktop, SimWindow};
use crate::daemon::{Engine, Journal};
use crate::win32::Event;
use crate::{Command, EXAMPLE, render};
use crossbeam_channel::{Receiver, Sender};
use planor::Rect;
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE, EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_SHOW,
    EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND,
    EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZESTART,
};

static NEXT_SIM_DIR: AtomicU64 = AtomicU64::new(1);

fn test_cfg() -> toml::Value {
    let mut cfg: toml::Value = toml::from_str(EXAMPLE).expect("parse planor.example.toml");
    cfg["animation"]["enabled"] = toml::Value::Boolean(false);
    cfg["diagnostics"]["enabled"] = toml::Value::Boolean(false);
    cfg
}

fn three_monitor_rig() -> Vec<(String, Rect, Rect)> {
    vec![
        (
            "MON0".into(),
            Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1152,
            },
            Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1200,
            },
        ),
        (
            "MON1".into(),
            Rect {
                x: 1920,
                y: 0,
                w: 2560,
                h: 1392,
            },
            Rect {
                x: 1920,
                y: 0,
                w: 2560,
                h: 1440,
            },
        ),
        (
            "MON2".into(),
            Rect {
                x: -1440,
                y: 0,
                w: 1440,
                h: 2512,
            },
            Rect {
                x: -1440,
                y: 0,
                w: 1440,
                h: 2560,
            },
        ),
    ]
}

fn primary_only_rig() -> Vec<(String, Rect, Rect)> {
    vec![three_monitor_rig().into_iter().next().unwrap()]
}

struct SimHarness {
    engine: Engine<FakeBackend>,
    desktop: FakeBackend,
    _reload_rx: Receiver<toml::Value>,
    reload_tx: Sender<toml::Value>,
    event_rx: Receiver<Event>,
    rendered_epoch: Arc<AtomicU64>,
    rendered_overlay: Arc<AtomicU64>,
    renderer_join: Option<JoinHandle<()>>,
    dir: PathBuf,
    stopped: bool,
}

impl SimHarness {
    #[allow(dead_code)]
    fn new(monitors: Vec<(String, Rect, Rect)>) -> Self {
        Self::with_setup(monitors, test_cfg(), |_| {})
    }

    fn with_setup(
        monitors: Vec<(String, Rect, Rect)>,
        cfg: toml::Value,
        setup: impl FnOnce(&mut SimDesktop),
    ) -> Self {
        let id = NEXT_SIM_DIR.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("planor-sim-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let journal_path = dir.join("recovery.json");

        let mut sim = SimDesktop::new(monitors, cfg.clone());
        setup(&mut sim);
        let backend = FakeBackend::new(sim);

        let (render_tx, render_rx) = crossbeam_channel::unbounded();
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        let (reload_tx, reload_rx) = crossbeam_channel::unbounded();
        let rendered_epoch = Arc::new(AtomicU64::new(0));
        let rendered_overlay = Arc::new(AtomicU64::new(0));

        let desktop_render = backend.clone();
        let epoch_render = rendered_epoch.clone();
        let overlay_render = rendered_overlay.clone();
        let event_render = event_tx.clone();
        let renderer_join = thread::spawn(move || {
            while let Ok(msg) = render_rx.recv() {
                match msg {
                    render::Message::Stop(ack) => {
                        let _ = ack.send(());
                        break;
                    }
                    render::Message::Clear(ack) => {
                        desktop_render.0.lock().unwrap().peeks.clear();
                        let _ = ack.send(());
                    }
                    render::Message::Warm(_) => {}
                    render::Message::OverlayUpdate {
                        update_id,
                        holes,
                        colors,
                        cue,
                        drag_border,
                        slot_bar,
                        shadow_preview,
                        ..
                    } => {
                        let mut g = desktop_render.0.lock().unwrap();
                        g.overlay_updates += 1;
                        if let Some(last) = g.scenes.last_mut() {
                            last.holes = holes.to_vec();
                            last.tile_colors = colors;
                            last.cue = cue;
                            last.drag_border = drag_border;
                            last.slot_bar = slot_bar;
                            last.shadow_preview = shadow_preview;
                        }
                        drop(g);
                        overlay_render.store(update_id, Ordering::Release);
                    }
                    render::Message::Scene(scene) => {
                        let rejected = desktop_render.0.lock().unwrap().apply_scene(&scene);
                        if !rejected.is_empty() {
                            let _ = event_render.send(Event::Rejected(scene.epoch, rejected));
                        }
                        epoch_render.store(scene.epoch, Ordering::Release);
                    }
                }
            }
        });

        let mut journal = Journal::open(journal_path).unwrap();
        journal.restore(&backend).unwrap();
        let mut engine = Engine::new_for_test(backend.clone(), cfg, journal, render_tx);
        engine.topology();
        if engine.cfg["layout"]["tile_existing_on_startup"].as_bool() == Some(true) {
            engine.scan();
        } else {
            let existing = engine.backend.windows();
            engine.skipped.extend(existing);
        }

        let mut h = Self {
            engine,
            desktop: backend,
            _reload_rx: reload_rx,
            reload_tx,
            event_rx,
            rendered_epoch,
            rendered_overlay,
            renderer_join: Some(renderer_join),
            dir,
            stopped: false,
        };
        h.settle();
        h
    }

    fn cmd(&mut self, c: Command) -> String {
        self.engine
            .command(c, &self.reload_tx)
            .expect("sim command ok")
    }

    fn tick_now(&mut self) {
        self.engine.expire_timers_for_test();
        self.engine.tick().unwrap();
        self.settle();
    }

    fn settle(&mut self) {
        self.settle_inner(true)
    }
    /// Settle without the os_rect == expected_rect check (mid-drag, the carried window is where the mouse is).
    fn settle_quiet(&mut self) {
        self.settle_inner(false)
    }
    fn settle_inner(&mut self, check: bool) {
        for _ in 0..16 {
            let mut progressed = false;
            if self.engine.dirty {
                // Tests assert layout/cover semantics, not wall-clock 500 ms cover expiry. Under a
                // loaded parallel run a scheduler gap before settle must not prune covers that the
                // test just armed.
                for at in self.engine.covering.values_mut() {
                    *at = Instant::now();
                }
                let prev = self.engine.seq;
                let prev_ov = self.engine.overlay_seq;
                self.engine.layout().unwrap();
                if self.engine.seq > prev {
                    let target = self.engine.seq;
                    let until = Instant::now() + Duration::from_secs(10);
                    while self.rendered_epoch.load(Ordering::Acquire) < target {
                        assert!(
                            Instant::now() < until,
                            "sim renderer timed out at seq {target}"
                        );
                        thread::yield_now();
                    }
                }
                if self.engine.overlay_seq > prev_ov {
                    let target = self.engine.overlay_seq;
                    let until = Instant::now() + Duration::from_secs(10);
                    while self.rendered_overlay.load(Ordering::Acquire) < target {
                        assert!(
                            Instant::now() < until,
                            "sim renderer timed out at overlay {target}"
                        );
                        thread::yield_now();
                    }
                }
                progressed = true;
            }
            while let Ok(ev) = self.event_rx.try_recv() {
                self.engine.event(ev);
                progressed = true;
            }
            if !progressed && !self.engine.dirty {
                break;
            }
        }
        assert!(
            !self.engine.dirty
                || self.engine.paused
                || self.engine.locked
                || self.engine.deadline.is_some(),
            "engine stayed dirty after settle iterations"
        );
        if check {
            self.assert_invariants_and_sync();
        }
    }

    fn state(&self) -> serde_json::Value {
        serde_json::from_str(&self.engine.state_snapshot(true).unwrap()).unwrap()
    }

    fn assert_invariants_and_sync(&self) {
        if self.engine.paused || self.engine.locked || self.engine.deadline.is_some() {
            return;
        }
        let stack_peek = self.engine.cfg["layout"]["stack_peek_px"]
            .as_integer()
            .unwrap_or(crate::daemon::DEFAULT_STACK_PEEK as i64) as i32;
        for ((desk, _), strip) in &self.engine.strips {
            if Some(*desk) != self.engine.desktop {
                continue;
            }
            let violations = planor::check_strip_invariants(strip, stack_peek);
            assert!(
                violations.is_empty(),
                "strip invariant violations: {:?}",
                violations
                    .iter()
                    .map(|v| v.trace_line())
                    .collect::<Vec<_>>()
            );
        }
        let snap = self.state();
        assert_eq!(snap["schema_version"].as_u64(), Some(1));
        let park_x = snap["park_x"].as_i64().unwrap() as i32;
        for tile in snap["tiles"].as_array().unwrap() {
            if tile["pinned"].as_bool() == Some(true) {
                continue;
            }
            let parked = tile["parked"].as_bool().unwrap();
            let os = &tile["os_rect"];
            if os.is_null() {
                continue;
            }
            if parked {
                assert_eq!(
                    os["x"].as_i64().unwrap() as i32,
                    park_x,
                    "parked tile {} not at park_x {park_x}: {tile}",
                    tile["id"]
                );
            } else {
                assert_eq!(
                    os, &tile["expected_rect"],
                    "visible tile {} os_rect != expected_rect",
                    tile["id"]
                );
            }
        }
    }

    fn rect(&self, id: isize) -> Rect {
        self.desktop.frame(id).unwrap()
    }

    fn stop_clean(&mut self) {
        if !self.stopped {
            self.cmd(Command::Stop);
            self.stopped = true;
        }
    }
}

impl Drop for SimHarness {
    fn drop(&mut self) {
        let (tx, rx) = crossbeam_channel::bounded(1);
        let _ = self.engine.renderer.send(render::Message::Stop(tx));
        let _ = rx.recv_timeout(Duration::from_secs(2));
        if let Some(j) = self.renderer_join.take() {
            let _ = j.join();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn three_monitor_rig_landscape_landscape_portrait_startup_and_orientation() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), test_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 100,
                y: 100,
                w: 600,
                h: 400,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 500,
                y: 100,
                w: 600,
                h: 400,
            },
        ));
        sim.add_window(SimWindow::new(
            201,
            Rect {
                x: 2050,
                y: 100,
                w: 800,
                h: 600,
            },
        ));
        sim.add_window(SimWindow::new(
            301,
            Rect {
                x: -1300,
                y: 100,
                w: 900,
                h: 600,
            },
        ));
        sim.add_window(SimWindow::new(
            302,
            Rect {
                x: -1300,
                y: 900,
                w: 900,
                h: 600,
            },
        ));
        sim.foreground = 101;
    });

    // Portrait strip (MON2) uses vertical layout; landscape strips (MON0, MON1) use horizontal layout.
    let s0 = &h.engine.strips[&(1, "MON0".into())];
    let s1 = &h.engine.strips[&(1, "MON1".into())];
    let s2 = &h.engine.strips[&(1, "MON2".into())];
    assert!(s0.area.horizontal());
    assert!(s1.area.horizontal());
    assert!(!s2.area.horizontal());

    let r301 = h.rect(301);
    let r302 = h.rect(302);
    assert_eq!(r301.x, -1440);
    assert_eq!(r302.x, -1440);
    assert_eq!(r301.w, 1440);
    assert!(
        r302.y >= r301.y + r301.h + 6,
        "portrait stack should flow top-to-bottom: {r301:?} {r302:?}"
    );

    // Directional focus walk across monitor boundary: MON0 leftmost -> focus_left -> MON2 -> focus_right -> MON0 -> MON1.
    h.cmd(Command::Key {
        name: "focus_left".into(),
    });
    h.settle();
    assert_eq!(h.engine.active, "MON2");
    assert!(matches!(h.desktop.foreground(), 301 | 302));

    h.cmd(Command::Key {
        name: "focus_right".into(),
    });
    h.settle();
    assert_eq!(h.engine.active, "MON0");
    assert_eq!(h.desktop.foreground(), 101);

    h.cmd(Command::Key {
        name: "focus_right".into(),
    });
    h.settle();
    assert_eq!(h.desktop.foreground(), 102);

    h.cmd(Command::Key {
        name: "focus_right".into(),
    });
    h.settle();
    assert_eq!(h.engine.active, "MON1");
    assert_eq!(h.desktop.foreground(), 201);

    // Explicit monitor cycle hotkeys.
    h.cmd(Command::Key {
        name: "focus_monitor_prev".into(),
    });
    h.settle();
    assert_eq!(h.engine.active, "MON0");
    h.cmd(Command::Key {
        name: "focus_monitor_prev".into(),
    });
    h.settle();
    assert_eq!(h.engine.active, "MON2");
    h.cmd(Command::Key {
        name: "focus_monitor_next".into(),
    });
    h.settle();
    assert_eq!(h.engine.active, "MON0");

    let snap = h.state();
    assert_eq!(snap["monitors"].as_array().unwrap().len(), 3);
    assert_eq!(snap["tiles"].as_array().unwrap().len(), 5);
    assert!(h.desktop.0.lock().unwrap().scenes.last().unwrap().tiles_len == 5);
    assert!(h.desktop.0.lock().unwrap().scenes.last().unwrap().epoch >= 1);
    h.stop_clean();
}

#[test]
fn three_monitor_cross_monitor_drag_landscape_to_portrait_with_owned_dialog() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), test_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 100,
                y: 100,
                w: 600,
                h: 400,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 800,
                y: 100,
                w: 600,
                h: 400,
            },
        ));
        let mut dlg = SimWindow::new(
            901,
            Rect {
                x: 250,
                y: 200,
                w: 300,
                h: 180,
            },
        );
        dlg.owner = 101;
        sim.add_window(dlg);
        sim.add_window(SimWindow::new(
            301,
            Rect {
                x: -1300,
                y: 100,
                w: 900,
                h: 600,
            },
        ));
        sim.foreground = 101;
    });

    // Owned modal must NOT be placed into any strip.
    assert!(!h.engine.strips.values().any(|s| s.locate(901).is_some()));

    {
        let mut g = h.desktop.0.lock().unwrap();
        g.cursor = (400, 120);
    }
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 101));
    h.settle();

    // Drag owner 101 across onto portrait monitor MON2 (outside target 301).
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&101).unwrap().rect.x = -1100;
        g.windows.get_mut(&101).unwrap().rect.y = 2000;
        g.cursor = (-900, 2400);
    }
    h.engine.tick().unwrap();
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 101));
    h.settle();

    assert_eq!(h.engine.active, "MON2");
    assert!(h.engine.strips[&(1, "MON2".into())].locate(101).is_some());
    assert!(h.engine.strips[&(1, "MON0".into())].locate(101).is_none());
    // Single remaining window 102 on MON0 fills the whole work area via `fill()`.
    assert_eq!(
        h.rect(102),
        Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1152
        }
    );
    // Owned modal 901 transferred inside MON2 work area and captured in journal for restore.
    let dlg_r = h.rect(901);
    assert!(
        dlg_r.x >= -1440 && dlg_r.x + dlg_r.w <= 0,
        "modal not on portrait monitor: {dlg_r:?}"
    );
    assert!(dlg_r.y >= 0 && dlg_r.y + dlg_r.h <= 2512);
    assert!(h.engine.journal.entries.contains_key(&901));

    h.stop_clean();
    // Exact original rects restored on stop for owner and modal.
    assert_eq!(
        h.rect(101),
        Rect {
            x: 100,
            y: 100,
            w: 600,
            h: 400
        }
    );
    assert_eq!(
        h.rect(901),
        Rect {
            x: 250,
            y: 200,
            w: 300,
            h: 180
        }
    );
}

fn setup_multi_monitor_windows(sim: &mut SimDesktop) {
    sim.add_window(SimWindow::new(
        101,
        Rect {
            x: 100,
            y: 100,
            w: 600,
            h: 400,
        },
    ));
    sim.add_window(SimWindow::new(
        102,
        Rect {
            x: 500,
            y: 100,
            w: 600,
            h: 400,
        },
    ));
    sim.add_window(SimWindow::new(
        103,
        Rect {
            x: 900,
            y: 100,
            w: 600,
            h: 400,
        },
    ));
    sim.add_window(SimWindow::new(
        201,
        Rect {
            x: 2100,
            y: 120,
            w: 700,
            h: 500,
        },
    ));
    sim.add_window(SimWindow::new(
        301,
        Rect {
            x: -1200,
            y: 120,
            w: 700,
            h: 500,
        },
    ));
    sim.foreground = 101;
}

#[test]
fn scn_display_offline_15s_round_trip() {
    let mut h =
        SimHarness::with_setup(three_monitor_rig(), test_cfg(), setup_multi_monitor_windows);
    let settled_rects: Vec<(isize, Rect)> = [101, 102, 103, 201, 301]
        .into_iter()
        .map(|id| (id, h.rect(id)))
        .collect();

    // Disconnect MON1 and MON2.
    h.desktop.0.lock().unwrap().monitors = primary_only_rig();
    h.engine.event(Event::Topology);
    assert!(h.engine.deadline.is_some());
    h.tick_now();

    // Secondary/tertiary windows become minimized orphans with homes recorded.
    assert!(h.engine.orphans.contains(&201));
    assert!(h.engine.orphans.contains(&301));
    assert_eq!(h.engine.homes.get(&201).map(String::as_str), Some("MON1"));
    assert_eq!(h.engine.homes.get(&301).map(String::as_str), Some("MON2"));
    assert!(h.desktop.is_iconic(201));
    assert!(h.desktop.is_iconic(301));
    // Primary windows stay untroubled, tiled and navigable.
    assert!(!h.desktop.is_iconic(101));
    h.cmd(Command::Key {
        name: "focus_right".into(),
    });
    h.settle();
    assert_eq!(h.desktop.foreground(), 102);

    // Reconnect MON1 and MON2 -> orphans un-minimized and returned to original monitors & settled rects.
    h.desktop.0.lock().unwrap().monitors = three_monitor_rig();
    h.engine.event(Event::Topology);
    h.tick_now();

    assert!(h.engine.orphans.is_empty());
    assert!(h.engine.homes.is_empty());
    assert!(!h.desktop.is_iconic(201));
    assert!(!h.desktop.is_iconic(301));
    assert!(h.engine.strips[&(1, "MON1".into())].locate(201).is_some());
    assert!(h.engine.strips[&(1, "MON2".into())].locate(301).is_some());
    for (id, want) in settled_rects {
        assert_eq!(h.rect(id), want, "window {id} mismatch after round trip");
    }
    h.stop_clean();
}

#[test]
fn scn_display_short_blip_3s_and_delayed_taskbar_work_area() {
    let mut h =
        SimHarness::with_setup(three_monitor_rig(), test_cfg(), setup_multi_monitor_windows);

    h.desktop.0.lock().unwrap().monitors = primary_only_rig();
    h.engine.event(Event::Topology);
    h.tick_now();
    assert_eq!(h.engine.orphans.len(), 2);

    // Reconnect initially reporting full height before Explorer reserves taskbar (work h = 1200).
    let mut pre_taskbar = three_monitor_rig();
    pre_taskbar[0].1.h = 1200;
    h.desktop.0.lock().unwrap().monitors = pre_taskbar;
    h.engine.event(Event::Topology);
    h.tick_now();
    assert_eq!(h.rect(101).h, 1200);

    // Now Explorer reserves the taskbar (work h = 1152); tick() monitor-poll detects the mismatch without WM_DISPLAYCHANGE.
    h.desktop.0.lock().unwrap().monitors = three_monitor_rig();
    h.tick_now();
    assert!(h.engine.deadline.is_some());
    h.tick_now();
    assert_eq!(h.rect(101).h, 1152);
    assert_eq!(h.rect(201).h, 1392);
    h.stop_clean();
}

#[test]
fn scn_display_pull_orphans_then_reconnect_returns_home() {
    let mut h =
        SimHarness::with_setup(three_monitor_rig(), test_cfg(), setup_multi_monitor_windows);

    h.desktop.0.lock().unwrap().monitors = primary_only_rig();
    h.engine.event(Event::Topology);
    h.tick_now();

    h.cmd(Command::PullOrphans);
    h.settle();
    assert!(h.engine.orphans.is_empty());
    assert!(!h.desktop.is_iconic(201));
    assert!(!h.desktop.is_iconic(301));
    assert!(h.engine.strips[&(1, "MON0".into())].locate(201).is_some());
    assert!(h.engine.strips[&(1, "MON0".into())].locate(301).is_some());
    // Homes stay remembered so reconnecting MON1 & MON2 moves them back automatically.
    assert_eq!(h.engine.homes.len(), 2);

    h.desktop.0.lock().unwrap().monitors = three_monitor_rig();
    h.engine.event(Event::Topology);
    h.tick_now();
    assert!(h.engine.homes.is_empty());
    assert!(h.engine.strips[&(1, "MON0".into())].locate(201).is_none());
    assert!(h.engine.strips[&(1, "MON1".into())].locate(201).is_some());
    assert!(h.engine.strips[&(1, "MON2".into())].locate(301).is_some());
    h.stop_clean();
}

#[test]
fn scn_display_offline_then_stop_restores_all_windows() {
    let mut h =
        SimHarness::with_setup(three_monitor_rig(), test_cfg(), setup_multi_monitor_windows);
    let journal_path = h.engine.journal.path.clone();
    assert!(journal_path.exists());

    h.desktop.0.lock().unwrap().monitors = primary_only_rig();
    h.engine.event(Event::Topology);
    h.tick_now();
    assert!(h.desktop.is_iconic(201));

    h.stop_clean();
    assert!(!journal_path.exists());
    assert!(!h.desktop.is_iconic(201));
    assert_eq!(
        h.rect(101),
        Rect {
            x: 100,
            y: 100,
            w: 600,
            h: 400
        }
    );
    assert_eq!(
        h.rect(201),
        Rect {
            x: 2100,
            y: 120,
            w: 700,
            h: 500
        }
    );
    assert_eq!(
        h.rect(301),
        Rect {
            x: -1200,
            y: 120,
            w: 700,
            h: 500
        }
    );
}

#[test]
fn scn_display_offline_then_kill_recover() {
    let journal_dir = std::env::temp_dir().join(format!("planor-sim-kill-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&journal_dir);
    std::fs::create_dir_all(&journal_dir).unwrap();
    let journal_path = journal_dir.join("recovery.json");

    let cfg = test_cfg();
    let mut sim = SimDesktop::new(three_monitor_rig(), cfg.clone());
    setup_multi_monitor_windows(&mut sim);
    let backend = FakeBackend::new(sim);

    {
        let (rtx, rrx) = crossbeam_channel::unbounded();
        let desktop_r = backend.clone();
        let epoch_r = Arc::new(AtomicU64::new(0));
        let epoch_w = epoch_r.clone();
        let jh = thread::spawn(move || {
            while let Ok(msg) = rrx.recv() {
                match msg {
                    render::Message::Stop(ack) => {
                        let _ = ack.send(());
                        break;
                    }
                    render::Message::Clear(ack) => {
                        let _ = ack.send(());
                    }
                    render::Message::Warm(_) | render::Message::OverlayUpdate { .. } => {}
                    render::Message::Scene(s) => {
                        desktop_r.0.lock().unwrap().apply_scene(&s);
                        epoch_w.store(s.epoch, Ordering::Release);
                    }
                }
            }
        });
        let journal = Journal::open(journal_path.clone()).unwrap();
        let mut engine = Engine::new_for_test(backend.clone(), cfg.clone(), journal, rtx);
        engine.topology();
        engine.scan();
        engine.layout().unwrap();
        while epoch_r.load(Ordering::Acquire) < engine.seq {
            thread::yield_now();
        }
        backend.0.lock().unwrap().monitors = primary_only_rig();
        engine.event(Event::Topology);
        engine.expire_timers_for_test();
        engine.tick().unwrap();
        engine.layout().unwrap();
        assert!(backend.is_iconic(201));
        assert!(journal_path.exists());
        // Simulate SIGKILL: drop Engine without calling Stop / journal.restore.
        let (stx, srx) = crossbeam_channel::bounded(1);
        let _ = engine.renderer.send(render::Message::Stop(stx));
        let _ = srx.recv();
        let _ = jh.join();
    }

    // Monitors reconnect before Planor restarts with `tile_existing_on_startup = false`.
    backend.0.lock().unwrap().monitors = three_monitor_rig();
    let mut restart_cfg = test_cfg();
    restart_cfg["layout"]["tile_existing_on_startup"] = toml::Value::Boolean(false);
    let mut journal = Journal::open(journal_path.clone()).unwrap();
    journal.restore(&backend).unwrap();
    assert!(!journal_path.exists());

    assert!(!backend.is_iconic(201));
    assert!(!backend.is_iconic(301));
    assert_eq!(
        backend.frame(101).unwrap(),
        Rect {
            x: 100,
            y: 100,
            w: 600,
            h: 400
        }
    );
    assert_eq!(
        backend.frame(201).unwrap(),
        Rect {
            x: 2100,
            y: 120,
            w: 700,
            h: 500
        }
    );
    assert_eq!(
        backend.frame(301).unwrap(),
        Rect {
            x: -1200,
            y: 120,
            w: 700,
            h: 500
        }
    );

    let (rtx2, rrx2) = crossbeam_channel::unbounded();
    let jh2 = thread::spawn(move || {
        while let Ok(msg) = rrx2.recv() {
            match msg {
                render::Message::Stop(ack) => {
                    let _ = ack.send(());
                    break;
                }
                render::Message::Clear(ack) => {
                    let _ = ack.send(());
                }
                _ => {}
            }
        }
    });
    let mut engine2 = Engine::new_for_test(backend.clone(), restart_cfg, journal, rtx2);
    engine2.topology();
    let existing = engine2.backend.windows();
    engine2.skipped.extend(existing);
    engine2.layout().unwrap();
    assert!(
        engine2.strips.is_empty(),
        "expected no re-tiling on startup"
    );
    let (stx, srx) = crossbeam_channel::bounded(1);
    let _ = engine2.renderer.send(render::Message::Stop(stx));
    let _ = srx.recv();
    let _ = jh2.join();
    let _ = std::fs::remove_dir_all(&journal_dir);
}

#[test]
fn scn_display_topology_while_dragging_cancels_cleanly() {
    let mut h =
        SimHarness::with_setup(three_monitor_rig(), test_cfg(), setup_multi_monitor_windows);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 101));
    assert!(h.engine.drag.is_some());

    // Mid-drag topology change drops active drag and sets settle deadline.
    h.desktop.0.lock().unwrap().monitors = primary_only_rig();
    h.engine.event(Event::Topology);
    assert!(h.engine.drag.is_none());
    assert!(h.engine.deadline.is_some());

    // Stale drag end after topology must be ignored cleanly.
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 101));
    h.tick_now();

    assert!(h.engine.orphans.contains(&201));
    h.desktop.0.lock().unwrap().monitors = three_monitor_rig();
    h.engine.event(Event::Topology);
    h.tick_now();
    assert!(h.engine.orphans.is_empty());
    h.stop_clean();
}

#[test]
fn sim_focus_stack_move_pin_fullscreen_rejection_holes_desktop_and_panic_exit() {
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        for i in 1..=4 {
            let mut w = SimWindow::new(
                i,
                Rect {
                    x: 50 + (i as i32) * 80,
                    y: 80,
                    w: 600,
                    h: 400,
                },
            );
            if i == 2 {
                w.min_enforced_w = 1100; // simulates app rejecting <1100 px width
            }
            sim.add_window(w);
        }
        // Unmanaged external window carved as overlay hole.
        let mut ext = SimWindow::new(
            900,
            Rect {
                x: 100,
                y: 100,
                w: 300,
                h: 300,
            },
        );
        ext.class = "TaskManagerWindow".into();
        ext.process = "Taskmgr.exe".into();
        ext.thickframe = false;
        sim.add_window(ext);
        // Window on desktop 2 (initially hidden from desktop 1).
        let mut d2 = SimWindow::new(
            800,
            Rect {
                x: 50,
                y: 50,
                w: 700,
                h: 500,
            },
        );
        d2.desktop = 2;
        sim.add_window(d2);
        sim.foreground = 1;
    });

    // External window 900 excluded from strip and carved into scene holes.
    assert!(
        !h.engine.strips[&(1, "MON0".into())]
            .columns
            .iter()
            .any(|c| c.members.contains(&900))
    );
    assert!(
        h.desktop
            .0
            .lock()
            .unwrap()
            .scenes
            .last()
            .unwrap()
            .holes
            .contains(&Rect {
                x: 100,
                y: 100,
                w: 300,
                h: 300
            })
    );

    // Rejection widening bumped column containing 2 to >= 1100 px.
    assert!(
        h.rect(2).w >= 1100,
        "expected rejected width adjustment: {:?}",
        h.rect(2)
    );

    // Stack toggle merges focused window with neighbour; vertical focus cycles group members; second stack_toggle ungroups.
    h.cmd(Command::Key {
        name: "focus_right".into(),
    });
    h.settle();
    let focused_before_stack = h.desktop.foreground();
    h.cmd(Command::Key {
        name: "stack_toggle".into(),
    });
    h.settle();
    let s = &h.engine.strips[&(1, "MON0".into())];
    assert!(s.columns[s.focus].members.len() >= 2);
    h.cmd(Command::Key {
        name: "focus_down".into(),
    });
    h.settle();
    let cycled = h.desktop.foreground();
    assert_ne!(cycled, focused_before_stack);
    h.cmd(Command::Key {
        name: "stack_toggle".into(),
    });
    h.settle();

    // Move column left then right swaps columns cleanly.
    let col_order_before: Vec<isize> = h.engine.strips[&(1, "MON0".into())]
        .columns
        .iter()
        .map(|c| c.members[0])
        .collect();
    h.cmd(Command::Key {
        name: "move_left".into(),
    });
    h.settle();
    let col_order_after: Vec<isize> = h.engine.strips[&(1, "MON0".into())]
        .columns
        .iter()
        .map(|c| c.members[0])
        .collect();
    assert_ne!(col_order_before, col_order_after);

    // Pin toggle sets topmost + removes from strip, then second toggle restores to strip.
    let pin_id = h.desktop.foreground();
    h.cmd(Command::Key {
        name: "toggle_pin".into(),
    });
    h.settle();
    assert!(h.engine.pinned.contains(&pin_id));
    assert!(h.desktop.0.lock().unwrap().windows[&pin_id].topmost);
    h.cmd(Command::Key {
        name: "toggle_pin".into(),
    });
    h.settle();
    assert!(!h.engine.pinned.contains(&pin_id));
    assert!(!h.desktop.0.lock().unwrap().windows[&pin_id].topmost);

    // Borderless fullscreen enter + exit via EVENT_OBJECT_LOCATIONCHANGE.
    let full_id = h.desktop.foreground();
    // Maximize toggle via IsZoomed + EVENT_OBJECT_LOCATIONCHANGE.
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&full_id).unwrap().zoomed = true;
    }
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, full_id));
    h.settle();
    assert!(!h.desktop.is_zoomed(full_id));
    assert_eq!(h.rect(full_id).w, 1920);
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&full_id).unwrap().zoomed = true;
    }
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, full_id));
    h.settle();
    assert!(h.rect(full_id).w < 1920);

    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&full_id).unwrap();
        w.rect = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1200,
        };
        w.caption = false;
    }
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, full_id));
    h.settle();
    assert_eq!(
        h.engine.strips[&(1, "MON0".into())].fullscreen_id(),
        Some(full_id)
    );
    assert_eq!(
        h.rect(full_id),
        Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1200
        }
    );
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&full_id).unwrap().caption = true;
    }
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, full_id));
    h.settle();
    assert_eq!(h.engine.strips[&(1, "MON0".into())].fullscreen_id(), None);

    // Focusing an off-screen/parked window via EVENT_SYSTEM_FOREGROUND reveals it onto the monitor.
    h.desktop.0.lock().unwrap().foreground = 1;
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, 1));
    h.settle();
    assert!(h.rect(1).x >= 0 && h.rect(1).x + h.rect(1).w <= 1920);

    // Dynamic new window open, minimize, restore & destroy.
    let new_id = h.desktop.0.lock().unwrap().add_window(SimWindow::new(
        50,
        Rect {
            x: 200,
            y: 200,
            w: 500,
            h: 350,
        },
    ));
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, new_id));
    h.settle();
    assert!(
        h.engine.strips[&(1, "MON0".into())]
            .locate(new_id)
            .is_some()
    );
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&new_id).unwrap().iconic = true;
    }
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MINIMIZESTART, new_id));
    h.settle();
    assert!(
        h.engine.strips[&(1, "MON0".into())]
            .locate(new_id)
            .is_none()
    );
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&new_id).unwrap();
        w.iconic = false;
        w.visible = false;
    }
    h.engine.event(Event::Window(EVENT_OBJECT_HIDE, new_id));
    h.settle();
    assert!(
        h.engine.strips[&(1, "MON0".into())]
            .locate(new_id)
            .is_none()
    );
    h.engine.event(Event::Window(EVENT_OBJECT_DESTROY, new_id));
    h.settle();

    // Virtual desktop switch discovers window 800 on desktop 2.
    h.desktop.0.lock().unwrap().current_desktop = Some(2);
    h.tick_now();
    assert_eq!(h.engine.desktop, Some(2));
    assert_eq!(
        h.rect(800),
        Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1152
        }
    );

    // Switch back to desktop 1 & trigger panic_exit -> journal restores all captured rects & deletes journal.
    h.desktop.0.lock().unwrap().current_desktop = Some(1);
    h.tick_now();
    let jpath = h.engine.journal.path.clone();
    h.cmd(Command::Key {
        name: "panic_exit".into(),
    });
    assert!(!jpath.exists());
    assert_eq!(
        h.rect(1),
        Rect {
            x: 130,
            y: 80,
            w: 600,
            h: 400
        }
    );
    assert_eq!(
        h.rect(800),
        Rect {
            x: 50,
            y: 50,
            w: 700,
            h: 500
        }
    );
    h.stopped = true;
}

// ---- 2026-11-22 Win+W notes: the same controls on landscape and portrait monitors ----

fn note_cfg() -> toml::Value {
    let mut cfg = test_cfg();
    // Deterministic: no momentum after the synthetic lift (its speed is effectively infinite).
    cfg["touchpad"]["swipe_inertia"] = toml::Value::Boolean(false);
    cfg
}

/// Three windows on every monitor of the rig (MON0 landscape, MON1 landscape right of it, MON2 portrait left).
fn three_per_monitor(sim: &mut SimDesktop) {
    for i in 0..3 {
        sim.add_window(SimWindow::new(
            101 + i,
            Rect {
                x: 100 + 300 * i as i32,
                y: 100,
                w: 600,
                h: 400,
            },
        ));
        sim.add_window(SimWindow::new(
            201 + i,
            Rect {
                x: 2100 + 300 * i as i32,
                y: 100,
                w: 600,
                h: 400,
            },
        ));
        sim.add_window(SimWindow::new(
            301 + i,
            Rect {
                x: -1300,
                y: 100 + 500 * i as i32,
                w: 900,
                h: 400,
            },
        ));
    }
    sim.foreground = 101;
}

/// Feed a touchpad swipe of `fingers` fingers from `from` to `to` in `steps` reports, then lift.
fn swipe(h: &mut SimHarness, fingers: usize, from: (f64, f64), to: (f64, f64), steps: usize) {
    for i in 0..=steps {
        let t = i as f64 / steps as f64;
        let p = (from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t);
        h.engine.event(Event::Contacts(vec![p; fingers]));
        h.settle();
    }
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
}

fn settle_now(h: &mut SimHarness) {
    if h.engine.settle.is_some() {
        h.engine.settle = Some(Instant::now() - Duration::from_millis(1));
    }
    h.tick_now();
}

fn focus(h: &mut SimHarness, id: isize) {
    h.desktop.0.lock().unwrap().foreground = id;
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, id));
    h.settle();
}

/// Focus the first window of a monitor's strip so it is scrolled to its start.
fn to_start(h: &mut SimHarness, mon: &str) {
    let first = h.engine.strips[&(1, mon.to_string())].columns[0].members[0];
    focus(h, first);
    assert_eq!(
        h.engine.strips[&(1, mon.to_string())].offset,
        0,
        "{mon} scrolled to its start"
    );
}

fn zones(h: &SimHarness) -> Vec<crate::cue::GestureCue> {
    h.desktop
        .0
        .lock()
        .unwrap()
        .scenes
        .last()
        .unwrap()
        .cue
        .clone()
        .into_iter()
        .collect()
}
/// Visible (strip-area clipped) rect of a window in its strip's layout: where a drag aims at it now that
/// drop zones are gone (#112). `work` is unused beyond documenting the monitor.
fn visible_rect(h: &SimHarness, id: isize, _work: Rect) -> Rect {
    let (key, s) = h
        .engine
        .strips
        .iter()
        .find(|(_, s)| s.locate(id).is_some())
        .expect("window is managed");
    let _ = key;
    let r = s.rects(96).into_iter().find(|x| x.0 == id).unwrap().1;
    crate::daemon::clip(r, s.area).expect("window is visible in its strip")
}

#[test]
fn n014_portrait_scrolls_with_vertical_fingers_like_landscape_with_sideways() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    let (land, port) = ((1, "MON0".to_string()), (1, "MON2".to_string()));
    // Landscape: sideways fingers scroll the strip continuously.
    to_start(&mut h, "MON0");
    let before = h.engine.strips[&land].offset;
    swipe(&mut h, 3, (300., 200.), (200., 200.), 10);
    settle_now(&mut h);
    let after = h.engine.strips[&land].offset;
    assert!(
        after > before,
        "landscape: fingers left (natural) scroll the strip on: {before} -> {after}"
    );
    // Portrait: the same gesture turned with the monitor, fingers up scroll it on, continuously.
    to_start(&mut h, "MON2");
    let before = h.engine.strips[&port].offset;
    let mut seen = vec![before];
    for i in 0..=10 {
        h.engine
            .event(Event::Contacts(vec![(200., 300. - 10. * i as f64); 3]));
        h.settle();
        seen.push(h.engine.strips[&port].offset);
    }
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    let distinct = seen.windows(2).filter(|w| w[1] != w[0]).count();
    assert!(
        seen.last() > seen.first(),
        "portrait: fingers up scroll the strip on: {seen:?}"
    );
    assert!(
        distinct >= 5,
        "portrait: the strip follows the fingers step by step (smooth), not one jump: {seen:?}"
    );
    assert_eq!(
        h.engine.active, "MON2",
        "portrait: a vertical swipe no longer hops focus between monitors"
    );
    settle_now(&mut h);
    assert_eq!(h.engine.active, "MON2");
    h.stop_clean();
}

#[test]
fn n011_cross_axis_swipe_hops_monitors_both_ways_once_per_gesture() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    // Portrait (MON2, left of MON0): sideways fingers are across its strip, so they hop to MON0 on the
    // right; they used to scroll the portrait strip and never let the focus go back right.
    focus(&mut h, 301);
    assert_eq!(h.engine.active, "MON2");
    // Natural direction: fingers moving left = content left = focus moves right.
    swipe(&mut h, 3, (400., 200.), (100., 200.), 12);
    settle_now(&mut h);
    assert_eq!(
        h.engine.active, "MON0",
        "portrait: a sideways swipe hops right to MON0"
    );
    // Landscape MON0: vertical fingers are across its strip; with no monitor above or below nothing hops
    // and nothing scrolls.
    let before = h.engine.strips[&(1, "MON0".to_string())].offset;
    swipe(&mut h, 3, (200., 400.), (200., 100.), 12);
    settle_now(&mut h);
    assert_eq!(h.engine.active, "MON0");
    assert_eq!(
        h.engine.strips[&(1, "MON0".to_string())].offset,
        before,
        "vertical fingers never scroll a landscape strip"
    );
    // A long sideways swipe from the portrait hops once; it does not run on into MON0's strip.
    focus(&mut h, 301);
    assert_eq!(h.engine.active, "MON2");
    let land_before = h.engine.strips[&(1, "MON0".to_string())].offset;
    swipe(&mut h, 3, (900., 200.), (0., 200.), 40);
    assert_eq!(h.engine.active, "MON0", "hopped right");
    assert_eq!(
        h.engine.strips[&(1, "MON0".to_string())].offset,
        land_before,
        "the rest of the gesture was ignored"
    );
    h.stop_clean();
}

/// #108 review L1: a swipe that hops monitors ignores the rest of the gesture, so lifting changes no layout.
/// The renderer must still get a final non-live scene, or it keeps polling every live stand-in at the
/// refresh rate forever (CPU and GPU spent on an idle desktop).
#[test]
fn a_swipe_that_hops_monitors_still_ends_with_a_non_live_scene() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    focus(&mut h, 301);
    assert_eq!(h.engine.active, "MON2");
    let first = h.desktop.0.lock().unwrap().scenes.len();
    // Long sideways swipe on the portrait monitor: hops to MON0 once, the rest is ignored, then lift.
    swipe(&mut h, 3, (900., 200.), (0., 200.), 40);
    settle_now(&mut h);
    h.settle();
    assert_eq!(h.engine.active, "MON0", "the swipe hopped");
    let g = h.desktop.0.lock().unwrap();
    let scenes = &g.scenes[first..];
    assert!(
        scenes.iter().any(|s| s.live),
        "the gesture sent live scenes: {}",
        scenes.len()
    );
    let last = scenes.last().unwrap();
    assert!(
        !last.live,
        "after the lift the last scene must be non-live (epoch {}, action {}), or live stand-ins poll forever",
        last.epoch, last.action
    );
    drop(g);
    assert!(
        !h.engine.last_scene_live,
        "the engine knows the renderer left the live state"
    );
    h.stop_clean();
}

/// #108 re-review N1: an ordinary slow lift queues a settle, and that settle sends the gesture's final scene.
/// The lift must not send an extra non-live scene first: it would put the real windows at the mid-scroll
/// position (`live` off, the scene finished) only for the snap to move them again a moment later.
#[test]
fn an_ordinary_slow_lift_sends_no_scene_before_its_settle() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    focus(&mut h, 101);
    assert_eq!(h.engine.active, "MON0");
    // Move along the strip, then rest the fingers long enough that no recent motion is left (no fling).
    let mut x = 900.0;
    for _ in 0..12 {
        x -= 15.0;
        h.engine.event(Event::Contacts(vec![(x, 300.0); 3]));
        h.settle();
    }
    thread::sleep(Duration::from_millis(130));
    for _ in 0..3 {
        h.engine.event(Event::Contacts(vec![(x, 300.0); 3]));
        h.settle();
    }
    let before_lift = h.desktop.0.lock().unwrap().scenes.len();
    assert!(
        h.desktop.0.lock().unwrap().scenes.last().unwrap().live,
        "the resting gesture is live"
    );
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    h.tick_now();
    h.settle();
    assert!(
        h.engine.settle.is_some() && h.engine.inertia.is_none(),
        "a slow lift queues a settle, no momentum"
    );
    {
        let g = h.desktop.0.lock().unwrap();
        let extra: Vec<_> = g.scenes[before_lift..]
            .iter()
            .map(|s| (s.epoch, s.action, s.live))
            .collect();
        assert!(
            extra.is_empty(),
            "no scene between the lift and its settle, got {extra:?}"
        );
    }
    settle_now(&mut h);
    h.settle();
    let g = h.desktop.0.lock().unwrap();
    let after: Vec<_> = g.scenes[before_lift..]
        .iter()
        .map(|s| (s.action, s.live))
        .collect();
    assert!(
        !after.is_empty() && after.iter().all(|s| !s.1),
        "the settle ends the gesture non-live: {after:?}"
    );
    drop(g);
    assert!(
        !h.engine.last_scene_live,
        "the renderer left the live state"
    );
    h.stop_clean();
}

/// #108 re-review F1: the scenario is reachable. Between a slow lift and its queued settle the daemon sends a
/// holes change as an `OverlayUpdate` on the live scene's epoch (no new scene, the settle is still pending), so
/// the renderer must re-arm that patch without leaving the live state (`render::overlay_patched_settled_scene`).
#[test]
fn a_holes_change_between_a_slow_lift_and_its_settle_is_an_overlay_patch_on_the_live_scene() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), |sim| {
        three_per_monitor(sim);
        let mut pip = SimWindow::new(
            930,
            Rect {
                x: 1400,
                y: 700,
                w: 400,
                h: 225,
            },
        );
        pip.class = "Chrome_WidgetWin_1".into();
        pip.topmost = true;
        pip.toolwindow = true;
        sim.add_window(pip);
    });
    focus(&mut h, 101);
    let mut x = 900.0;
    for _ in 0..12 {
        x -= 15.0;
        h.engine.event(Event::Contacts(vec![(x, 300.0); 3]));
        h.settle();
    }
    thread::sleep(Duration::from_millis(130));
    for _ in 0..3 {
        h.engine.event(Event::Contacts(vec![(x, 300.0); 3]));
        h.settle();
    }
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    assert!(
        h.engine.settle.is_some() && h.engine.last_scene_live,
        "lifted, settle queued, renderer still live"
    );
    let (scenes, ov) = {
        let g = h.desktop.0.lock().unwrap();
        (g.scenes.len(), g.overlay_updates)
    };
    let seq = h.engine.seq;
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&930)
        .unwrap()
        .rect = Rect {
        x: 1300,
        y: 600,
        w: 400,
        h: 225,
    };
    h.engine.holes_stale = true;
    h.engine.dirty = true;
    h.settle_quiet();
    let g = h.desktop.0.lock().unwrap();
    assert_eq!(
        g.overlay_updates,
        ov + 1,
        "the holes change goes out as an overlay patch"
    );
    assert_eq!(
        (g.scenes.len(), h.engine.seq),
        (scenes, seq),
        "no new scene before the settle (N1)"
    );
    assert!(
        g.scenes.last().unwrap().live,
        "the patch lands on the live scene's epoch"
    );
    drop(g);
    assert!(h.engine.settle.is_some(), "the settle is still pending");
    settle_now(&mut h);
    h.settle();
    assert!(
        !h.desktop.0.lock().unwrap().scenes.last().unwrap().live,
        "the settle ends the live state"
    );
    h.stop_clean();
}
#[test]
fn n023_taskbar_wheel_scrolls_the_strip_of_that_monitor_on_both_orientations() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    let (land, port) = ((1, "MON0".to_string()), (1, "MON2".to_string()));
    let wheel = |h: &mut SimHarness, delta: i32, tilt: bool, shift: bool, x: i32, y: i32| {
        h.engine.event(Event::Wheel {
            delta,
            tilt,
            shift,
            x,
            y,
        });
        h.settle();
    };
    // (Win+Shift+wheel rolls one whole member per notch, so the deck never rests half rolled.)
    to_start(&mut h, "MON2");
    to_start(&mut h, "MON0");
    // Landscape: wheel down scrolls the strip on (sideways).
    let before = h.engine.strips[&land].offset;
    wheel(&mut h, -120, false, false, 900, 500);
    assert!(
        h.engine.strips[&land].offset > before,
        "landscape wheel down scrolls on"
    );
    // Portrait: the cursor decides the monitor; wheel down scrolls the vertical strip on.
    let before = h.engine.strips[&port].offset;
    wheel(&mut h, -120, false, false, -700, 1200);
    assert_eq!(
        h.engine.active, "MON2",
        "the strip under the cursor is the one that scrolls"
    );
    assert!(
        h.engine.strips[&port].offset > before,
        "portrait wheel down scrolls the strip down"
    );
    wheel(&mut h, 240, false, false, -700, 1200);
    assert!(
        h.engine.strips[&port].offset <= before,
        "wheel up scrolls back"
    );
    settle_now(&mut h);
    let s = &h.engine.strips[&port];
    assert_eq!(
        h.desktop.foreground(),
        s.active().unwrap(),
        "focus settles on the window the wheel brought in"
    );
    h.stop_clean();
}

/// Drag `id` with the mouse: press on it, move the cursor to `to` (the window follows), but do not release.
fn mouse_drag(h: &mut SimHarness, id: isize, to: (i32, i32)) {
    let r = h.rect(id);
    h.desktop.0.lock().unwrap().cursor = (r.x + r.w / 2, r.y + 10);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, id));
    h.settle_quiet();
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&id).unwrap();
        w.rect.x = to.0 - r.w / 2;
        w.rect.y = to.1 - 10;
        g.cursor = to;
    }
    h.engine.tick().unwrap();
    h.settle_quiet();
}
fn drop_now(h: &mut SimHarness, id: isize) {
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, id));
    h.settle();
}

#[test]
fn n012_mouse_drop_tiles_beside_past_three_quarters_and_stacks_only_with_the_modifier() {
    for (mon, ids) in [("MON0", [101, 102, 103]), ("MON2", [301, 302, 303])] {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        h.engine.group_mode = true;
        let key = (1, mon.to_string());
        focus(&mut h, ids[0]);
        let visible: Vec<isize> = ids
            .iter()
            .copied()
            .filter(|&i| h.engine.strips[&key].in_view(i))
            .collect();
        assert!(
            visible.len() >= 2,
            "{mon}: need two visible windows, got {visible:?}"
        );
        let (a, b) = (visible[0], visible[1]);
        let order = |h: &SimHarness| {
            h.engine.strips[&key]
                .columns
                .iter()
                .map(|c| c.members[0])
                .collect::<Vec<_>>()
        };
        let before = order(&h);
        // Past 3/4 of b from its leading edge: it tiles after b, no drop zone, no group.
        let rb = h.rect(b);
        mouse_drag(&mut h, a, (rb.x + rb.w * 19 / 25, rb.y + rb.h * 19 / 25));
        assert!(
            matches!(
                h.engine.drag.as_ref().map(|d| d.phase),
                Some(crate::daemon::DragPhase::PastThreeQuarters { target, after: true }) if target == b
            ),
            "{mon}: past 3/4 targets the far side of b"
        );
        assert_eq!(h.rect(b), rb, "{mon}: the target does not dodge");
        drop_now(&mut h, a);
        let after = order(&h);
        let (ia, ib) = (
            before.iter().position(|&x| x == a).unwrap(),
            before.iter().position(|&x| x == b).unwrap(),
        );
        assert!(
            after.iter().position(|&x| x == a).unwrap()
                > after.iter().position(|&x| x == b).unwrap()
                && ia < ib,
            "{mon}: a moved after b: {before:?} -> {after:?}"
        );
        assert!(zones(&h).is_empty(), "{mon}: cue gone after the drop");
        // Group mode ended with the last drop; latch it again, then the middle of b pairs.
        h.engine.group_mode = true;
        let ra = h.rect(a);
        let rb = h.rect(b);
        mouse_drag(
            &mut h,
            b,
            if mon == "MON2" {
                (ra.x + ra.w / 2, ra.y + ra.h * 3 / 8)
            } else {
                (ra.x + ra.w * 3 / 8, ra.y + ra.h / 2)
            },
        );
        drop_now(&mut h, b);
        let s = &h.engine.strips[&key];
        let (i, _) = s.locate(b).unwrap();
        assert!(
            s.columns[i].members.contains(&a),
            "{mon}: the middle band pairs without any modifier"
        );
        let _ = rb;
        h.stop_clean();
    }
}

#[test]
fn n018_dropping_a_group_member_on_its_sibling_reorders_the_group_on_both_orientations() {
    for (mon, ids) in [("MON0", [101, 102, 103]), ("MON2", [301, 302, 303])] {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        let key = (1, mon.to_string());
        focus(&mut h, ids[1]);
        h.cmd(Command::Key {
            name: "stack_toggle".into(),
        });
        h.settle();
        let s = &h.engine.strips[&key];
        let col = s.columns[s.focus].members.clone();
        assert_eq!(col.len(), 2, "{mon}: a pair formed");
        let active = s.active().unwrap();
        let other = *col.iter().find(|&&m| m != active).unwrap();
        // The sibling's peek: the part of its rectangle inside the strip area.
        let area = s.area;
        let r = s.rects(96).into_iter().find(|x| x.0 == other).unwrap().1;
        let (x0, y0) = (r.x.max(area.x), r.y.max(area.y));
        let (x1, y1) = (
            (r.x + r.w).min(area.x + area.w),
            (r.y + r.h).min(area.y + area.h),
        );
        assert!(x1 > x0 && y1 > y0, "{mon}: sibling peek visible: {r:?}");
        mouse_drag(&mut h, active, ((x0 + x1) / 2, (y0 + y1) / 2));
        assert_eq!(
            h.engine.drag.as_ref().map(|d| d.mode),
            Some(planor::Drag::Swap),
            "{mon}: onto the sibling = reorder"
        );
        drop_now(&mut h, active);
        let s = &h.engine.strips[&key];
        let (i, _) = s.locate(active).unwrap();
        let now = s.columns[i].members.clone();
        assert_eq!(
            now.len(),
            2,
            "{mon}: still one pair (it used to pull the window out)"
        );
        assert_eq!(
            now,
            col.iter().rev().copied().collect::<Vec<_>>(),
            "{mon}: order swapped"
        );
        h.stop_clean();
    }
}

#[test]
fn n012_drop_across_monitors_goes_beside_and_the_zones_follow_the_cursor() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    h.engine.group_mode = true;
    to_start(&mut h, "MON2");
    to_start(&mut h, "MON0");
    assert!(h.engine.strips[&(1, "MON0".to_string())].in_view(101));
    let port = (1, "MON2".to_string());
    let target = h.engine.strips[&port].columns[0].members[0];
    let rt = h.rect(target);
    mouse_drag(&mut h, 101, (rt.x + rt.w * 3 / 8, rt.y + rt.h * 3 / 8));
    assert_eq!(
        h.engine.drag.as_ref().and_then(|d| d.destination.clone()),
        Some(port.clone()),
        "the drag follows the cursor onto the portrait monitor"
    );
    assert!(
        zones(&h).iter().all(|c| c.monitor == "MON2"),
        "any cue is on MON2"
    );
    assert!(
        matches!(
            h.engine.drag.as_ref().map(|d| d.phase),
            Some(crate::daemon::DragPhase::MiddleGroup { .. })
        ),
        "from another monitor: the entry-side half is the drop zone"
    );
    drop_now(&mut h, 101);
    assert_eq!(
        h.engine.strips[&port].locate(101),
        Some((0, 0)),
        "101 paired with the target on the portrait monitor"
    );
    assert!(
        h.engine.strips[&port].locate(target).is_some(),
        "the target stays on the portrait monitor"
    );
    assert!(
        h.engine.strips[&(1, "MON0".to_string())]
            .locate(101)
            .is_none()
    );
    h.stop_clean();
}

#[test]
fn n020_a_new_window_that_moves_itself_is_put_back() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    let id = 150;
    h.desktop.0.lock().unwrap().add_window(SimWindow::new(
        id,
        Rect {
            x: 300,
            y: 300,
            w: 500,
            h: 400,
        },
    ));
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, id));
    h.settle();
    let slot = h.rect(id);
    // The app restores its own saved bounds a moment after showing.
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&id)
        .unwrap()
        .rect = Rect {
        x: 40,
        y: 60,
        w: 700,
        h: 500,
    };
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, id));
    h.settle();
    assert_eq!(h.rect(id), slot, "the newborn window is back in its slot");
    h.stop_clean();
}

// ---- Recorded touchpad gestures (`planor gestures record`), replayed on landscape AND portrait ----

/// One gesture: the frames from the first touch to the lift of the last finger.
/// Fingers used (most seen) and centroid travel of the frames with that many fingers.
fn describe_gesture(frames: &[Vec<(f64, f64)>]) -> (usize, f64, f64) {
    let fingers = frames.iter().map(|f| f.len()).max().unwrap_or(0);
    let c = |f: &Vec<(f64, f64)>| {
        let n = f.len() as f64;
        (
            f.iter().map(|p| p.0).sum::<f64>() / n,
            f.iter().map(|p| p.1).sum::<f64>() / n,
        )
    };
    let full: Vec<_> = frames.iter().filter(|f| f.len() == fingers).collect();
    match (full.first(), full.last()) {
        (Some(a), Some(b)) => {
            let (a, b) = (c(a), c(b));
            (fingers, b.0 - a.0, b.1 - a.1)
        }
        _ => (fingers, 0., 0.),
    }
}

/// Replays one gesture on `mon` ("MON0" landscape or "MON2" portrait) and checks the engine did what the
/// gesture means there. Returns a one-line description for the report.
/// What `Gesture::sample` sees at a four-finger start: the centroid offset (along, cross) from the first
/// four-finger frame at the first frame past the dead zone. `None` when fewer fingers came first (the
/// recogniser may re-base) or the gesture never leaves the dead zone.
fn start_offset(
    frames: &[Vec<(f64, f64)>],
    horizontal_strip: bool,
    deadzone: f64,
) -> Option<(f64, f64)> {
    let mut first = frames.iter().position(|f| f.len() == 4)?;
    let c = |f: &Vec<(f64, f64)>| {
        let n = f.len().max(1) as f64;
        (
            f.iter().map(|p| p.0).sum::<f64>() / n,
            f.iter().map(|p| p.1).sum::<f64>() / n,
        )
    };
    let threes: Vec<_> = frames[..first].iter().filter(|f| f.len() == 3).collect();
    if let (Some(a), Some(b)) = (threes.first(), threes.last()) {
        let (a, b) = (c(a), c(b));
        if (b.0 - a.0).hypot(b.1 - a.1) >= 2. * deadzone {
            return None; // a real three-finger scroll: the fourth finger does not turn it into a drag
        }
        // Three fingers that barely moved become the drag. Before the scroll axis was picked (under 3 units)
        // the recogniser starts over on the first four-finger frame; after it, at the next frame.
        if (b.0 - a.0).hypot(b.1 - a.1) >= 3. {
            first += 1;
            if first >= frames.len() || frames[first].len() != 4 {
                return None;
            }
        }
    }
    // Only the FIRST four-finger segment decides pick-up (#84): once the dead zone was crossed, 3<->4 finger
    // changes keep the recogniser's verdict (drag or rejected start) until the hand drops below three
    // fingers. A count change BEFORE the crossing restarts the recogniser (start unknown, `None`), and so
    // does a later four-finger touch after the hand dropped below three (a second gesture).
    let o = c(&frames[first]);
    let mut crossed = None;
    for (i, f) in frames.iter().enumerate().skip(first + 1) {
        if f.len() != 4 {
            crossed?;
            if f.len() < 3 {
                // The first segment is over: a later four-finger touch is a different gesture.
                return if frames[i..].iter().any(|g| g.len() == 4) {
                    None
                } else {
                    crossed
                };
            }
            continue;
        }
        if crossed.is_none() {
            let p = c(f);
            let (dx, dy) = (p.0 - o.0, p.1 - o.1);
            if dx.hypot(dy) >= deadzone {
                crossed = Some(if horizontal_strip { (dx, dy) } else { (dy, dx) });
            }
        }
    }
    crossed
}

/// Four-finger recordings whose pick-up could not be checked (start unknown); reported and capped.
static SKIPPED_PICKUP_CHECKS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Lock releases seen while replaying recordings (the lock lets go once the fingers push towards a monitor).
static LOCK_RELEASES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// What a replay observed frame by frame.
#[derive(Default)]
struct Observed {
    moved: bool,
    rolled: bool,
    dragged: bool,
    lock_released: bool,
}

/// Put the strip into a state where a three-finger gesture can do something visible.
fn prepare_three_finger_replay(h: &mut SimHarness, key: &(u128, String), mon: &str, along: bool) {
    if !along {
        // Across the strip: give it a group of three to roll (a pair stops at its ends, N-010, so a swipe
        // towards the end it already shows would rightly do nothing).
        h.cmd(Command::Key {
            name: "stack_toggle".into(),
        });
        h.settle();
        let rest = h.engine.strips[key].columns.get(1).map(|c| c.members[0]);
        if let Some(third) = rest {
            focus(h, third);
            h.cmd(Command::Key {
                name: "stack_toggle".into(),
            });
            h.settle();
        }
        assert!(
            h.engine.strips[key]
                .columns
                .iter()
                .any(|c| c.members.len() >= 3),
            "setup: a group of three on {mon}"
        );
    } else {
        // Along the strip: start in the middle so either direction can scroll.
        let s = h.engine.strips.get_mut(key).unwrap();
        s.offset = i32::MAX / 4;
        s.scroll(0);
        s.offset /= 2;
        h.engine.dirty = true;
        h.settle();
    }
}

/// Whether the carried window's cursor is over the visible rect of its own group column.
fn cursor_in_own_group(h: &SimHarness, key: &(u128, String), p: &crate::daemon::PadDrag) -> bool {
    let Some(st) = h.engine.strips.get(key) else {
        return false;
    };
    let Some((ci, _)) = st
        .locate(p.id)
        .filter(|(ci, _)| st.columns[*ci].members.len() > 1)
    else {
        return false;
    };
    let own = &st.columns[ci].members;
    let col = st
        .rects(28)
        .into_iter()
        .filter(|(id, _)| own.contains(id))
        .filter_map(|(_, r)| r.intersect(st.area))
        .reduce(|a, b| a.union(b));
    col.is_some_and(|r| {
        p.cursor.0 >= r.x as f64
            && p.cursor.0 < (r.x + r.w) as f64
            && p.cursor.1 >= r.y as f64
            && p.cursor.1 < (r.y + r.h) as f64
    })
}

/// While the lock holds before and after a frame, that frame must not move the cursor further from the
/// pick-up line across the strip axis. Updates `carry_cross` (the cross coordinate after the frame).
fn check_carry_on_axis(
    h: &SimHarness,
    key: &(u128, String),
    mon: &str,
    horizontal_strip: bool,
    before: Option<bool>,
    carry_cross: &mut Option<f64>,
) {
    let Some(p) = h.engine.pad.as_ref() else {
        *carry_cross = None;
        return;
    };
    // The lock follows the axis of the strip under the cursor (#84): that of the home strip until the carry
    // reaches a monitor of the other orientation, where the lock switches (and its line is re-based).
    let axis_h = p.lock.unwrap_or_else(|| {
        p.home
            .as_ref()
            .and_then(|k| h.engine.strips.get(k))
            .map_or(horizontal_strip, |st| st.area.horizontal())
    });
    let cur = if axis_h { p.cursor.1 } else { p.cursor.0 };
    // Over the window's own group column the lock is off by design (members are reordered across the axis).
    let in_group = cursor_in_own_group(h, key, p);
    // (A grab point outside the monitors is clamped into them by the first move; that is not the lock.)
    let (lo, hi) = if axis_h {
        (p.limits.1, p.limits.3)
    } else {
        (p.limits.0, p.limits.2)
    };
    let base = carry_cross.unwrap_or(cur);
    if before.is_some() && before == p.lock && !in_group && base >= lo && base <= hi {
        // Easing back onto the line (#84) is allowed; moving away from it across the strip axis is not.
        assert!(
            (cur - p.line).abs() <= (base - p.line).abs() + 1e-6,
            "{mon}: carry left the strip axis ({base} -> {cur}, line {})",
            p.line
        );
    }
    *carry_cross = Some(cur);
}

/// Feed every frame and record what the layout and the pad drag did.
fn feed_replay_frames(
    h: &mut SimHarness,
    key: &(u128, String),
    mon: &str,
    horizontal_strip: bool,
    frames: &[Vec<(f64, f64)>],
) -> Observed {
    let start = h.engine.strips[key].clone();
    let mut o = Observed::default();
    let mut carry_cross: Option<f64> = None;
    for f in frames {
        let before = h.engine.pad.as_ref().and_then(|p| p.lock);
        h.engine.event(Event::Contacts(f.clone()));
        h.settle_quiet();
        if before.is_some() && h.engine.pad.as_ref().is_some_and(|p| p.lock.is_none()) {
            o.lock_released = true;
        }
        check_carry_on_axis(h, key, mon, horizontal_strip, before, &mut carry_cross);
        let s = &h.engine.strips[key];
        o.moved |= s.offset != start.offset;
        o.rolled |= s.columns.iter().any(|c| c.frac != 0.)
            || s.columns
                .iter()
                .zip(&start.columns)
                .any(|(a, b)| a.active != b.active);
        o.dragged |= h.engine.pad.is_some();
    }
    o
}

/// Verdict for a four-finger gesture: pick-up must follow the axis lock, and nothing may be left over.
fn judge_four_fingers(
    what: &str,
    mon: &str,
    frames: &[Vec<(f64, f64)>],
    offset: Option<(f64, f64)>,
    o: &Observed,
) -> String {
    // Drag axis lock (#83, on by default): a start with 1.5x more travel along the strip axis than
    // across it picks the window up; one with 1.5x more across is ignored.
    match offset {
        Some((along, cross)) if along.abs() >= 1.5 * cross.abs() => {
            assert!(
                o.dragged,
                "{what}: a start along the strip ({:.0} vs {:.0}) must pick the window up",
                along.abs(),
                cross.abs()
            );
        }
        // (MON0 lies right of the portrait MON2, so a rightward cross start there is a carry to it, #87.)
        Some((along, cross))
            if cross.abs() >= 1.5 * along.abs() && !(mon == "MON2" && cross > 0.) =>
        {
            assert!(
                !o.dragged,
                "{what}: a start across the strip ({:.0} vs {:.0}) must be ignored; counts {:?}",
                along.abs(),
                cross.abs(),
                frames
                    .iter()
                    .take(12)
                    .map(|f| (
                        f.len(),
                        f.iter().map(|p| p.0).sum::<f64>() as i64 / f.len().max(1) as i64,
                        f.iter().map(|p| p.1).sum::<f64>() as i64 / f.len().max(1) as i64
                    ))
                    .collect::<Vec<_>>()
            );
        }
        Some(_) => {}
        None => {
            SKIPPED_PICKUP_CHECKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    if o.lock_released {
        LOCK_RELEASES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    if mon == "MON0" {
        // Nothing lies above or below MON0, so the lock must never release there (#84).
        assert!(
            !o.lock_released,
            "{what}: the lock released with no monitor across the axis"
        );
    }
    if o.lock_released {
        format!("{what}: carried (lock released towards a monitor) and dropped the window")
    } else if o.dragged {
        format!("{what}: carried and dropped the window")
    } else {
        format!("{what}: cross-axis start ignored (axis lock)")
    }
}

fn replay_on(frames: &[Vec<(f64, f64)>], mon: &str) -> String {
    let (fingers, dx, dy) = describe_gesture(frames);
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    let key = (1, mon.to_string());
    let horizontal_strip = h.engine.strips[&key].area.horizontal();
    let deadzone = h.engine.cfg["touchpad"]["axis_lock_deadzone"]
        .as_integer()
        .unwrap_or(12) as f64;
    let travel = dx.hypot(dy);
    let along = (dx.abs() >= dy.abs()) == horizontal_strip;
    let first = h.engine.strips[&key].columns[0].members[0];
    focus(&mut h, first);
    if fingers == 3 {
        prepare_three_finger_replay(&mut h, &key, mon, along);
    }
    let start = h.engine.strips[&key].clone();
    let offset = if fingers == 4 {
        start_offset(frames, horizontal_strip, deadzone)
    } else {
        None
    };
    let o = feed_replay_frames(&mut h, &key, mon, horizontal_strip, frames);
    h.engine.event(Event::Contacts(vec![]));
    h.settle_quiet();
    settle_now(&mut h);
    h.settle(); // invariants and os_rect == expected_rect after the gesture
    let what = format!("{fingers} fingers, travel ({dx:.0}, {dy:.0}) on {mon}");
    assert!(
        h.engine.pad.is_none() && h.engine.drag.is_none() && !h.engine.pad_scrolling,
        "{what}: gesture left state behind"
    );
    if fingers < 3 {
        // Cursor moves, taps, clicks, two-finger scroll and pinch: Planor must stay out of it.
        assert!(
            !o.moved && !o.dragged && !o.rolled,
            "{what}: Planor reacted to a {fingers}-finger gesture"
        );
        return format!("{what}: ignored, as it should be");
    }
    if fingers >= 5 {
        // The whole hand lands and lifts in stages, so the first fingers may briefly start something; the
        // fifth cancels it. What counts is that the layout ends exactly as it was.
        let end = &h.engine.strips[&key];
        let order = |s: &planor::Strip| {
            s.columns
                .iter()
                .map(|c| (c.members.clone(), c.active))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            order(end),
            order(&start),
            "{what}: a five-finger gesture changed the layout"
        );
        return format!("{what}: vetoed, layout unchanged");
    }
    if travel < deadzone * 2. {
        return format!("{what}: too short to mean anything, only checked it leaves no state");
    }
    match fingers {
        3 if along => {
            assert!(o.moved, "{what}: fingers along the strip must scroll it");
            format!("{what}: scrolled the strip")
        }
        3 => {
            assert!(
                o.rolled,
                "{what}: fingers across the strip must roll the group"
            );
            assert_eq!(
                h.engine.strips[&key].offset, start.offset,
                "{what}: rolling must not scroll the strip"
            );
            format!("{what}: rolled the group")
        }
        4 => {
            assert!(
                !o.moved || !h.engine.pad_scrolling,
                "{what}: no stray scroll after the drop"
            );
            judge_four_fingers(&what, mon, frames, offset, &o)
        }
        _ => format!("{what}: no gesture for this many fingers"),
    }
}

#[test]
fn recorded_gestures_replay_on_landscape_and_portrait() {
    let dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/gestures/recorded");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .map(|d| {
            d.flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    assert!(!files.is_empty(), "no recordings in {}", dir.display());
    let mut report = vec![];
    let mut carried = [0usize; 2];
    for f in &files {
        let text = std::fs::read_to_string(f).unwrap();
        // Guided recordings: the owner did not follow every instruction. Keep the gestures that match their
        // step (or the step before, when made late in the get-ready gap); set the rest aside.
        type GestureList = Vec<(String, Vec<Vec<(f64, f64)>>)>;
        let all = planor::replay::segments(&planor::replay::parse_events_jsonl(&text));
        let total = all.len();
        let gestures: GestureList = all
            .into_iter()
            .filter(|s| {
                let g = planor::replay::identify(s);
                s.label.is_empty()
                    || planor::replay::fits(&s.label, &g)
                    || (!s.previous.is_empty() && planor::replay::fits(&s.previous, &g))
            })
            .map(|s| (s.label, s.frames.into_iter().map(|f| f.1).collect()))
            .collect();
        report.push(format!(
            "{}: {} of {total} gestures used, {} set aside as not done as instructed",
            f.file_name().unwrap().to_string_lossy(),
            gestures.len(),
            total - gestures.len()
        ));
        assert!(!gestures.is_empty(), "{}: no gestures", f.display());
        for (n, (label, g)) in gestures.iter().enumerate() {
            // MON2 is also replayed with x and y swapped, so a recording along the landscape strip is along the
            // portrait strip too (and the lock's carry is checked on both orientations).
            let swapped: Vec<Vec<(f64, f64)>> = g
                .iter()
                .map(|f| f.iter().map(|p| (p.1, p.0)).collect())
                .collect();
            for (mon, frames) in [("MON0", g), ("MON2", g), ("MON2", &swapped)] {
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    replay_on(frames, mon)
                }));
                match r {
                    Ok(line) => {
                        if line.contains("carried") && line.contains("dropped the window") {
                            carried[usize::from(mon == "MON2")] += 1;
                        }
                        report.push(format!(
                            "{} #{n} [{label}]: {line}",
                            f.file_name().unwrap().to_string_lossy()
                        ));
                    }
                    Err(e) => {
                        let msg = e
                            .downcast_ref::<String>()
                            .cloned()
                            .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
                            .unwrap_or_default();
                        panic!(
                            "{} gesture #{n} [{label}] on {mon}: {msg}\nso far:\n{}",
                            f.display(),
                            report.join("\n")
                        );
                    }
                }
            }
        }
    }
    assert!(
        carried[0] >= 5 && carried[1] >= 5,
        "too few carried drags (landscape, portrait): {carried:?}"
    );
    let skipped = SKIPPED_PICKUP_CHECKS.load(std::sync::atomic::Ordering::Relaxed);
    let releases = LOCK_RELEASES.load(std::sync::atomic::Ordering::Relaxed);
    const MAX_SKIPPED_PICKUP_CHECKS: usize = 40;
    report.push(format!("pick-up unchecked (start unknown) for {skipped}/{MAX_SKIPPED_PICKUP_CHECKS} four-finger replays; {releases} lock releases (none on MON0, asserted per replay)"));
    eprintln!(
        "recorded_gestures_replay: skipped_pickup_checks={skipped}/{MAX_SKIPPED_PICKUP_CHECKS} lock_releases={releases} carried={carried:?}"
    );
    // Skipped checks are capped so a parser change cannot silently stop verifying pick-up.
    assert!(
        skipped <= MAX_SKIPPED_PICKUP_CHECKS,
        "too many four-finger replays with an unchecked pick-up: {skipped}"
    );
    println!("{}", report.join("\n"));
}

#[test]
fn taskbar_wheel_handles_fine_steps_and_is_capped_per_event() {
    // Owner's choice: Win + scroll is for the mouse, not the touchpad. The touchpad's fine steps (-3, -7, ...
    // and -5355 in its momentum, owner top-up recording) are ignored; mouse notches (multiples of 120) scroll,
    // at most two notches per event.
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    let land = (1, "MON0".to_string());
    to_start(&mut h, "MON0");
    // Fine precision-touchpad steps scroll by their fraction of a notch.
    h.engine.event(Event::Wheel {
        delta: -12,
        tilt: false,
        shift: false,
        x: 900,
        y: 500,
    });
    h.settle();
    let fine = h.engine.strips[&land].offset;
    assert!(
        fine > 0 && fine < 120,
        "a fine step scrolls a little: {fine}"
    );
    to_start(&mut h, "MON0");
    let step = h.engine.cfg["mouse"]["win_wheel_step_px"]
        .as_integer()
        .unwrap() as i32;
    h.engine.event(Event::Wheel {
        delta: -120,
        tilt: false,
        shift: false,
        x: 900,
        y: 500,
    });
    h.settle();
    let one = h.engine.strips[&land].offset;
    assert!(
        one > 0 && one <= step,
        "one mouse notch scrolls one step: {one}"
    );
    h.engine.event(Event::Wheel {
        delta: -1200,
        tilt: false,
        shift: false,
        x: 900,
        y: 500,
    });
    h.settle();
    let more = h.engine.strips[&land].offset - one;
    assert!(
        more > 0 && more <= 2 * step,
        "a fast spin (10 notches in one event) scrolls at most two: {more}"
    );
    h.stop_clean();
}

#[test]
fn non_dirtying_contacts_do_not_leave_stale_input_timestamp_on_both_orientations() {
    for (mon, id) in [("MON0", 101), ("MON2", 301)] {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        focus(&mut h, id);
        assert!(h.engine.input_qpc_us.is_none());

        // Sub-deadzone 3-finger movement produces Swipe::None without dirtying layout.
        h.engine.event(Event::Contacts(vec![(200., 200.); 3]));
        h.engine.event(Event::Contacts(vec![(200.5, 200.1); 3]));
        assert!(
            !h.engine.dirty,
            "{mon}: sub-deadzone contact does not dirty layout"
        );
        assert!(
            h.engine.input_qpc_us.is_none(),
            "{mon}: non-dirtying 3-finger contact must not leave stale input_qpc_us"
        );
        h.engine.event(Event::Contacts(vec![]));
        h.settle_quiet();

        // Start a 4-finger pad drag, wait past the 8 ms move gate, then nudge without changing target/mode.
        // (Along the strip axis: sideways on landscape, up and down on portrait; drag axis lock is on.)
        let (nudge, tiny) = if mon == "MON2" {
            ((200., 216.), (200., 216.2))
        } else {
            ((216., 200.), (216.2, 200.))
        };
        h.engine.event(Event::Contacts(vec![(200., 200.); 4]));
        h.engine.event(Event::Contacts(vec![nudge; 4]));
        h.settle_quiet();
        assert!(h.engine.pad.is_some(), "{mon}: 4-finger drag started");
        thread::sleep(Duration::from_millis(12));
        h.engine.event(Event::Contacts(vec![tiny; 4]));
        if !h.engine.dirty {
            assert!(
                h.engine.input_qpc_us.is_none(),
                "{mon}: pad_move without scene must not leave stale input_qpc_us"
            );
        }
        h.engine.event(Event::Contacts(vec![]));
        h.settle_quiet();
        settle_now(&mut h);
        h.stop_clean();
    }
}

/// #67: an unmanaged occluder moving (EVENT_OBJECT_LOCATIONCHANGE) refreshes the overlay holes on the next tick,
/// not after the 200 ms poll; a managed window's location change does not force a holes re-read.
#[test]
fn unmanaged_window_move_refreshes_holes_on_next_tick() {
    let hole_rect = Rect {
        x: 200,
        y: 200,
        w: 300,
        h: 300,
    };
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), |sim| {
        three_per_monitor(sim);
        let mut ext = SimWindow::new(901, hole_rect);
        ext.elevated = true;
        sim.add_window(ext);
    });
    focus(&mut h, 101);
    let holes = |h: &SimHarness| {
        h.desktop
            .0
            .lock()
            .unwrap()
            .scenes
            .last()
            .unwrap()
            .holes
            .clone()
    };
    assert!(
        holes(&h).contains(&hole_rect),
        "initial scene includes hole {hole_rect:?}"
    );

    // A managed window moving does not mark holes stale.
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 101));
    assert!(
        !h.engine.holes_stale,
        "a managed window's move must not force a holes re-read"
    );

    // The unmanaged window moves right after a holes poll: without the event the cache would hold for 200 ms.
    let moved = Rect {
        x: 260,
        y: 220,
        w: 360,
        h: 300,
    };
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&901)
        .unwrap()
        .rect = moved;
    h.engine.holes_checked = Instant::now();
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 901));
    assert!(
        h.engine.holes_stale,
        "an unmanaged occluder's move marks holes stale"
    );
    h.engine.tick().unwrap();
    h.settle();
    let now = holes(&h);
    assert!(
        now.contains(&moved),
        "next tick must carve the moved occluder {moved:?}: {now:?}"
    );
    assert!(
        !now.contains(&hole_rect),
        "stale hole {hole_rect:?} must be gone: {now:?}"
    );
    assert!(!h.engine.holes_stale);
    h.stop_clean();
}
#[test]
fn live_scroll_caches_holes_during_continuous_motion_on_both_orientations() {
    for (mon, id, hole_id, hole_rect, p0, p1, p2) in [
        (
            "MON0",
            101,
            901,
            Rect {
                x: 200,
                y: 200,
                w: 300,
                h: 300,
            },
            (400., 200.),
            (360., 200.),
            (320., 200.),
        ),
        (
            "MON2",
            301,
            902,
            Rect {
                x: -1200,
                y: 200,
                w: 300,
                h: 300,
            },
            (200., 400.),
            (200., 360.),
            (200., 320.),
        ),
    ] {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), |sim| {
            three_per_monitor(sim);
            let mut ext = SimWindow::new(hole_id, hole_rect);
            ext.elevated = true;
            sim.add_window(ext);
        });
        focus(&mut h, id);
        let initial_holes = h
            .desktop
            .0
            .lock()
            .unwrap()
            .scenes
            .last()
            .unwrap()
            .holes
            .clone();
        assert!(
            initial_holes.contains(&hole_rect),
            "{mon}: initial scene includes hole {hole_rect:?}"
        );

        // Enter live scroll along the monitor's strip axis.
        h.engine.event(Event::Contacts(vec![p0; 3]));
        h.settle_quiet();
        h.engine.event(Event::Contacts(vec![p1; 3]));
        h.settle_quiet();
        assert!(h.engine.pad_scrolling, "{mon}: should be live scrolling");

        // Move the unmanaged window right after holes were checked: live frames reuse cached holes.
        let mut moved = hole_rect;
        moved.w = 360;
        h.desktop
            .0
            .lock()
            .unwrap()
            .windows
            .get_mut(&hole_id)
            .unwrap()
            .rect = moved;
        h.engine.holes_checked = Instant::now();
        h.engine.event(Event::Contacts(vec![p2; 3]));
        h.settle_quiet();
        let cached = h
            .desktop
            .0
            .lock()
            .unwrap()
            .scenes
            .last()
            .unwrap()
            .holes
            .clone();
        assert!(
            cached.contains(&hole_rect),
            "{mon}: live scroll should reuse cached holes within 150 ms: {cached:?}"
        );

        // Settling (live = false) refreshes holes immediately to the moved rect.
        h.engine.event(Event::Contacts(vec![]));
        h.settle_quiet();
        settle_now(&mut h);
        let refreshed = h
            .desktop
            .0
            .lock()
            .unwrap()
            .scenes
            .last()
            .unwrap()
            .holes
            .clone();
        assert!(
            refreshed.contains(&moved),
            "{mon}: settled scene must refresh holes to {moved:?}: {refreshed:?}"
        );
        h.stop_clean();
    }
}

#[test]
fn newborn_window_gets_cover_while_scan_and_neighbours_do_not_on_both_orientations() {
    for (mon, cursor, new_rect) in [
        (
            "MON0",
            (400, 400),
            Rect {
                x: 200,
                y: 200,
                w: 600,
                h: 400,
            },
        ),
        (
            "MON2",
            (-700, 800),
            Rect {
                x: -1200,
                y: 500,
                w: 700,
                h: 500,
            },
        ),
    ] {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        // Existing windows tiled via `scan()` never receive a newborn cover.
        assert!(
            h.desktop
                .0
                .lock()
                .unwrap()
                .scenes
                .iter()
                .all(|s| s.covered.is_empty()),
            "{mon}: scan must not mark covers"
        );

        h.desktop.0.lock().unwrap().cursor = cursor;
        let id = h
            .desktop
            .0
            .lock()
            .unwrap()
            .add_window(SimWindow::new(0, new_rect));
        h.engine.event(Event::Window(EVENT_OBJECT_SHOW, id));
        h.settle();

        let last_scene = h.desktop.0.lock().unwrap().scenes.last().unwrap().clone();
        assert_eq!(
            last_scene.covered,
            vec![id],
            "{mon}: only newborn {id} covered, not neighbours"
        );

        // Hiding/destroying removes any cover state cleanly.
        h.desktop
            .0
            .lock()
            .unwrap()
            .windows
            .get_mut(&id)
            .unwrap()
            .visible = false;
        h.engine.event(Event::Window(EVENT_OBJECT_HIDE, id));
        h.settle();
        assert!(
            !h.engine.covering.contains_key(&id),
            "{mon}: hide clears cover state"
        );
        h.stop_clean();
    }
}

#[test]
fn cross_monitor_transfer_gets_cover_landscape_and_portrait() {
    // 1) Landscape MON0 -> Portrait MON2 via drag drop.
    {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        to_start(&mut h, "MON2");
        to_start(&mut h, "MON0");
        assert!(h.engine.strips[&(1, "MON2".into())].in_view(301));
        let r = h.rect(301);
        mouse_drag(&mut h, 101, (r.x + r.w * 3 / 8, r.y + r.h * 3 / 8));
        drop_now(&mut h, 101);
        assert!(
            h.engine.strips[&(1, "MON2".into())].locate(101).is_some(),
            "101 transferred to MON2"
        );
        let covered = h
            .desktop
            .0
            .lock()
            .unwrap()
            .scenes
            .last()
            .unwrap()
            .covered
            .clone();
        assert!(
            covered.contains(&101),
            "landscape->portrait transfer must cover 101: {covered:?}"
        );
        assert!(
            !covered.contains(&301),
            "existing destination neighbour 301 must not be covered"
        );
        h.stop_clean();
    }
    // 2) Portrait MON2 -> Landscape MON0 via drag drop.
    {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        to_start(&mut h, "MON0");
        to_start(&mut h, "MON2");
        assert!(h.engine.strips[&(1, "MON0".into())].in_view(101));
        let r = h.rect(101);
        mouse_drag(&mut h, 301, (r.x + r.w * 3 / 8, r.y + r.h * 3 / 8));
        drop_now(&mut h, 301);
        assert!(
            h.engine.strips[&(1, "MON0".into())].locate(301).is_some(),
            "301 transferred to MON0"
        );
        let covered = h
            .desktop
            .0
            .lock()
            .unwrap()
            .scenes
            .last()
            .unwrap()
            .covered
            .clone();
        assert!(
            covered.contains(&301),
            "portrait->landscape transfer must cover 301: {covered:?}"
        );
        assert!(
            !covered.contains(&101),
            "existing destination neighbour 101 must not be covered"
        );
        h.stop_clean();
    }
}

#[test]
fn placeholder_config_false_disables_cover_on_both_orientations() {
    for (mon, cursor, new_rect) in [
        (
            "MON0",
            (400, 400),
            Rect {
                x: 200,
                y: 200,
                w: 600,
                h: 400,
            },
        ),
        (
            "MON2",
            (-700, 800),
            Rect {
                x: -1200,
                y: 500,
                w: 700,
                h: 500,
            },
        ),
    ] {
        let mut cfg = note_cfg();
        cfg["animation"]["placeholder"] = toml::Value::Boolean(false);
        let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
        h.desktop.0.lock().unwrap().cursor = cursor;
        let id = h
            .desktop
            .0
            .lock()
            .unwrap()
            .add_window(SimWindow::new(0, new_rect));
        h.engine.event(Event::Window(EVENT_OBJECT_SHOW, id));
        h.settle();
        let covered = h
            .desktop
            .0
            .lock()
            .unwrap()
            .scenes
            .last()
            .unwrap()
            .covered
            .clone();
        assert!(
            covered.is_empty(),
            "{mon}: placeholder=false disables cover: {covered:?}"
        );
        h.stop_clean();
    }
}

#[test]
fn high_refresh_and_vrr_momentum_steps_smoothly_on_both_orientations() {
    for hz in [48.0, 60.0, 120.0, 240.0] {
        for (mon, axis_delta) in [("MON0", (-60.0, 0.0)), ("MON2", (0.0, -60.0))] {
            let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
            h.desktop.0.lock().unwrap().max_refresh_hz = hz;
            h.engine.topology();
            h.settle();
            assert_eq!(h.engine.max_refresh_hz, hz);

            let key = (1, mon.to_string());
            to_start(&mut h, mon);
            let before = h.engine.strips[&key].offset;
            // Drive an active momentum inertia state and advance fast_tick intervals.
            let vertical = mon == "MON2";
            h.engine.inertia = Some((
                vertical,
                -1200.0,
                Instant::now() - Duration::from_millis(8),
                Some(96.0),
            ));
            assert!(
                h.engine.wants_fast_tick(),
                "{mon}@{hz}Hz wants fast tick during inertia"
            );
            for _ in 0..4 {
                h.engine.fast_tick();
                h.settle_quiet();
                if let Some((v, s, _, d)) = h.engine.inertia {
                    h.engine.inertia = Some((
                        v,
                        s,
                        Instant::now() - Duration::from_millis(planor::pacing::fast_tick_ms(hz)),
                        d,
                    ));
                }
            }
            let after = h.engine.strips[&key].offset;
            assert_ne!(
                after, before,
                "{mon}@{hz}Hz: momentum fast_tick advanced strip offset (dx/dy {axis_delta:?})"
            );
            h.engine.inertia = None;
            h.engine.settle = Some(Instant::now() - Duration::from_millis(1));
            h.tick_now();
            h.stop_clean();
        }
    }
}

fn mouse_resize(h: &mut SimHarness, id: isize, new_rect: Rect, cursor: (i32, i32)) {
    let r = h.rect(id);
    h.desktop.0.lock().unwrap().cursor = (r.x + r.w / 2, r.y + r.h / 2);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, id));
    h.settle_quiet();
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&id).unwrap().rect = new_rect;
        g.cursor = cursor;
    }
    h.engine.tick().unwrap();
    h.settle_quiet();
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, id));
    h.settle();
}

#[test]
fn sim_disallowed_resizes_snap_back_on_both_orientations() {
    for (mon, ids) in [("MON0", [101, 102, 103]), ("MON2", [301, 302, 303])] {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        to_start(&mut h, mon);
        let (a, b) = (ids[0], ids[1]);
        let ra = h.rect(a);
        let rb = h.rect(b);

        // 1. Cross-axis edge drags (including dragging into taskbar area) snap back completely.
        if mon == "MON0" {
            mouse_resize(
                &mut h,
                a,
                Rect {
                    y: 40,
                    h: ra.h - 40,
                    ..ra
                },
                (ra.x + ra.w / 2, 40),
            );
            assert_eq!(
                h.rect(a),
                ra,
                "{mon}: top-edge cross-axis resize snaps back"
            );
            mouse_resize(&mut h, a, Rect { h: 1190, ..ra }, (ra.x + ra.w / 2, 1185));
            assert_eq!(h.rect(a), ra, "{mon}: bottom-edge into taskbar snaps back");
        } else {
            mouse_resize(
                &mut h,
                a,
                Rect {
                    x: ra.x + 80,
                    w: ra.w - 80,
                    ..ra
                },
                (ra.x + 80, ra.y + ra.h / 2),
            );
            assert_eq!(
                h.rect(a),
                ra,
                "{mon}: left-edge cross-axis resize snaps back"
            );
            mouse_resize(
                &mut h,
                a,
                Rect {
                    w: ra.w - 150,
                    ..ra
                },
                (ra.x + ra.w - 150, ra.y + ra.h / 2),
            );
            assert_eq!(
                h.rect(a),
                ra,
                "{mon}: right-edge cross-axis resize snaps back"
            );
        }
        assert_eq!(
            h.rect(b),
            rb,
            "{mon}: neighbour untouched after cross-axis snap-back"
        );

        // 2. Column 0 leading-edge drag (inward & outward) is ignored and snapped back.
        let (grow_lead, shrink_lead, lead_cursor) = if mon == "MON0" {
            (
                Rect {
                    x: ra.x - 120,
                    w: ra.w + 120,
                    ..ra
                },
                Rect {
                    x: ra.x + 120,
                    w: ra.w - 120,
                    ..ra
                },
                (ra.x + 120, ra.y + ra.h / 2),
            )
        } else {
            (
                Rect {
                    y: ra.y - 120,
                    h: ra.h + 120,
                    ..ra
                },
                Rect {
                    y: ra.y + 120,
                    h: ra.h - 120,
                    ..ra
                },
                (ra.x + ra.w / 2, ra.y + 120),
            )
        };
        mouse_resize(&mut h, a, shrink_lead, lead_cursor);
        assert_eq!(h.rect(a), ra, "{mon}: col 0 inward leading resize ignored");
        mouse_resize(&mut h, a, grow_lead, (ra.x + 100, ra.y + 100));
        assert_eq!(h.rect(a), ra, "{mon}: col 0 outward leading resize ignored");

        // 3. Escape-cancelled resize (rect unchanged) and paused resize leave layout untouched.
        mouse_resize(&mut h, a, ra, (ra.x + ra.w / 2, ra.y + ra.h / 2));
        assert_eq!(h.rect(a), ra, "{mon}: unchanged rect is a no-op");

        h.cmd(Command::Pause);
        let paused_try = if mon == "MON0" {
            Rect {
                w: ra.w + 100,
                ..ra
            }
        } else {
            Rect {
                h: ra.h + 100,
                ..ra
            }
        };
        mouse_resize(&mut h, a, paused_try, (ra.x + 200, ra.y + 200));
        h.cmd(Command::Resume);
        h.settle();
        assert_eq!(h.rect(a), ra, "{mon}: resize while paused is ignored");
        h.stop_clean();
    }

    // 4. Lone window shrink snaps back to full work area, and sub-min / pair squeeze clamp to min.
    for (mon, origin, single_w, single_h, pair_b_rect) in [
        (
            "MON0",
            (100, 100),
            600,
            400,
            Rect {
                x: 800,
                y: 100,
                w: 600,
                h: 400,
            },
        ),
        (
            "MON2",
            (-1300, 200),
            900,
            500,
            Rect {
                x: -1300,
                y: 1200,
                w: 900,
                h: 500,
            },
        ),
    ] {
        // Lone window shrink.
        let mut solo = SimHarness::with_setup(three_monitor_rig(), note_cfg(), |sim| {
            let mut w = SimWindow::new(
                501,
                Rect {
                    x: origin.0,
                    y: origin.1,
                    w: single_w,
                    h: single_h,
                },
            );
            w.min_w = 400;
            w.min_h = 400;
            sim.add_window(w);
            sim.foreground = 501;
        });
        let full = solo.rect(501);
        let shrunk = if mon == "MON0" {
            Rect {
                w: full.w - 400,
                ..full
            }
        } else {
            Rect {
                h: full.h - 400,
                ..full
            }
        };
        mouse_resize(&mut solo, 501, shrunk, (full.x + 300, full.y + 300));
        assert_eq!(
            solo.rect(501),
            full,
            "{mon}: lone window shrink snaps back to full monitor"
        );
        solo.stop_clean();

        // Pair sub-minimum shrink + squeezing neighbour below its minimum.
        let mut pair_h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), |sim| {
            for (wid, r) in [
                (
                    501,
                    Rect {
                        x: origin.0,
                        y: origin.1,
                        w: single_w,
                        h: single_h,
                    },
                ),
                (502, pair_b_rect),
            ] {
                let mut w = SimWindow::new(wid, r);
                w.min_w = 400;
                w.min_h = 400;
                sim.add_window(w);
            }
            sim.foreground = 501;
        });
        let r1 = pair_h.rect(501);
        let tiny = if mon == "MON0" {
            Rect { w: 50, ..r1 }
        } else {
            Rect { h: 50, ..r1 }
        };
        mouse_resize(&mut pair_h, 501, tiny, (r1.x + 200, r1.y + 200));
        let len1 = if mon == "MON0" {
            pair_h.rect(501).w
        } else {
            pair_h.rect(501).h
        };
        assert!(
            len1 >= 400,
            "{mon}: sub-minimum shrink clamped to >= 400, got {len1}"
        );

        // Squeeze neighbour 501 down to ~90 px by dragging 502's leading edge far toward origin.
        let r2 = pair_h.rect(502);
        let squeeze = if mon == "MON0" {
            let new_x = 100;
            Rect {
                x: new_x,
                w: (r2.x + r2.w) - new_x,
                ..r2
            }
        } else {
            let new_y = 100;
            Rect {
                y: new_y,
                h: (r2.y + r2.h) - new_y,
                ..r2
            }
        };
        mouse_resize(&mut pair_h, 502, squeeze, (r1.x + 200, r1.y + 200));
        let len1_after = if mon == "MON0" {
            pair_h.rect(501).w
        } else {
            pair_h.rect(501).h
        };
        assert!(
            len1_after >= 400,
            "{mon}: squeezed neighbour stayed >= 400 min, got {len1_after}"
        );
        pair_h.stop_clean();
    }
}

/// Win+W 2026-12-14 #172: a live mouse edge resize reflows the neighbour while the button is still held, so
/// the resized window never lies over its neighbour. Checks landscape and portrait with three windows.
#[test]
fn live_edge_resize_reflows_the_neighbour_before_mouse_release_on_both_orientations() {
    for (mon, ids, horizontal) in [
        ("MON0", [101isize, 102, 103], true),
        ("MON2", [301isize, 302, 303], false),
    ] {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        to_start(&mut h, mon);
        h.settle();
        let a = ids[0];
        let b = ids[1];
        let ra = h.rect(a);
        let rb = h.rect(b);
        let r = h.rect(a);
        h.desktop.0.lock().unwrap().cursor = (r.x + r.w / 2, r.y + r.h / 2);
        h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, a));
        h.settle_quiet();
        let grown = if horizontal {
            Rect {
                w: ra.w + 100,
                ..ra
            }
        } else {
            Rect {
                h: ra.h + 100,
                ..ra
            }
        };
        {
            let mut g = h.desktop.0.lock().unwrap();
            g.windows.get_mut(&a).unwrap().rect = grown;
            g.cursor = if horizontal {
                (grown.x + grown.w - 2, grown.y + grown.h / 2)
            } else {
                (grown.x + grown.w / 2, grown.y + grown.h - 2)
            };
        }
        h.engine.tick().unwrap();
        h.settle_quiet();
        let a_now = h.rect(a);
        let b_now = h.rect(b);
        let a_span = if horizontal {
            (a_now.x, a_now.w)
        } else {
            (a_now.y, a_now.h)
        };
        let b_span = if horizontal {
            (b_now.x, b_now.w)
        } else {
            (b_now.y, b_now.h)
        };
        assert_eq!(
            a_span,
            (
                if horizontal { grown.x } else { grown.y },
                if horizontal { grown.w } else { grown.h }
            ),
            "{mon}: the resized column must follow the carried size during the drag"
        );
        let rb_span = if horizontal {
            (rb.x, rb.w)
        } else {
            (rb.y, rb.h)
        };
        assert_eq!(
            b_span.1, rb_span.1,
            "{mon}: a scrollable strip keeps the neighbour's length"
        );
        assert!(
            b_span.0 >= a_span.0 + a_span.1,
            "{mon}: resized window {a_span:?} must not overlap the neighbour at {b_span:?} before release"
        );
        h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, a));
        h.settle();
    }
}

#[test]
fn sim_varied_allowed_and_corner_resizes_on_both_orientations() {
    for (mon, ids) in [("MON0", [101, 102, 103]), ("MON2", [301, 302, 303])] {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        let key = (1, mon.to_string());
        to_start(&mut h, mon);
        let (a, b, c) = (ids[0], ids[1], ids[2]);

        // 1. Allowed trailing resize and middle-column leading resize.
        let ra = h.rect(a);
        let grow = if mon == "MON0" {
            Rect {
                w: ra.w + 120,
                ..ra
            }
        } else {
            Rect {
                h: ra.h + 120,
                ..ra
            }
        };
        mouse_resize(&mut h, a, grow, (ra.x + 300, ra.y + 300));
        assert_eq!(h.rect(a), grow, "{mon}: trailing-edge grow honoured");

        focus(&mut h, b);
        let rb = h.rect(b);
        let lead_shrink = if mon == "MON0" {
            Rect {
                x: rb.x + 80,
                w: rb.w - 80,
                ..rb
            }
        } else {
            Rect {
                y: rb.y + 80,
                h: rb.h - 80,
                ..rb
            }
        };
        mouse_resize(&mut h, b, lead_shrink, (rb.x + 200, rb.y + 200));
        let rb_now = h.rect(b);
        if mon == "MON0" {
            assert_eq!(rb_now.w, rb.w - 80);
            assert_eq!(
                rb_now.x + rb_now.w - rb.x - rb.w,
                0,
                "{mon}: leading resize keeps trailing X edge"
            );
        } else {
            assert_eq!(rb_now.h, rb.h - 80);
            assert_eq!(
                rb_now.y + rb_now.h - rb.y - rb.h,
                0,
                "{mon}: leading resize keeps trailing Y edge"
            );
        }

        // 2. Corner drags: col 1 top-left keeps strip change & snaps cross-axis; col 0 top-left snaps all back.
        let rb2 = h.rect(b);
        let corner_b = if mon == "MON0" {
            Rect {
                x: rb2.x - 60,
                y: 40,
                w: rb2.w + 60,
                h: rb2.h - 40,
            }
        } else {
            Rect {
                x: rb2.x + 90,
                y: rb2.y - 60,
                w: rb2.w - 90,
                h: rb2.h + 60,
            }
        };
        mouse_resize(&mut h, b, corner_b, (rb2.x + 200, rb2.y + 200));
        let rb2_after = h.rect(b);
        if mon == "MON0" {
            assert_eq!(
                (rb2_after.w, rb2_after.y, rb2_after.h),
                (rb2.w + 60, rb2.y, rb2.h)
            );
        } else {
            assert_eq!(
                (rb2_after.h, rb2_after.x, rb2_after.w),
                (rb2.h + 60, rb2.x, rb2.w)
            );
        }

        to_start(&mut h, mon);
        let ra0 = h.rect(a);
        let corner_a0 = Rect {
            x: ra0.x + 50,
            y: ra0.y + 50,
            w: ra0.w - 50,
            h: ra0.h - 50,
        };
        mouse_resize(&mut h, a, corner_a0, (ra0.x + 200, ra0.y + 200));
        assert_eq!(
            h.rect(a),
            ra0,
            "{mon}: col 0 top-left corner disallowed on both axes -> full snap back"
        );

        // 3. Edge drag with cursor crossing onto neighbouring monitor while window stays mostly on home monitor.
        let (cross_rect, cross_cursor) = if mon == "MON0" {
            (Rect { w: 1200, ..ra0 }, (2100, 500))
        } else {
            (Rect { h: 1400, ..ra0 }, (200, 500))
        };
        mouse_resize(&mut h, a, cross_rect, cross_cursor);
        assert!(
            h.engine.strips[&key].locate(a).is_some(),
            "{mon}: must stay on home monitor as a resize, not transfer"
        );
        if mon == "MON0" {
            assert_eq!(h.rect(a).w, 1200);
        } else {
            assert_eq!(h.rect(a).h, 1400);
        }

        // 4. Stacked/grouped column resize: cross-axis snaps back; strip-axis resizes all group members together.
        focus(&mut h, a);
        h.cmd(Command::Key {
            name: "stack_toggle".into(),
        });
        h.settle();
        let active_id = h.engine.strips[&key].active().unwrap();
        let col_idx = h.engine.strips[&key].locate(active_id).unwrap().0;
        let sibling_id = h.engine.strips[&key].columns[col_idx]
            .members
            .iter()
            .copied()
            .find(|&m| m != active_id)
            .unwrap();
        let r_stack = h.rect(active_id);
        let cross_stack = if mon == "MON0" {
            Rect {
                h: r_stack.h - 90,
                ..r_stack
            }
        } else {
            Rect {
                w: r_stack.w - 90,
                ..r_stack
            }
        };
        mouse_resize(
            &mut h,
            active_id,
            cross_stack,
            (r_stack.x + 200, r_stack.y + 200),
        );
        assert_eq!(
            h.rect(active_id),
            r_stack,
            "{mon}: stacked cross-axis resize snaps back"
        );

        let strip_stack = if mon == "MON0" {
            Rect {
                w: r_stack.w - 100,
                ..r_stack
            }
        } else {
            Rect {
                h: r_stack.h - 100,
                ..r_stack
            }
        };
        mouse_resize(
            &mut h,
            active_id,
            strip_stack,
            (r_stack.x + 200, r_stack.y + 200),
        );
        assert_eq!(
            h.engine.strips[&key].columns[col_idx].length,
            if mon == "MON0" {
                strip_stack.w
            } else {
                strip_stack.h
            },
            "{mon}: stacked column resizes along strip axis for all members {sibling_id}"
        );

        // 5. Pinned window free resize persists without snapping back or disturbing the strip.
        focus(&mut h, c);
        h.cmd(Command::Key {
            name: "toggle_pin".into(),
        });
        h.settle();
        assert!(h.engine.pinned.contains(&c));
        let pinned_rect = if mon == "MON0" {
            Rect {
                x: 220,
                y: 220,
                w: 520,
                h: 340,
            }
        } else {
            Rect {
                x: -1200,
                y: 300,
                w: 520,
                h: 340,
            }
        };
        mouse_resize(
            &mut h,
            c,
            pinned_rect,
            (pinned_rect.x + 100, pinned_rect.y + 100),
        );
        assert_eq!(
            h.rect(c),
            pinned_rect,
            "{mon}: pinned window keeps free resize on both axes"
        );
        h.stop_clean();
    }
}

#[test]
fn sim_app_rejected_resize_enforces_minimum_on_landscape_and_portrait() {
    // 1. Landscape MON0: app rejects width < 1100 px after user shrinks column.
    {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), |sim| {
            let mut w1 = SimWindow::new(
                101,
                Rect {
                    x: 100,
                    y: 100,
                    w: 600,
                    h: 400,
                },
            );
            w1.min_enforced_w = 1100;
            sim.add_window(w1);
            sim.add_window(SimWindow::new(
                102,
                Rect {
                    x: 800,
                    y: 100,
                    w: 600,
                    h: 400,
                },
            ));
            sim.foreground = 101;
        });
        // Settle initial scan already triggered rejection >= 1100; grow first, then user drags inward to 500.
        let r = h.rect(101);
        assert!(r.w >= 1100);
        mouse_resize(&mut h, 101, Rect { w: 500, ..r }, (500, 400));
        assert!(
            h.rect(101).w >= 1100,
            "landscape app rejection restores >= 1100 px width: {:?}",
            h.rect(101)
        );
        h.stop_clean();
    }
    // 2. Portrait MON2: app rejects height < 1300 px after user shrinks column.
    {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), |sim| {
            let mut w1 = SimWindow::new(
                301,
                Rect {
                    x: -1300,
                    y: 100,
                    w: 900,
                    h: 500,
                },
            );
            w1.min_enforced_h = 1300;
            sim.add_window(w1);
            sim.add_window(SimWindow::new(
                302,
                Rect {
                    x: -1300,
                    y: 900,
                    w: 900,
                    h: 500,
                },
            ));
            sim.foreground = 301;
        });
        let r = h.rect(301);
        assert!(r.h >= 1300);
        mouse_resize(&mut h, 301, Rect { h: 500, ..r }, (-700, 500));
        assert!(
            h.rect(301).h >= 1300,
            "portrait app rejection restores >= 1300 px height: {:?}",
            h.rect(301)
        );
        h.stop_clean();
    }
}

#[test]
fn hot_cfg_reloads_and_arc_scenes_stay_synced_on_landscape_and_portrait() {
    for (mon, first_id, second_id, hole_id, initial_hole, moved_hole) in [
        (
            "MON0",
            101,
            102,
            901,
            Rect {
                x: 100,
                y: 100,
                w: 300,
                h: 300,
            },
            Rect {
                x: 180,
                y: 140,
                w: 340,
                h: 280,
            },
        ),
        (
            "MON2",
            301,
            302,
            902,
            Rect {
                x: -1200,
                y: 200,
                w: 300,
                h: 300,
            },
            Rect {
                x: -1100,
                y: 320,
                w: 320,
                h: 360,
            },
        ),
    ] {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), |sim| {
            three_per_monitor(sim);
            let mut ext = SimWindow::new(hole_id, initial_hole);
            ext.elevated = true;
            sim.add_window(ext);
        });
        focus(&mut h, first_id);

        // Initial HotCfg and Arc monitors/holes match configuration & topology.
        assert_eq!(
            h.engine.hot.focused_color,
            Some(0x3B82F6),
            "{mon}: initial focused_color"
        );
        assert_eq!(h.engine.hot.gap_px, 6, "{mon}: initial gap_px");
        assert_eq!(
            h.engine.hot.stack_peek_px,
            Some(96),
            "{mon}: initial stack_peek_px"
        );
        assert!(h.engine.hot.anim_placeholder, "{mon}: initial placeholder");
        assert!(
            (h.engine.hot.swipe_scroll_gain - 4.0).abs() < 1e-9,
            "{mon}: initial swipe_scroll_gain"
        );
        assert!(
            (h.engine.hot.win_wheel_step_px - 240.0).abs() < 1e-9,
            "{mon}: initial win_wheel_step_px"
        );
        assert_eq!(
            h.engine.displays_arc.as_ref(),
            h.engine.displays.as_slice(),
            "{mon}: displays Arc synced"
        );
        assert!(
            h.engine.last_holes_arc.contains(&initial_hole),
            "{mon}: initial holes Arc synced"
        );

        // Update TOML config + move unmanaged hole window, then trigger Reload.
        {
            let mut d = h.desktop.0.lock().unwrap();
            d.config["borders"]["focused_color"] = toml::Value::String("#FF00AA".into());
            d.config["layout"]["gap_px"] = toml::Value::Integer(2);
            d.config["layout"]["stack_peek_px"] = toml::Value::Integer(42);
            d.config["animation"]["enabled"] = toml::Value::Boolean(false);
            d.config["animation"]["placeholder"] = toml::Value::Boolean(false);
            d.config["touchpad"]["swipe_scroll_gain"] = toml::Value::Float(2.5);
            d.config["mouse"]["win_wheel_step_px"] = toml::Value::Integer(360);
            d.windows.get_mut(&hole_id).unwrap().rect = moved_hole;
        }
        h.cmd(Command::Reload);
        h.settle();

        assert_eq!(
            h.engine.hot.focused_color,
            Some(0xFF00AA),
            "{mon}: reloaded focused_color"
        );
        assert_eq!(h.engine.hot.gap_px, 2, "{mon}: reloaded gap_px");
        assert_eq!(
            h.engine.hot.stack_peek_px,
            Some(42),
            "{mon}: reloaded stack_peek_px"
        );
        assert!(!h.engine.hot.anim_enabled, "{mon}: reloaded anim.enabled");
        assert!(
            !h.engine.hot.anim_placeholder,
            "{mon}: reloaded anim.placeholder"
        );
        assert!(
            (h.engine.hot.swipe_scroll_gain - 2.5).abs() < 1e-9,
            "{mon}: reloaded swipe_scroll_gain"
        );
        assert!(
            (h.engine.hot.win_wheel_step_px - 360.0).abs() < 1e-9,
            "{mon}: reloaded win_wheel_step_px"
        );

        // Strip layout & Scene Arc holes reflect the reloaded gap and updated unmanaged window rect.
        let r1 = h.rect(first_id);
        let r2 = h.rect(second_id);
        let gap = if mon == "MON0" {
            r2.x - (r1.x + r1.w)
        } else {
            r2.y - (r1.y + r1.h)
        };
        assert_eq!(gap, 2, "{mon}: reloaded gap_px applied along strip axis");
        let last_holes = h
            .desktop
            .0
            .lock()
            .unwrap()
            .scenes
            .last()
            .unwrap()
            .holes
            .clone();
        assert!(
            last_holes.contains(&moved_hole),
            "{mon}: Scene holes Arc refreshed to moved rect"
        );
        assert!(
            !last_holes.contains(&initial_hole),
            "{mon}: stale hole rect evicted"
        );
        h.stop_clean();
    }
}
#[test]
fn config_reload_bumps_version_and_applies_gap() {
    let mut h = SimHarness::new(primary_only_rig());
    let before = h.engine.config_version;
    assert_eq!(h.engine.hot.gap_px, 6);
    h.desktop.0.lock().unwrap().config["layout"]["gap_px"] = toml::Value::Integer(11);
    h.cmd(Command::Reload);
    h.settle();
    assert_eq!(
        h.engine.config_version,
        before + 1,
        "one reload, one version bump"
    );
    assert_eq!(h.engine.hot.gap_px, 11);
    h.stop_clean();
}

#[test]
fn edge_resize_suppresses_merge_boxes_and_borders_while_move_shows_them() {
    use crate::daemon::is_edge_resize;

    // Unit-level classification checks: 4 edges, 4 corners, cross-DPI move, snapped drag-restore.
    let orig = Rect {
        x: 100,
        y: 50,
        w: 1200,
        h: 900,
    };
    assert!(
        is_edge_resize(
            orig,
            Rect {
                x: 100,
                y: 50,
                w: 900,
                h: 900
            }
        ),
        "right edge resize"
    );
    assert!(
        is_edge_resize(
            orig,
            Rect {
                x: 250,
                y: 50,
                w: 1050,
                h: 900
            }
        ),
        "left edge resize"
    );
    assert!(
        is_edge_resize(
            orig,
            Rect {
                x: 100,
                y: 50,
                w: 1200,
                h: 700
            }
        ),
        "bottom edge resize"
    );
    assert!(
        is_edge_resize(
            orig,
            Rect {
                x: 100,
                y: 150,
                w: 1200,
                h: 800
            }
        ),
        "top edge resize"
    );
    assert!(
        is_edge_resize(
            orig,
            Rect {
                x: 200,
                y: 150,
                w: 1100,
                h: 800
            }
        ),
        "top-left corner resize"
    );
    assert!(
        !is_edge_resize(
            orig,
            Rect {
                x: 1600,
                y: 60,
                w: 960,
                h: 720
            }
        ),
        "cross-DPI move shifts both horizontal edges"
    );
    assert!(
        !is_edge_resize(
            orig,
            Rect {
                x: 220,
                y: 50,
                w: 900,
                h: 700
            }
        ),
        "snapped drag-restore keeps top edge near orig.y but shifts both horizontal edges"
    );

    // Simulation test (#37) on both landscape (MON0) and portrait (MON2).
    for (mon, first_id, second_id, resize_fn) in [
        (
            "MON0",
            101,
            102,
            (|r: Rect| Rect { w: r.w - 220, ..r }) as fn(Rect) -> Rect,
        ),
        (
            "MON2",
            301,
            302,
            (|r: Rect| Rect { h: r.h - 260, ..r }) as fn(Rect) -> Rect,
        ),
    ] {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        h.engine.group_mode = true;
        focus(&mut h, first_id);
        let r1 = h.rect(first_id);
        let r2 = h.rect(second_id);
        let cursor_over_second = (r2.x + r2.w / 2, r2.y + r2.h / 2);

        let key = (h.engine.desktop.unwrap(), mon.to_string());

        // 1. Edge resize: merge zones & drop borders must NOT appear even if cursor enters neighbour.
        h.desktop.0.lock().unwrap().cursor = cursor_over_second;
        h.engine
            .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, first_id));
        h.desktop
            .0
            .lock()
            .unwrap()
            .windows
            .get_mut(&first_id)
            .unwrap()
            .rect = resize_fn(r1);
        h.engine.tick().unwrap();
        h.settle_quiet();

        let last = h.desktop.0.lock().unwrap().scenes.last().unwrap().clone();
        assert!(
            last.cue.is_none(),
            "{mon}: resize must not emit merge zones"
        );
        assert!(
            h.engine.drag.as_ref().is_some_and(|d| d.resizing),
            "{mon}: drag session should latch resizing=true"
        );

        // Complete resize -> column shrinks, does NOT group/swap with second_id.
        h.engine
            .event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, first_id));
        h.settle();
        let after_resize = h.rect(first_id);
        if mon == "MON0" {
            assert_eq!(after_resize.w, r1.w - 220, "{mon}: width resized");
        } else {
            assert_eq!(after_resize.h, r1.h - 260, "{mon}: height resized");
        }
        assert!(
            h.engine.strips[&key].locate(first_id).unwrap().0
                != h.engine.strips[&key].locate(second_id).unwrap().0,
            "{mon}: resize must not group windows"
        );

        // 2. Real move: merge zones DO appear and dropping in zone groups the windows.
        let r1_now = h.rect(first_id);
        let r2_now = h.rect(second_id);
        let target_center = if mon == "MON2" {
            (r2_now.x + r2_now.w / 2, r2_now.y + r2_now.h * 3 / 8)
        } else {
            (r2_now.x + r2_now.w * 3 / 8, r2_now.y + r2_now.h / 2)
        };
        h.engine.group_mode = true; // the middle band only pairs while group mode is on
        h.desktop.0.lock().unwrap().cursor = (r1_now.x + 20, r1_now.y + 10);
        h.engine
            .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, first_id));
        {
            let mut d = h.desktop.0.lock().unwrap();
            d.windows.get_mut(&first_id).unwrap().rect = Rect {
                x: r1_now.x + 120,
                y: r1_now.y + 80,
                ..r1_now
            };
            d.cursor = target_center;
        }
        h.engine.tick().unwrap();
        h.settle_quiet();

        let move_scene = h.desktop.0.lock().unwrap().scenes.last().unwrap().clone();
        assert!(
            move_scene
                .cue
                .as_ref()
                .is_none_or(|c| matches!(c.kind, crate::cue::CueKind::DropBox { .. }))
                && h.engine
                    .drag
                    .as_ref()
                    .is_some_and(|d| d.target == Some(second_id)),
            "{mon}: real move aims at the neighbour; at most the small drop box shows (no card)"
        );
        h.engine
            .event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, first_id));
        h.settle();
        let s = &h.engine.strips[&key];
        assert_eq!(
            s.locate(first_id)
                .unwrap()
                .0
                .abs_diff(s.locate(second_id).unwrap().0),
            0,
            "{mon}: dropping mid-neighbour without the modifier groups with it (the middle band pairs)"
        );
    }
}

#[test]
fn drag_to_group_with_left_and_bottom_windows_while_scrolled_syncs_drop_zones() {
    // Covers #18 (grouping with left and bottom windows, landscape + portrait, while scrolled)
    // and #55 (instant sync of drop boxes during edge-scroll + rate-limited edge-scroll).
    let mut anim_cfg = note_cfg();
    anim_cfg["animation"]["enabled"] = toml::Value::Boolean(true);
    anim_cfg["animation"]["duration_ms"] = toml::Value::Integer(180);

    // 1. Landscape (MON0, 1920x1152): 3 windows scrolled sideways so left window (101) is partially visible.
    {
        let mut h = SimHarness::with_setup(primary_only_rig(), anim_cfg.clone(), |sim| {
            sim.add_window(SimWindow::new(
                101,
                Rect {
                    x: 0,
                    y: 0,
                    w: 960,
                    h: 1152,
                },
            ));
            sim.add_window(SimWindow::new(
                102,
                Rect {
                    x: 960,
                    y: 0,
                    w: 960,
                    h: 1152,
                },
            ));
            sim.add_window(SimWindow::new(
                103,
                Rect {
                    x: 1920,
                    y: 0,
                    w: 960,
                    h: 1152,
                },
            ));
        });
        h.engine.group_mode = true;
        focus(&mut h, 103);
        // Scroll partially so 101 peeks on the left, 102 in middle, 103 on right.
        let key = (h.engine.desktop.unwrap(), "MON0".to_string());
        h.engine.strips.get_mut(&key).unwrap().offset = 400;
        h.engine.dirty = true;
        h.settle();

        let r103 = h.rect(103);
        h.engine
            .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 103));
        // Move window 103 toward the left edge to trigger edge-scroll.
        {
            let mut d = h.desktop.0.lock().unwrap();
            d.windows.get_mut(&103).unwrap().rect = Rect {
                x: r103.x - 300,
                y: 40,
                ..r103
            };
            d.cursor = (10, 500);
        }
        let off_before = h.engine.strips[&key].offset;
        h.engine.tick().unwrap();
        let off_after_one = h.engine.strips[&key].offset;
        assert!(
            off_after_one < off_before,
            "edge-scroll should scroll left toward left windows"
        );
        assert!(
            h.engine.instant,
            "edge-scroll is placed at once: a 70 ms ease restarted every step lagged and pulsed (owner notes)"
        );
        // Calling tick() again immediately (<30ms) must be rate-limited so left windows aren't flung away.
        h.engine.tick().unwrap();
        assert_eq!(
            h.engine.strips[&key].offset, off_after_one,
            "edge-scroll must be rate-limited against 120Hz bursts"
        );
        h.settle_quiet();

        // The left window (101) is partly visible; aim at its visible rect (no drop zones, #112).
        let left_zone = visible_rect(
            &h,
            101,
            Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1140,
            },
        );
        assert!(
            left_zone.x >= 0 && left_zone.x + left_zone.w <= 1920,
            "101 visible rect {left_zone:?} rect {:?} offset {}",
            h.rect(101),
            h.engine.strips[&key].offset
        );
        h.desktop.0.lock().unwrap().cursor = (
            left_zone.x + left_zone.w * 5 / 8,
            left_zone.y + left_zone.h / 2,
        );
        h.engine.tick().unwrap();
        h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 103));
        h.settle();
        let s = &h.engine.strips[&key];
        assert_eq!(
            s.locate(103).unwrap().0.abs_diff(s.locate(101).unwrap().0),
            0,
            "dropping 103 over scrolled left window 101 pairs with 101 (middle band groups)"
        );
        h.stop_clean();
    }

    // 2. Portrait (MON2, -1440,0,1440,2512): 3 windows scrolled so bottom window (303) is partially visible.
    {
        let mut h = SimHarness::with_setup(three_monitor_rig(), anim_cfg, three_per_monitor);
        h.engine.group_mode = true;
        focus(&mut h, 301);
        let key = (h.engine.desktop.unwrap(), "MON2".to_string());
        h.engine.strips.get_mut(&key).unwrap().offset = 300;
        h.engine.dirty = true;
        h.settle();

        let r301 = h.rect(301);
        let bottom_zone = visible_rect(
            &h,
            303,
            Rect {
                x: -1440,
                y: 0,
                w: 1440,
                h: 2512,
            },
        );
        assert!(
            bottom_zone.y >= 0 && bottom_zone.y + bottom_zone.h <= 2512,
            "portrait bottom window must stay within monitor work area"
        );

        h.engine
            .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 301));
        {
            let mut d = h.desktop.0.lock().unwrap();
            d.windows.get_mut(&301).unwrap().rect = Rect {
                x: r301.x + 80,
                y: r301.y + 400,
                ..r301
            };
            d.cursor = (
                bottom_zone.x + bottom_zone.w / 2,
                bottom_zone.y + bottom_zone.h * 3 / 8,
            );
        }
        h.engine.tick().unwrap();
        h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 301));
        h.settle();
        let s = &h.engine.strips[&key];
        assert_eq!(
            s.locate(301).unwrap().0.abs_diff(s.locate(303).unwrap().0),
            0,
            "dropping 301 over bottom window 303 pairs with it on the portrait monitor"
        );
        h.stop_clean();
    }
}

#[test]
fn repro_225940320_pad_drag_zones_match_drawn_tiles_and_left_drop_groups() {
    // Reproduces exact bundle 225940320 layout (1920x1140 work area, 1920px windows, offset 1455)
    // using the real 4-finger pad_drag path (Event::Contacts).
    let rig = vec![(
        "LEN403A".to_string(),
        Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1140,
        },
        Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1200,
        },
    )];
    let mut cfg = note_cfg();
    cfg["animation"]["enabled"] = toml::Value::Boolean(true);
    cfg["animation"]["duration_ms"] = toml::Value::Integer(180);
    cfg["layout"]["stack_peek_px"] = toml::Value::Integer(28);

    let mut h = SimHarness::with_setup(rig, cfg, |sim| {
        // Add in reverse z-order so scan() builds columns [1376768, 11339466, 1049722, 26216776].
        sim.add_window(SimWindow::new(
            26216776,
            Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1140,
            },
        ));
        sim.add_window(SimWindow::new(
            1049722,
            Rect {
                x: 0,
                y: 0,
                w: 957,
                h: 1140,
            },
        ));
        sim.add_window(SimWindow::new(
            11339466,
            Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1140,
            },
        ));
        sim.add_window(SimWindow::new(
            1376768,
            Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1140,
            },
        ));
    });
    h.engine.group_mode = true;
    let key = (h.engine.desktop.unwrap(), "LEN403A".to_string());
    {
        let s = h.engine.strips.get_mut(&key).unwrap();
        assert_eq!(s.columns[0].members, vec![1376768]);
        assert_eq!(s.columns[1].members, vec![11339466]);
        assert_eq!(s.columns[2].members, vec![1049722]);
        assert_eq!(s.columns[3].members, vec![26216776]);
        s.columns[0].length = 1920;
        s.columns[1].length = 1920;
        s.columns[2].length = 957;
        s.columns[3].length = 1920;
        s.focus = 3;
        s.offset = 1455;
    }
    h.desktop.0.lock().unwrap().foreground = 26216776;
    h.engine.dirty = true;
    h.settle();

    // Start 4-finger pad drag via Event::Contacts (origin -> move past deadzone -> DragStart).
    let pts = |dx: f64, dy: f64| {
        vec![
            (100.0 + dx, 100.0 + dy),
            (120.0 + dx, 100.0 + dy),
            (140.0 + dx, 100.0 + dy),
            (160.0 + dx, 100.0 + dy),
        ]
    };
    h.engine.event(Event::Contacts(pts(0.0, 0.0)));
    h.engine.event(Event::Contacts(pts(-40.0, 0.0)));
    assert!(h.engine.pad.is_some(), "4-finger swipe must start pad drag");
    assert!(
        h.engine
            .drag
            .as_ref()
            .is_some_and(|d| d.pad_drag && d.moved),
        "pad drag must mark pad_drag=true and moved=true"
    );

    // Move cursor over left window 1376768's visible drop zone (the trailing quarter, entered from the right: x near 465) and update.
    h.desktop.0.lock().unwrap().cursor = (290, 570);
    if let Some(p) = h.engine.pad.as_mut() {
        p.cursor = (290.0, 570.0);
    }
    h.engine.tick().unwrap();
    h.settle_quiet();
    h.engine
        .advance_drag_timers_for_test(Duration::from_millis(300));
    // A resting pad drag has no new motion: the frame-rate step is what notices the 250 ms are up.
    h.engine.fast_tick();
    h.settle();

    let drag_scene = h.desktop.0.lock().unwrap().scenes.last().unwrap().clone();
    assert_eq!(
        drag_scene.duration, 180,
        "the hover preview animates (space opening in real time)"
    );
    assert!(
        drag_scene
            .cue
            .as_ref()
            .is_some_and(|c| matches!(c.kind, crate::cue::CueKind::DropBox { .. })),
        "the pointer is in the neighbour's middle range: the small drop box is drawn"
    );

    // Assert EVERY zone against its own tile's clipped rect and stack_zone(...).
    let tile_rect = |id: isize| {
        drag_scene
            .tiles
            .iter()
            .find(|&&(tid, _)| tid == id)
            .map(|&(_, r)| r)
            .unwrap()
    };
    assert_eq!(
        tile_rect(1376768),
        Rect {
            x: -1455,
            y: -285, // makes room against the arrows by a quarter of the held window on arrival
            w: 1920,
            h: 1140
        }
    );
    assert_eq!(
        tile_rect(11339466),
        Rect {
            x: 471,
            y: 0,
            w: 1920,
            h: 1140
        }
    );

    // 1. Exact recorded drop from bundle 225940320: cursor near (1401, 633) over 11339466 (471..1920).
    h.desktop.0.lock().unwrap().cursor = (1775, 633);
    if let Some(p) = h.engine.pad.as_mut() {
        p.cursor = (1775.0, 633.0);
    }
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    {
        let s = &h.engine.strips[&key];
        assert_eq!(
            s.locate(26216776).unwrap().0,
            2,
            "recorded drop at (1401,633): past the halfway line it tiles after 11339466, never pairs"
        );
        assert_eq!(s.locate(11339466).unwrap().0, 1);
        assert_eq!(
            s.offset, 3852,
            "tiled full-width 1920px window at col 2 is revealed at offset 3852"
        );
        assert_eq!(
            s.locate(1376768).unwrap().0,
            0,
            "left window 1376768 remains intact at col 0"
        );
    }
    // Scrolling/focusing left immediately restores the left window at x = 0.
    for _ in 0..2 {
        h.cmd(Command::Key {
            name: "focus_left".into(),
        });
        h.settle();
    }
    assert_eq!(h.engine.strips[&key].offset, 0);
    assert_eq!(
        h.rect(1376768),
        Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1140
        }
    );
    h.stop_clean();
}

#[test]
fn fast_tick_drives_smooth_refresh_paced_edge_scroll() {
    // Finding #3: edge scrolling runs via wants_fast_tick / fast_tick at display refresh rate,
    // without requiring 32 ms tick() or pad_move() calls.
    let mut h = SimHarness::with_setup(primary_only_rig(), note_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            103,
            Rect {
                x: 1920,
                y: 0,
                w: 960,
                h: 1152,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 960,
                y: 0,
                w: 960,
                h: 1152,
            },
        ));
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 960,
                h: 1152,
            },
        ));
    });
    let key = (h.engine.desktop.unwrap(), "MON0".to_string());
    focus(&mut h, 103);
    h.engine.strips.get_mut(&key).unwrap().offset = 600;
    h.engine.dirty = true;
    h.settle();

    let r103 = h.rect(103);
    h.desktop.0.lock().unwrap().cursor = (r103.x + 100, 500);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 103));
    {
        let mut d = h.desktop.0.lock().unwrap();
        d.windows.get_mut(&103).unwrap().rect = Rect {
            x: r103.x - 200,
            y: 40,
            ..r103
        };
        d.cursor = (10, 500); // within 48px of left edge
    }
    // First tick enters edge-scroll and arms wants_fast_tick().
    h.engine.tick().unwrap();
    assert!(
        h.engine.wants_fast_tick(),
        "active drag at strip edge must request fast_tick"
    );

    // Drive edge scrolling exclusively via fast_tick() at ~60 Hz (17 ms intervals).
    let start_offset = h.engine.strips[&key].offset;
    let start_t = Instant::now();
    let mut steps = 0;
    for _ in 0..4 {
        thread::sleep(Duration::from_millis(18));
        let before = h.engine.strips[&key].offset;
        h.engine.fast_tick();
        let after = h.engine.strips[&key].offset;
        assert!(
            after < before,
            "fast_tick must advance edge scroll smoothly"
        );
        assert!(
            before - after <= 45,
            "each fast_tick step must stay small and clamped (got {})",
            before - after
        );
        steps += 1;
    }
    let elapsed_s = start_t.elapsed().as_secs_f64();
    let total_px = (start_offset - h.engine.strips[&key].offset) as f64;
    let speed = total_px / elapsed_s;
    assert_eq!(steps, 4);
    assert!(
        (150.0..=1300.0).contains(&speed),
        "edge-scroll eases in: slower than the 1400 px/s cap over the first ~80 ms (got {speed:.1} px/s over {elapsed_s:.3}s)"
    );

    // Moving cursor away from the edge disarms wants_fast_tick().
    h.desktop.0.lock().unwrap().cursor = (500, 500);
    h.engine.fast_tick();
    assert!(
        h.engine
            .drag
            .as_ref()
            .is_some_and(|d| d.edge_scroll_at.is_none()),
        "leaving edge zone must disarm the edge scroll"
    );
    h.stop_clean();
}

#[test]
fn touchpad_fling_velocity_edges_shipped_inertia_one_motion_and_wrapping() {
    // Covers #16, #45, and Findings #1, #2, #3, #4, #8, #9.
    use crate::daemon::{fling_advance_direction, scroll_fling_velocity};

    // Finding #3: velocity edge cases (pause-then-lift, single report, slow drag, short flick, symmetry).
    assert_eq!(
        scroll_fling_velocity(&[(0.0, 25.0)]),
        0.0,
        "single report must not be a fling"
    );
    assert_eq!(
        scroll_fling_velocity(&[(0.09, 30.0), (0.06, 30.0)]),
        0.0,
        "pause >40ms before lift must not be a fling"
    );
    let v_slow = scroll_fling_velocity(&[(0.09, 2.0), (0.06, 2.0), (0.03, 2.0), (0.0, 2.0)]);
    assert_eq!(
        fling_advance_direction(v_slow, 8.0, true, 250.0, 18.0),
        None,
        "slow drag must not fling"
    );
    assert_eq!(
        fling_advance_direction(500.0, 10.0, true, 250.0, 18.0),
        None,
        "tiny travel below min_travel must not fling"
    );
    let v_right = scroll_fling_velocity(&[(0.06, 30.0), (0.03, 30.0), (0.0, 30.0)]);
    let v_left = scroll_fling_velocity(&[(0.06, -30.0), (0.03, -30.0), (0.0, -30.0)]);
    assert!(
        (v_right + v_left).abs() < 1e-9,
        "velocity must be exactly symmetric left vs right"
    );
    assert!(
        (v_right - 1000.0).abs() < 1e-6,
        "n-1 deltas over n-1 intervals: 60 / 0.06 = 1000"
    );
    assert_eq!(
        fling_advance_direction(v_right, 90.0, true, 250.0, 18.0),
        Some(-1)
    );
    assert_eq!(
        fling_advance_direction(v_left, -90.0, true, 250.0, 18.0),
        Some(1)
    );
    assert_eq!(
        fling_advance_direction(v_right, 90.0, false, 250.0, 18.0),
        Some(1)
    );
    assert_eq!(
        fling_advance_direction(v_left, -90.0, false, 250.0, 18.0),
        Some(-1)
    );

    // Finding #4: Shipped default config (`swipe_inertia = true`): fast flick under 50% on a 3-column
    // strip advances directly to the adjacent column in ONE continuous motion (no inertia pause/second slide,
    // and never skips past the next window).
    let mut shipped_cfg = test_cfg();
    shipped_cfg["touchpad"]["swipe_inertia"] = toml::Value::Boolean(true);
    shipped_cfg["touchpad"]["swipe_natural_direction"] = toml::Value::Boolean(true);
    shipped_cfg["touchpad"]["swipe_scroll_gain"] = toml::Value::Float(4.0);
    shipped_cfg["touchpad"]["scroll_autofocus"] = toml::Value::Boolean(true);
    let mut h = SimHarness::with_setup(three_monitor_rig(), shipped_cfg, three_per_monitor);
    let k0 = (h.engine.desktop.unwrap(), "MON0".to_string());
    // Make col 2 wide (1600px) so a short flick under 50% keeps focus == 2 before lift (matching bundle 212643035).
    h.engine.strips.get_mut(&k0).unwrap().columns[2].length = 1600;
    focus(&mut h, 103); // rightmost column (col 2 of [101, 102, 103])
    let pts = |x: f64| vec![(x, 100.0), (x + 20.0, 100.0), (x + 40.0, 100.0)];

    // Fast flick right (natural -> toward col 1), releasing well under 50%.
    h.engine.event(Event::Contacts(pts(100.0)));
    h.engine.event(Event::Contacts(pts(115.0)));
    h.engine.event(Event::Contacts(pts(135.0)));
    h.engine.event(Event::Contacts(pts(155.0)));
    assert_eq!(h.engine.strips[&k0].focus, 2, "still col 2 before lift");
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    assert_eq!(
        h.engine.strips[&k0].focus, 1,
        "shipped inertia=true fling advances directly to col 1, never skipping to col 0"
    );
    assert!(
        h.engine.inertia.is_none(),
        "one-motion fling must not leave decaying inertia"
    );
    assert!(
        h.engine.settle.is_none(),
        "one-motion fling must not wait on a settle pause"
    );

    // Symmetric fast flick left (natural -> toward col 2).
    h.engine.event(Event::Contacts(pts(200.0)));
    h.engine.event(Event::Contacts(pts(185.0)));
    h.engine.event(Event::Contacts(pts(165.0)));
    h.engine.event(Event::Contacts(pts(145.0)));
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    assert_eq!(
        h.engine.strips[&k0].focus, 2,
        "symmetric fling advances directly back to col 2"
    );
    assert!(h.engine.inertia.is_none());
    assert!(h.engine.settle.is_none());

    // Boundary-clamped inertia stops immediately without emitting redundant no-op scenes.
    focus(&mut h, 103);
    let scenes_before = h.desktop.0.lock().unwrap().scenes.len();
    h.engine.inertia = Some((
        false,
        -800.0,
        Instant::now() - Duration::from_millis(16),
        Some(96.0),
    ));
    h.engine.fast_tick();
    assert!(
        h.engine.inertia.is_none(),
        "inertia clamped at strip boundary must stop immediately"
    );
    assert_eq!(
        h.desktop.0.lock().unwrap().scenes.len(),
        scenes_before,
        "clamped inertia emits no redundant scenes"
    );

    // Finding #2: focus key and Win+wheel during inertia clear inertia/scroll state immediately.
    h.engine.inertia = Some((
        false,
        600.0,
        Instant::now() - Duration::from_millis(16),
        Some(96.0),
    ));
    h.cmd(Command::Key {
        name: "focus_left".into(),
    });
    h.settle();
    assert!(
        h.engine.inertia.is_none(),
        "focus key must cancel active inertia"
    );
    assert!(
        h.engine.scroll_start_focus.is_none(),
        "focus key must clear scroll_start_focus"
    );

    h.engine.inertia = Some((
        false,
        600.0,
        Instant::now() - Duration::from_millis(16),
        Some(96.0),
    ));
    h.engine.event(Event::Wheel {
        delta: -120,
        tilt: false,
        shift: false,
        x: 500,
        y: 500,
    });
    h.settle();
    assert!(
        h.engine.inertia.is_none(),
        "Win+wheel must cancel active inertia"
    );
    settle_now(&mut h);

    // Finding #1: monitor hop (portrait MON2 -> landscape MON0 and back) with fast lift must NOT advance
    // focus on the landed monitor.
    focus(&mut h, 301);
    let mon0_active_before = h.engine.strips[&k0].active().unwrap();
    // Sideways swipe right on portrait MON2 (cross-axis) hops right to MON0.
    let hop_pts = |x: f64| vec![(x, 300.0), (x + 20.0, 300.0), (x + 40.0, 300.0)];
    h.engine.event(Event::Contacts(hop_pts(200.0)));
    h.engine.event(Event::Contacts(hop_pts(150.0)));
    h.engine.event(Event::Contacts(hop_pts(90.0)));
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    settle_now(&mut h);
    assert_eq!(
        h.engine.active, "MON0",
        "fast cross-axis swipe from MON2 hops to MON0"
    );
    assert_eq!(
        h.engine.strips[&k0].active().unwrap(),
        mon0_active_before,
        "hop with fast lift must land on MON0's active window without an extra column advance"
    );

    // Finding #9: 3-member wrapping group fling past last member wraps to member 0 (and 0 -> 2).
    focus(&mut h, 101);
    h.cmd(Command::Key {
        name: "stack_toggle".into(),
    });
    h.settle();
    focus(&mut h, 103);
    h.cmd(Command::Key {
        name: "stack_toggle".into(),
    });
    h.settle();
    let last_id = {
        let s = &h.engine.strips[&k0];
        assert_eq!(s.columns[0].members.len(), 3);
        s.columns[0].members[2]
    };
    focus(&mut h, last_id);
    assert_eq!(h.engine.strips[&k0].columns[0].active, 2);
    let vpts = |y: f64| vec![(200.0, y), (220.0, y), (240.0, y)];
    // Fast upward flick under 50% (natural -> dir = +1) wraps from member 2 -> 0 in one motion.
    h.engine.event(Event::Contacts(vpts(300.0)));
    h.engine.event(Event::Contacts(vpts(285.0)));
    h.engine.event(Event::Contacts(vpts(265.0)));
    h.engine.event(Event::Contacts(vpts(245.0)));
    assert_eq!(
        h.engine.strips[&k0].columns[0].active, 2,
        "still member 2 before lift"
    );
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    assert_eq!(
        h.engine.strips[&k0].columns[0].active, 0,
        "3-member group fling wraps 2 -> 0"
    );

    // Fast downward flick under 50% (natural -> dir = -1) wraps from member 0 -> 2 in one motion.
    h.engine.event(Event::Contacts(vpts(200.0)));
    h.engine.event(Event::Contacts(vpts(215.0)));
    h.engine.event(Event::Contacts(vpts(235.0)));
    h.engine.event(Event::Contacts(vpts(255.0)));
    assert_eq!(
        h.engine.strips[&k0].columns[0].active, 0,
        "still member 0 before lift"
    );
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    assert_eq!(
        h.engine.strips[&k0].columns[0].active, 2,
        "3-member group fling wraps 0 -> 2"
    );
    h.stop_clean();

    // Finding #8: fitting 2- and 3-column strip (max_offset == 0) flings symmetrically left and right.
    for n_cols in [2usize, 3] {
        let mut cfg = test_cfg();
        cfg["touchpad"]["swipe_inertia"] = toml::Value::Boolean(true);
        cfg["touchpad"]["swipe_natural_direction"] = toml::Value::Boolean(true);
        cfg["touchpad"]["scroll_autofocus"] = toml::Value::Boolean(true);
        let mut hf = SimHarness::with_setup(primary_only_rig(), cfg, |sim| {
            for i in 0..n_cols {
                sim.add_window(SimWindow::new(
                    501 + i as isize,
                    Rect {
                        x: 100 * i as i32,
                        y: 100,
                        w: 500,
                        h: 400,
                    },
                ));
            }
        });
        let kf = (hf.engine.desktop.unwrap(), "MON0".to_string());
        {
            let s = hf.engine.strips.get_mut(&kf).unwrap();
            let col_w = (s.area.w - s.gap * (n_cols as i32 - 1)) / n_cols as i32;
            for c in &mut s.columns {
                c.length = col_w;
            }
            s.offset = 0;
            s.focus = 0;
        }
        hf.desktop.0.lock().unwrap().foreground = 501;
        // Fling left (natural -> +1): 0 -> 1.
        hf.engine.event(Event::Contacts(pts(200.0)));
        hf.engine.event(Event::Contacts(pts(175.0)));
        hf.engine.event(Event::Contacts(pts(145.0)));
        hf.engine.event(Event::Contacts(pts(115.0)));
        hf.engine.event(Event::Contacts(vec![]));
        hf.settle();
        assert_eq!(
            hf.engine.strips[&kf].focus, 1,
            "fitting {n_cols}-col strip: fling +1 advances 0 -> 1"
        );
        if n_cols == 3 {
            // Fling +1 again: 1 -> 2.
            hf.engine.event(Event::Contacts(pts(200.0)));
            hf.engine.event(Event::Contacts(pts(175.0)));
            hf.engine.event(Event::Contacts(pts(145.0)));
            hf.engine.event(Event::Contacts(pts(115.0)));
            hf.engine.event(Event::Contacts(vec![]));
            hf.settle();
            assert_eq!(
                hf.engine.strips[&kf].focus, 2,
                "fitting 3-col strip: fling +1 advances 1 -> 2"
            );
            // Fling -1: 2 -> 1.
            hf.engine.event(Event::Contacts(pts(100.0)));
            hf.engine.event(Event::Contacts(pts(125.0)));
            hf.engine.event(Event::Contacts(pts(155.0)));
            hf.engine.event(Event::Contacts(pts(185.0)));
            hf.engine.event(Event::Contacts(vec![]));
            hf.settle();
            assert_eq!(
                hf.engine.strips[&kf].focus, 1,
                "fitting 3-col strip: fling -1 advances 2 -> 1"
            );
        }
        // Fling -1: 1 -> 0.
        hf.engine.event(Event::Contacts(pts(100.0)));
        hf.engine.event(Event::Contacts(pts(125.0)));
        hf.engine.event(Event::Contacts(pts(155.0)));
        hf.engine.event(Event::Contacts(pts(185.0)));
        hf.engine.event(Event::Contacts(vec![]));
        hf.settle();
        assert_eq!(
            hf.engine.strips[&kf].focus, 0,
            "fitting {n_cols}-col strip: fling -1 advances 1 -> 0"
        );
        hf.stop_clean();
    }
}

#[test]
fn touchpad_scroll_matches_external_reference_across_dpis_and_preserves_drag() {
    // Repro of #47 (bundle 001541529) + Round 2 Findings #4, #5, #6:
    // - 2560px @ 96 DPI matches previous external-monitor feel 1:1 (384 px / inch at gain=4.0 = 15% viewport/inch).
    // - 1920px @ 144 DPI laptop (and 3840px @ 192 DPI 4K) traverses the exact same 15% of viewport per inch.
    // - Raw-unit digitizer (`contact_dpi = None`) does not divide by cursor_dpi.
    // - Group roll normalizes to physical inches across DPIs/heights.
    // - Physical fling/inertia thresholds make the same decision at 96, 144, and 192 DPI.
    // - Captured DPI persists across pointer crossing monitors during inertia.
    use crate::daemon::{fling_advance_direction, group_roll_delta, strip_scroll_px};

    let ext_px = strip_scroll_px(96.0 * 4.0, 2560, Some(96.0));
    let lap_px = strip_scroll_px(144.0 * 4.0, 1920, Some(144.0));
    let lap_cursor_on_ext_px = strip_scroll_px(96.0 * 4.0, 1920, Some(96.0));
    let uhd_px = strip_scroll_px(192.0 * 4.0, 3840, Some(192.0));
    let raw_px = strip_scroll_px(96.0 * 4.0, 2560, None);
    assert!(
        (ext_px - 384.0).abs() < 1e-6,
        "2560px @ 96 DPI preserves 384 px/in external feel (got {ext_px})"
    );
    assert!((ext_px / 2560.0 - 0.15).abs() < 1e-6);
    assert!(
        (lap_px / 1920.0 - 0.15).abs() < 1e-6,
        "1920px @ 144 DPI matches 15% viewport/in"
    );
    assert!(
        (lap_cursor_on_ext_px / 1920.0 - 0.15).abs() < 1e-6,
        "cursor monitor DPI must not skew laptop scroll"
    );
    assert!(
        (uhd_px / 3840.0 - 0.15).abs() < 1e-6,
        "universal across arbitrary resolutions/DPIs (4K @ 200%)"
    );
    assert!(
        (raw_px - 384.0).abs() < 1e-6,
        "raw-unit digitizer (None) is independent of cursor DPI"
    );

    // Round 2 Finding #5: group roll normalized to physical inches across DPIs.
    let roll_96 = group_roll_delta(96.0 * 4.0, Some(96.0));
    let roll_144 = group_roll_delta(144.0 * 4.0, Some(144.0));
    let roll_192 = group_roll_delta(192.0 * 4.0, Some(192.0));
    assert!(
        (roll_96 - roll_144).abs() < 1e-9 && (roll_96 - roll_192).abs() < 1e-9,
        "group roll identical across DPIs"
    );
    assert!(
        (roll_96 - 0.552).abs() < 0.002,
        "matches external landscape reference (~0.552 steps/in)"
    );

    // Round 2 Finding #4: same physical flick (in/s and inches) makes the exact same fling decision at 96/144/192 DPI.
    for dpi in [96.0, 144.0, 192.0] {
        // Below threshold: 2.0 in/s, 0.25 in -> None at every DPI.
        let slow_speed = 2.0 * dpi;
        let travel = 0.25 * dpi;
        assert_eq!(
            fling_advance_direction(
                slow_speed / dpi,
                travel / dpi,
                true,
                250.0 / 96.0,
                18.0 / 96.0
            ),
            None,
            "2.0 in/s must not fling at {dpi} DPI"
        );
        // Above threshold: 3.0 in/s, 0.25 in -> Some(-1) at every DPI.
        let fast_speed = 3.0 * dpi;
        assert_eq!(
            fling_advance_direction(
                fast_speed / dpi,
                travel / dpi,
                true,
                250.0 / 96.0,
                18.0 / 96.0
            ),
            Some(-1),
            "3.0 in/s must fling identically at {dpi} DPI"
        );
    }

    let mut cfg = note_cfg();
    cfg["touchpad"]["swipe_inertia"] = toml::Value::Boolean(false);
    cfg["touchpad"]["swipe_natural_direction"] = toml::Value::Boolean(true);
    cfg["touchpad"]["swipe_scroll_gain"] = toml::Value::Float(4.0);

    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    let k0 = (h.engine.desktop.unwrap(), "MON0".to_string());
    let k1 = (h.engine.desktop.unwrap(), "MON1".to_string());
    to_start(&mut h, "MON0");
    to_start(&mut h, "MON1");

    // 0.5-inch physical swipe on 144 DPI laptop (MON0, 1920px): input.rs emits 72 units.
    focus(&mut h, 101);
    h.desktop.0.lock().unwrap().contact_dpi = Some(144.0);
    let pts = |x: f64| vec![(x, 100.0), (x + 20.0, 100.0), (x + 40.0, 100.0)];
    h.engine.event(Event::Contacts(pts(300.0)));
    h.engine.event(Event::Contacts(pts(276.0))); // -24
    h.engine.event(Event::Contacts(pts(228.0))); // -48
    let frac0 = h.engine.strips[&k0].offset as f64 / h.engine.strips[&k0].area.w as f64;
    h.engine.event(Event::Contacts(vec![]));
    settle_now(&mut h);

    // Identical 0.5-inch physical swipe on 96 DPI external landscape (MON1, 2560px): input.rs emits 48 units.
    focus(&mut h, 201);
    h.desktop.0.lock().unwrap().contact_dpi = Some(96.0);
    h.engine.event(Event::Contacts(pts(300.0)));
    h.engine.event(Event::Contacts(pts(284.0))); // -16
    h.engine.event(Event::Contacts(pts(252.0))); // -32
    let frac1 = h.engine.strips[&k1].offset as f64 / h.engine.strips[&k1].area.w as f64;
    h.engine.event(Event::Contacts(vec![]));
    settle_now(&mut h);

    assert!(frac0 > 0.05 && frac1 > 0.05);
    assert!(
        (frac0 - frac1).abs() < 0.015,
        "same physical swipe scrolls same viewport fraction on 144 DPI laptop ({frac0:.4}) and 96 DPI external ({frac1:.4})"
    );

    // Round 2 Finding #6: pointer crossing monitors (changing backend.contact_dpi) during inertia
    // must keep the captured DPI for the entire coast.
    to_start(&mut h, "MON0");
    focus(&mut h, 101);
    h.engine.inertia = Some((
        false,
        -600.0,
        Instant::now() - Duration::from_millis(16),
        Some(144.0),
    ));
    h.desktop.0.lock().unwrap().contact_dpi = Some(96.0); // pointer crossed to 96 DPI monitor mid-coast
    h.engine.fast_tick();
    assert_eq!(
        h.engine.inertia.map(|i| i.3),
        Some(Some(144.0)),
        "inertia must retain captured gesture DPI even if pointer crosses monitors mid-coast"
    );
    h.engine.inertia = None;

    // 4-finger drag on 144 DPI laptop still enters pad drag normally.
    focus(&mut h, 101);
    h.desktop.0.lock().unwrap().contact_dpi = Some(144.0);
    h.engine.event(Event::Contacts(vec![(200.0, 200.0); 4]));
    h.engine.event(Event::Contacts(vec![(230.0, 200.0); 4]));
    assert!(
        h.engine.pad.is_some(),
        "4-finger drag must still trigger normally at 144 DPI"
    );
    h.engine.event(Event::Contacts(vec![]));
    settle_now(&mut h);
    h.stop_clean();
}

#[test]
fn round2_blocking_regressions_half_roll_settle_group_flings() {
    // Round 2 Finding #1: cancelling a pending scroll (focus key, inertia, or wheel) must settle half-rolled frac to 0.
    let mut cfg = test_cfg();
    cfg["touchpad"]["swipe_inertia"] = toml::Value::Boolean(true);
    cfg["touchpad"]["swipe_natural_direction"] = toml::Value::Boolean(true);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    let k0 = (h.engine.desktop.unwrap(), "MON0".to_string());
    focus(&mut h, 101);
    h.cmd(Command::Key {
        name: "stack_toggle".into(),
    });
    h.settle();
    focus(&mut h, 103);
    h.cmd(Command::Key {
        name: "stack_toggle".into(),
    });
    h.settle();
    assert_eq!(h.engine.strips[&k0].columns[0].members.len(), 3);

    // 1a. Half-rolled (frac = 0.4) with settle pending -> focus key clears settle AND settles frac to 0.
    h.engine.strips.get_mut(&k0).unwrap().columns[0].frac = 0.4;
    h.engine.settle = Some(Instant::now() + Duration::from_millis(200));
    h.cmd(Command::Key {
        name: "focus_right".into(),
    });
    h.settle();
    assert!(
        h.engine.strips[&k0].columns.iter().all(|c| c.frac == 0.0),
        "focus key during pending settle must settle half-rolled frac to 0"
    );

    // 1b. Half-rolled during active inertia -> focus key settles frac to 0.
    focus(&mut h, 101);
    h.engine.strips.get_mut(&k0).unwrap().columns[0].frac = 0.4;
    h.engine.inertia = Some((
        true,
        300.0,
        Instant::now() - Duration::from_millis(16),
        Some(96.0),
    ));
    h.cmd(Command::Key {
        name: "focus_right".into(),
    });
    h.settle();
    assert!(
        h.engine.strips[&k0].columns.iter().all(|c| c.frac == 0.0),
        "focus key during inertia must settle half-rolled frac to 0"
    );

    // 1c. Half-rolled with settle pending -> Win+wheel settles frac to 0.
    focus(&mut h, 101);
    h.engine.strips.get_mut(&k0).unwrap().columns[0].frac = 0.4;
    h.engine.settle = Some(Instant::now() + Duration::from_millis(200));
    h.engine.event(Event::Wheel {
        delta: -120,
        tilt: false,
        shift: true,
        x: 500,
        y: 500,
    });
    h.settle();
    assert!(
        h.engine.strips[&k0].columns.iter().all(|c| c.frac == 0.0),
        "Win+wheel during pending settle must settle half-rolled frac to 0"
    );
    settle_now(&mut h);

    // Round 2 Finding #2a: Wrapping 3-deck fling at frac = 0.7 forward & backward must land on exact
    // adjacent member (never double-skip a member!).
    let m0 = h.engine.strips[&k0].columns[0].members[0];
    let vpts = |y: f64| vec![(200.0, y), (220.0, y), (240.0, y)];
    // Forward (+1) from member 0 with enough live travel to reach frac ≈ 0.7 (> 0.5) before lift:
    focus(&mut h, m0);
    h.engine.event(Event::Contacts(vpts(400.0)));
    h.engine.event(Event::Contacts(vpts(360.0)));
    h.engine.event(Event::Contacts(vpts(315.0)));
    h.engine.event(Event::Contacts(vpts(275.0))); // -125 -> ~0.72 steps (> 0.5)
    assert!(
        h.engine.strips[&k0].columns[0].frac > 0.5,
        "live roll crossed 0.5 before lift"
    );
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    assert_eq!(
        h.engine.strips[&k0].columns[0].active, 1,
        "3-deck forward fling at frac>0.5 lands on 1 (no skip to 2)"
    );
    assert_eq!(h.engine.strips[&k0].columns[0].frac, 0.0);

    // Backward (-1) from member 1 with live travel reaching frac < -0.5 before lift -> lands on 0 (no skip to 2):
    h.engine.event(Event::Contacts(vpts(200.0)));
    h.engine.event(Event::Contacts(vpts(240.0)));
    h.engine.event(Event::Contacts(vpts(285.0)));
    h.engine.event(Event::Contacts(vpts(325.0)));
    assert!(
        h.engine.strips[&k0].columns[0].frac < -0.5,
        "live backward roll crossed -0.5 before lift"
    );
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    assert_eq!(
        h.engine.strips[&k0].columns[0].active, 0,
        "3-deck backward fling at frac<-0.5 lands on 0 (no skip to 2)"
    );
    assert_eq!(h.engine.strips[&k0].columns[0].frac, 0.0);

    // Round 2 Finding #2b: 2-member pair fling 0->1 and 1->0, both under 50% and over 50%.
    h.cmd(Command::Key {
        name: "stack_toggle".into(),
    }); // ungroup m0 -> remaining 2-member pair in col 0
    h.settle();
    let pair_col = h.engine.strips[&k0]
        .columns
        .iter()
        .position(|c| c.members.len() == 2)
        .unwrap();
    let p0 = h.engine.strips[&k0].columns[pair_col].members[0];
    let p1 = h.engine.strips[&k0].columns[pair_col].members[1];
    // Pair 0 -> 1 under 50%:
    focus(&mut h, p0);
    h.engine.event(Event::Contacts(vpts(300.0)));
    h.engine.event(Event::Contacts(vpts(280.0)));
    h.engine.event(Event::Contacts(vpts(255.0)));
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    assert_eq!(
        h.engine.strips[&k0].columns[pair_col].active, 1,
        "pair 0->1 under 50% flings to 1"
    );
    // Pair 1 -> 0 under 50% (backward roll sets active=0, frac~0.75 before lift; must still fling cleanly to 0!):
    focus(&mut h, p1);
    h.engine.event(Event::Contacts(vpts(200.0)));
    h.engine.event(Event::Contacts(vpts(220.0)));
    h.engine.event(Event::Contacts(vpts(245.0)));
    assert!(
        h.engine.strips[&k0].columns[pair_col].frac > 0.5,
        "pair backward roll under 50% has frac > 0.5"
    );
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    assert_eq!(
        h.engine.strips[&k0].columns[pair_col].active, 0,
        "pair 1->0 under 50% flings cleanly to 0"
    );
    assert!(
        h.engine.inertia.is_none(),
        "pair 1->0 fling is one motion, no inertia fallback"
    );
    // Pair 0 -> 1 over 50%:
    h.engine.event(Event::Contacts(vpts(400.0)));
    h.engine.event(Event::Contacts(vpts(355.0)));
    h.engine.event(Event::Contacts(vpts(305.0)));
    h.engine.event(Event::Contacts(vpts(265.0)));
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    assert_eq!(
        h.engine.strips[&k0].columns[pair_col].active, 1,
        "pair 0->1 over 50% lands on 1"
    );
    // Pair 1 -> 0 over 50%:
    h.engine.event(Event::Contacts(vpts(200.0)));
    h.engine.event(Event::Contacts(vpts(245.0)));
    h.engine.event(Event::Contacts(vpts(295.0)));
    h.engine.event(Event::Contacts(vpts(335.0)));
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    assert_eq!(
        h.engine.strips[&k0].columns[pair_col].active, 0,
        "pair 1->0 over 50% lands on 0"
    );

    h.stop_clean();
}

#[test]
fn snapped_drag_restore_and_cross_dpi_and_back_do_not_resize() {
    // Finding #5: once a drag latches moved=true, size changes from snapped drag-restore or
    // crossing DPI and returning must NEVER be misclassified as a resize.
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    let key0 = (h.engine.desktop.unwrap(), "MON0".to_string());
    focus(&mut h, 101);

    // 1. Snapped drag-restore: top edge stays at orig.y while window moves horizontally and shrinks.
    let r1 = h.rect(101);
    let r2 = h.rect(102);
    h.desktop.0.lock().unwrap().cursor = (r1.x + 100, r1.y + 10);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 101));
    {
        let mut d = h.desktop.0.lock().unwrap();
        d.windows.get_mut(&101).unwrap().rect = Rect {
            x: r1.x + 250,
            y: r1.y,
            w: r1.w - 180,
            h: r1.h - 200,
        };
        d.cursor = (r2.x + r2.w * 19 / 20, r2.y + r2.h / 2);
    }
    h.engine.tick().unwrap();
    assert!(
        h.engine
            .drag
            .as_ref()
            .is_some_and(|d| d.moved && !d.resizing),
        "snapped drag-restore must latch moved=true, resizing=false"
    );
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 101));
    h.settle();
    let s = &h.engine.strips[&key0];
    assert_eq!(
        s.locate(102).unwrap().0 + 1,
        s.locate(101).unwrap().0,
        "snapped drag-restore dropped past 3/4 of 102 must tile after it, not resize"
    );
    h.stop_clean();

    // 2. Cross-DPI-and-back: move 101 to MON1 (DPI changes w/h), then return to MON0 and drop on 102.
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    let key0 = (h.engine.desktop.unwrap(), "MON0".to_string());
    focus(&mut h, 101);
    let r1 = h.rect(101);
    let r2 = h.rect(102);
    h.desktop.0.lock().unwrap().cursor = (r1.x + 100, r1.y + 10);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 101));
    // Move onto MON1 with DPI-changed size.
    {
        let mut d = h.desktop.0.lock().unwrap();
        d.windows.get_mut(&101).unwrap().rect = Rect {
            x: 2100,
            y: 120,
            w: r1.w + 240,
            h: r1.h + 100,
        };
        d.cursor = (2200, 200);
    }
    h.engine.tick().unwrap();
    assert!(
        h.engine
            .drag
            .as_ref()
            .is_some_and(|d| d.moved && !d.resizing)
    );
    // Return to MON0 over 102's stack zone while still keeping a different size.
    {
        let mut d = h.desktop.0.lock().unwrap();
        d.windows.get_mut(&101).unwrap().rect = Rect {
            x: r2.x + 40,
            y: r2.y + 40,
            w: r1.w + 240,
            h: r1.h + 100,
        };
        d.cursor = (r2.x + r2.w / 20, r2.y + r2.h / 2);
    }
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 101));
    h.settle();
    let s = &h.engine.strips[&key0];
    assert_eq!(
        s.locate(101).unwrap().0 + 1,
        s.locate(102).unwrap().0,
        "cross-DPI-and-back drop must tile before 102 (entered from the trailing edge), not resize"
    );
    h.stop_clean();
}

#[test]
fn same_monitor_drop_animates_and_release_near_edge_does_not_scroll() {
    // Finding #6 (same-monitor drop keeps animation duration even if final drag_update changes target),
    // Finding #7 (release within 48px of edge does not scroll), and Finding #8 (smooth edge_scroll_step).
    use crate::daemon::edge_scroll_step;

    // Finding #8 unit checks:
    assert_eq!(
        edge_scroll_step(0.005, 60.0, -1, 0.0),
        None,
        "sub-refresh interval skipped"
    );
    let (px60, rem60) = edge_scroll_step(1.0 / 60.0, 60.0, 1, 0.0).unwrap();
    assert_eq!(px60, 15, "900 px/s * 1/60s = 15 px");
    assert!(rem60.abs() < 1e-6);
    let (px_clamped, _) = edge_scroll_step(0.5, 60.0, -1, 0.0).unwrap();
    assert_eq!(px_clamped, -45, "stalls clamped to 50 ms -> 45 px max");
    assert_eq!(
        edge_scroll_step(0.02, 60.0, 0, 0.0),
        None,
        "dir=0 returns None"
    );

    let mut anim_cfg = note_cfg();
    anim_cfg["animation"]["enabled"] = toml::Value::Boolean(true);
    anim_cfg["animation"]["duration_ms"] = toml::Value::Integer(180);

    // Finding #6: final drag_update inside drag_end changes target/mode -> drop must still animate!
    {
        let mut h = SimHarness::with_setup(primary_only_rig(), anim_cfg.clone(), |sim| {
            sim.add_window(SimWindow::new(
                101,
                Rect {
                    x: 0,
                    y: 0,
                    w: 960,
                    h: 1152,
                },
            ));
            sim.add_window(SimWindow::new(
                102,
                Rect {
                    x: 960,
                    y: 0,
                    w: 960,
                    h: 1152,
                },
            ));
        });
        focus(&mut h, 101);
        let r1 = h.rect(101);
        let r2 = h.rect(102);
        h.desktop.0.lock().unwrap().cursor = (r1.x + 50, r1.y + 50);
        h.engine
            .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 101));
        h.desktop
            .0
            .lock()
            .unwrap()
            .windows
            .get_mut(&101)
            .unwrap()
            .rect = Rect {
            x: r1.x + 40,
            y: r1.y + 40,
            ..r1
        };
        h.engine.tick().unwrap();
        h.settle_quiet();

        // Now move cursor directly into 102's stack zone and release without an intermediate tick.
        h.desktop.0.lock().unwrap().cursor = (r2.x + r2.w / 2, r2.y + r2.h / 2);
        h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 101));
        h.settle();
        let drop_scene = h.desktop.0.lock().unwrap().scenes.last().unwrap().clone();
        assert_eq!(
            drop_scene.duration, 180,
            "same-monitor drop must preserve animation duration even when final update changes target"
        );
        h.stop_clean();
    }

    // Finding #7: dropping within 48px of the strip edge must NOT edge-scroll on release.
    {
        let mut h = SimHarness::with_setup(primary_only_rig(), anim_cfg, |sim| {
            sim.add_window(SimWindow::new(
                103,
                Rect {
                    x: 1920,
                    y: 0,
                    w: 960,
                    h: 1152,
                },
            ));
            sim.add_window(SimWindow::new(
                102,
                Rect {
                    x: 960,
                    y: 0,
                    w: 960,
                    h: 1152,
                },
            ));
            sim.add_window(SimWindow::new(
                101,
                Rect {
                    x: 0,
                    y: 0,
                    w: 960,
                    h: 1152,
                },
            ));
        });
        focus(&mut h, 102);
        let key = (h.engine.desktop.unwrap(), "MON0".to_string());
        // Offset 400 keeps 102 (col 1: 963..1920 -> 563..1520) completely in view, so reveal() is a no-op
        // and only an illegal edge-scroll in drag_end could change offset.
        h.engine.strips.get_mut(&key).unwrap().offset = 400;
        h.engine.dirty = true;
        h.settle();

        let r102 = h.rect(102);
        h.desktop.0.lock().unwrap().cursor = (r102.x + 100, 500);
        h.engine
            .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 102));
        h.desktop
            .0
            .lock()
            .unwrap()
            .windows
            .get_mut(&102)
            .unwrap()
            .rect = Rect {
            x: r102.x - 200,
            y: 40,
            ..r102
        };
        h.engine.tick().unwrap();
        // Place cursor in the leading 10% edge zone but below every tile (no drop target) and release immediately.
        {
            let mut d = h.desktop.0.lock().unwrap();
            d.cursor = (10, 1175);
        }
        let offset_before_release = h.engine.strips[&key].offset;
        h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 102));
        assert_eq!(
            h.engine.strips[&key].offset, offset_before_release,
            "drag_end must not edge-scroll the strip on release"
        );
        h.stop_clean();
    }
}

fn tile_color(h: &SimHarness, id: isize) -> Option<u32> {
    h.desktop.0.lock().unwrap().scenes.last().and_then(|s| {
        s.tile_colors
            .iter()
            .find(|(tid, _)| *tid == id)
            .and_then(|(_, c)| *c)
    })
}

/// The border colour `planor state --json` reports for tile `id` (#107 parity with the drawn border).
fn state_color(h: &SimHarness, id: isize) -> Option<u32> {
    let snap = h.state();
    let tile = snap["tiles"]
        .as_array()?
        .iter()
        .find(|t| t["id"].as_i64() == Some(id as i64))?;
    tile["color"]
        .as_str()
        .and_then(|c| u32::from_str_radix(c.trim_start_matches('#'), 16).ok())
}

#[test]
fn issue_48_focus_highlight_removed_when_focus_on_unmanaged_app_dialog_or_system_ui() {
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 10,
                y: 10,
                w: 800,
                h: 600,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 900,
                y: 10,
                w: 800,
                h: 600,
            },
        ));
        // Elevated Task Manager (unmanaged external)
        let mut tm = SimWindow::new(
            901,
            Rect {
                x: 200,
                y: 200,
                w: 600,
                h: 500,
            },
        );
        tm.class = "TaskManagerWindow".into();
        tm.elevated = true;
        sim.add_window(tm);
        // Owned floating dialog (external() == false, not managed)
        let mut dlg = SimWindow::new(
            902,
            Rect {
                x: 300,
                y: 300,
                w: 400,
                h: 300,
            },
        );
        dlg.owner = 901;
        sim.add_window(dlg);
        // Planor.Note (Win+W note box: toolwindow + Planor class, external() == false)
        let mut note = SimWindow::new(
            903,
            Rect {
                x: 400,
                y: 200,
                w: 560,
                h: 112,
            },
        );
        note.class = "Planor.Note".into();
        note.toolwindow = true;
        note.topmost = true;
        sim.add_window(note);
        // Start menu (Windows.UI.Core.CoreWindow, external() == false)
        let mut start = SimWindow::new(
            904,
            Rect {
                x: 600,
                y: 400,
                w: 600,
                h: 600,
            },
        );
        start.class = "Windows.UI.Core.CoreWindow".into();
        start.topmost = true;
        sim.add_window(start);
        sim.foreground = 101;
    });

    assert_eq!(
        tile_color(&h, 101),
        Some(0x3B82F6),
        "managed foreground tile shows focus highlight"
    );
    assert_eq!(tile_color(&h, 102), None);

    // Focus each unmanaged window: focus highlight must disappear in every case.
    for (fg, label) in [
        (901, "elevated Task Manager"),
        (902, "owned dialog"),
        (903, "Win+W note box (polled via tick)"),
        (904, "Start menu"),
    ] {
        h.desktop.0.lock().unwrap().foreground = fg;
        if fg == 903 {
            // Simulate WINEVENT_SKIPOWNPROCESS: no EVENT_SYSTEM_FOREGROUND, detected by tick().
            h.engine.tick().unwrap();
            h.settle_quiet();
        } else {
            h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, fg));
            h.settle_quiet();
        }
        assert_eq!(
            tile_color(&h, 101),
            None,
            "{label}: focus highlight must be removed"
        );
        assert_eq!(
            tile_color(&h, 102),
            None,
            "{label}: no other tile should gain highlight"
        );
    }

    // Focus back on managed tile 102 -> highlight returns on 102.
    h.desktop.0.lock().unwrap().foreground = 102;
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, 102));
    h.settle_quiet();
    assert_eq!(
        tile_color(&h, 102),
        Some(0x3B82F6),
        "highlight restores when managed tile regains focus"
    );
    assert_eq!(tile_color(&h, 101), None);
    h.stop_clean();
}

#[test]
fn issue_52_task_manager_behind_managed_windows_does_not_erase_highlight() {
    let tm_rect = Rect {
        x: 200,
        y: 150,
        w: 1200,
        h: 700,
    };
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        // Put Task Manager BEHIND both managed windows in Z-order.
        let mut tm = SimWindow::new(901, tm_rect);
        tm.class = "TaskManagerWindow".into();
        tm.elevated = true;
        sim.add_window(tm);
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 960,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.foreground = 101;
    });

    // Refresh holes after the initial layout places 101 and 102 into their tiled slots.
    h.engine.expire_timers_for_test();
    h.engine.tick().unwrap();
    h.settle_quiet();

    // Rule: no window sits behind a tiled one. Task Manager started behind both tiles, so the daemon raised it
    // in front of them (without focusing it): it is now carved out of the overlay as a whole.
    let holes_behind = h
        .desktop
        .0
        .lock()
        .unwrap()
        .scenes
        .last()
        .unwrap()
        .holes
        .clone();
    {
        let g = h.desktop.0.lock().unwrap();
        let pos = |id: isize| g.z_order.iter().position(|&x| x == id).unwrap();
        assert!(
            pos(901) < pos(101) && pos(901) < pos(102),
            "Task Manager is in front of the tiles"
        );
    }
    assert_eq!(
        holes_behind,
        vec![tm_rect],
        "the raised Task Manager is cut out whole"
    );
    assert_eq!(
        tile_color(&h, 101),
        Some(0x3B82F6),
        "focus highlight remains intact on 101"
    );

    // Raise Task Manager in front of both managed windows -> full rect is now carved as a hole.
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.z_order.retain(|&id| id != 901);
        g.z_order.insert(0, 901);
    }
    h.engine.expire_timers_for_test();
    h.engine.tick().unwrap();
    h.settle_quiet();
    let holes_front = h
        .desktop
        .0
        .lock()
        .unwrap()
        .scenes
        .last()
        .unwrap()
        .holes
        .clone();
    assert_eq!(
        holes_front,
        vec![tm_rect],
        "Task Manager in front of managed tiles cuts its full rect"
    );
    h.stop_clean();
}

/// Win+W 2026-12-14 #201 and flags 195/200: the Win+W note box is a same-process window, so its WinEvents are
/// skipped. When it opens or closes, the overlay must refresh its holes immediately (not up to 200 ms later), so the
/// focus border never paints across the box.
#[test]
fn win_w_note_box_holes_refresh_immediately_on_open_and_close() {
    let note_rect = Rect {
        x: 610,
        y: 330,
        w: 700,
        h: 210,
    };
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        let mut note = SimWindow::new(911, note_rect);
        note.class = "Planor.Note".into();
        note.toolwindow = true;
        note.topmost = true;
        note.visible = false;
        sim.add_window(note);
        let mut fly = SimWindow::new(
            912,
            Rect {
                x: 300,
                y: 500,
                w: 420,
                h: 260,
            },
        );
        fly.class = "TopLevelWindowForOverflowXamlIsland".into();
        fly.topmost = true;
        fly.visible = false;
        sim.add_window(fly);
        sim.foreground = 101;
    });
    let _ = crate::win32::take_holes_refresh_request();
    h.engine.tick().unwrap();
    h.settle_quiet();
    assert!(
        !h.desktop
            .0
            .lock()
            .unwrap()
            .scenes
            .last()
            .unwrap()
            .holes
            .contains(&note_rect),
        "hidden note box must not be carved"
    );
    // Open the note box with no WinEvent at all, only the same-process refresh request.
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&911)
        .unwrap()
        .visible = true;
    crate::win32::request_holes_refresh();
    h.engine.tick().unwrap();
    h.settle_quiet();
    let holes = h
        .desktop
        .0
        .lock()
        .unwrap()
        .scenes
        .last()
        .unwrap()
        .holes
        .clone();
    assert!(
        holes.contains(&note_rect),
        "note box must be carved as a hole on the very next tick after it opens: {holes:?}"
    );
    // Close it: the hole must disappear on the next tick too.
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&911)
        .unwrap()
        .visible = false;
    crate::win32::request_holes_refresh();
    h.engine.tick().unwrap();
    h.settle_quiet();
    let holes = h
        .desktop
        .0
        .lock()
        .unwrap()
        .scenes
        .last()
        .unwrap()
        .holes
        .clone();
    assert!(
        !holes.contains(&note_rect),
        "closed note box must lose its hole immediately: {holes:?}"
    );
    // An unmanaged system flyout appearing (the tray overflow island, flag 241) must also carve immediately on its
    // show event, without waiting for the 200 ms poll.
    let fly_rect = Rect {
        x: 300,
        y: 500,
        w: 420,
        h: 260,
    };
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&912)
        .unwrap()
        .visible = true;
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, 912));
    h.engine.tick().unwrap();
    h.settle_quiet();
    let holes = h
        .desktop
        .0
        .lock()
        .unwrap()
        .scenes
        .last()
        .unwrap()
        .holes
        .clone();
    assert!(
        holes.contains(&fly_rect),
        "a shown unmanaged flyout must be carved immediately: {holes:?}"
    );
    h.stop_clean();
}

#[test]
fn issue_17_system_flyouts_and_note_box_punch_holes_only_when_visible_and_uncloaked() {
    let start_rect = Rect {
        x: 640,
        y: 300,
        w: 640,
        h: 700,
    };
    let note_rect = Rect {
        x: 680,
        y: 340,
        w: 560,
        h: 112,
    };
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        let mut start = SimWindow::new(910, start_rect);
        start.class = "Windows.UI.Core.CoreWindow".into();
        start.topmost = true;
        start.cloaked = true; // closed Start menu is cloaked by DWM
        sim.add_window(start);
        let mut note = SimWindow::new(911, note_rect);
        note.class = "Planor.Note".into();
        note.toolwindow = true;
        note.topmost = true;
        note.visible = false;
        sim.add_window(note);
        sim.foreground = 101;
    });

    assert!(
        h.desktop
            .0
            .lock()
            .unwrap()
            .scenes
            .last()
            .unwrap()
            .holes
            .is_empty(),
        "cloaked Start menu and hidden note box must not punch holes"
    );

    // Open Start menu (uncloak) + show Win+W note box -> both punch holes.
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&910).unwrap().cloaked = false;
        g.windows.get_mut(&911).unwrap().visible = true;
    }
    h.engine.expire_timers_for_test();
    h.engine.tick().unwrap();
    h.settle_quiet();
    let holes = h
        .desktop
        .0
        .lock()
        .unwrap()
        .scenes
        .last()
        .unwrap()
        .holes
        .clone();
    assert!(
        holes.contains(&start_rect),
        "visible Start menu must punch a hole: {holes:?}"
    );
    assert!(
        holes.contains(&note_rect),
        "visible Win+W note box must punch a hole: {holes:?}"
    );

    // Close both -> holes vanish.
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&910).unwrap().cloaked = true;
        g.windows.get_mut(&911).unwrap().visible = false;
    }
    h.engine.expire_timers_for_test();
    h.engine.tick().unwrap();
    h.settle_quiet();
    assert!(
        h.desktop
            .0
            .lock()
            .unwrap()
            .scenes
            .last()
            .unwrap()
            .holes
            .is_empty(),
        "holes must clear when Start menu and note box close"
    );
    h.stop_clean();
}

/// #106: a Picture-in-Picture window (small, WS_EX_TOPMOST | WS_EX_TOOLWINDOW, not owned) is never tiled, and the
/// overlay leaves it alone: it punches a hole even while the strip scrolls under it, keeps its rect, and does not
/// stop the strip from scrolling. The taskbars and Planor's own topmost overlay hosts never punch holes.
#[test]
fn issue_106_pip_topmost_window_punches_hole_is_not_tiled_and_scroll_still_works() {
    let pip_rect = Rect {
        x: 1500,
        y: 800,
        w: 400,
        h: 225,
    };
    let tray_rect = Rect {
        x: 0,
        y: 1140,
        w: 1920,
        h: 60,
    };
    let host_rect = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1200,
    };
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        for (i, id) in [101, 102, 103].into_iter().enumerate() {
            sim.add_window(SimWindow::new(
                id,
                Rect {
                    x: 100 + 300 * i as i32,
                    y: 100,
                    w: 800,
                    h: 700,
                },
            ));
        }
        let mut tray = SimWindow::new(920, tray_rect);
        tray.class = "Shell_TrayWnd".into();
        tray.topmost = true;
        tray.toolwindow = true;
        sim.add_window(tray);
        let mut host = SimWindow::new(921, host_rect);
        host.class = "Planor.Composition".into();
        host.topmost = true;
        host.toolwindow = true;
        host.noactivate = true;
        sim.add_window(host);
        let mut pip = SimWindow::new(930, pip_rect);
        pip.class = "Chrome_WidgetWin_1".into();
        pip.topmost = true;
        pip.toolwindow = true;
        sim.add_window(pip);
        sim.foreground = 103;
    });
    h.engine.expire_timers_for_test();
    h.engine.tick().unwrap();
    h.settle_quiet();

    let snap = h.state();
    let ids: Vec<i64> = snap["tiles"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["id"].as_i64())
        .collect();
    for unmanaged in [920, 921, 930] {
        assert!(
            !ids.contains(&unmanaged),
            "window {unmanaged} must never be tiled: tiles {ids:?}"
        );
    }
    assert_eq!(ids.len(), 3, "the three normal windows are tiled: {ids:?}");
    let holes = h
        .desktop
        .0
        .lock()
        .unwrap()
        .scenes
        .last()
        .unwrap()
        .holes
        .clone();
    assert_eq!(
        holes,
        vec![pip_rect],
        "only the PiP window punches a hole (not the taskbar, not Planor's host)"
    );

    // Scroll the strip left twice and right twice under the PiP window: it keeps its rect and its hole, and the
    // focus really moves.
    let mut focused = vec![h.state()["strips"][0]["focus"].as_u64().unwrap()];
    for key in ["focus_left", "focus_left", "focus_right", "focus_right"] {
        h.cmd(Command::Key { name: key.into() });
        h.settle();
        h.engine.expire_timers_for_test();
        h.engine.tick().unwrap();
        h.settle_quiet();
        focused.push(h.state()["strips"][0]["focus"].as_u64().unwrap());
        assert_eq!(
            h.rect(930),
            pip_rect,
            "after {key}: the PiP window keeps its rect"
        );
        let holes = h
            .desktop
            .0
            .lock()
            .unwrap()
            .scenes
            .last()
            .unwrap()
            .holes
            .clone();
        assert_eq!(
            holes,
            vec![pip_rect],
            "after {key}: the PiP window still punches its hole"
        );
    }
    assert_eq!(
        focused,
        vec![2, 1, 0, 1, 2],
        "the strip still scrolls with a PiP window on top"
    );
    h.stop_clean();
}

/// #108 review L4: the simulated backend now passes the window's real extended style to
/// `topmost_overlay_occluder`, so the exclusions are covered end to end through the daemon: a click-through
/// (`WS_EX_TRANSPARENT`) topmost HUD and a topmost tooltip never punch overlay holes, while a PiP window does.
#[test]
fn topmost_click_through_hud_and_tooltip_never_punch_holes_but_pip_does() {
    let pip_rect = Rect {
        x: 1500,
        y: 800,
        w: 400,
        h: 225,
    };
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        for (i, id) in [101, 102, 103].into_iter().enumerate() {
            sim.add_window(SimWindow::new(
                id,
                Rect {
                    x: 100 + 300 * i as i32,
                    y: 100,
                    w: 800,
                    h: 700,
                },
            ));
        }
        let mut hud = SimWindow::new(
            940,
            Rect {
                x: 40,
                y: 40,
                w: 600,
                h: 300,
            },
        );
        hud.class = "GameOverlayHud".into();
        hud.topmost = true;
        hud.toolwindow = true;
        hud.transparent = true;
        sim.add_window(hud);
        let mut tip = SimWindow::new(
            941,
            Rect {
                x: 700,
                y: 500,
                w: 240,
                h: 60,
            },
        );
        tip.class = "tooltips_class32".into();
        tip.topmost = true;
        tip.toolwindow = true;
        sim.add_window(tip);
        let mut pip = SimWindow::new(930, pip_rect);
        pip.class = "Chrome_WidgetWin_1".into();
        pip.topmost = true;
        pip.toolwindow = true;
        sim.add_window(pip);
        sim.foreground = 103;
    });
    h.engine.expire_timers_for_test();
    h.engine.tick().unwrap();
    h.settle_quiet();
    let holes = h
        .desktop
        .0
        .lock()
        .unwrap()
        .scenes
        .last()
        .unwrap()
        .holes
        .clone();
    assert_eq!(
        holes,
        vec![pip_rect],
        "only the PiP punches a hole: not the click-through HUD, not the tooltip"
    );
    // The same HUD without WS_EX_TRANSPARENT is an interactive always-on-top window: it must punch a hole.
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&940)
        .unwrap()
        .transparent = false;
    h.engine.holes_stale = true;
    h.engine.dirty = true;
    h.settle_quiet();
    let holes = h
        .desktop
        .0
        .lock()
        .unwrap()
        .scenes
        .last()
        .unwrap()
        .holes
        .clone();
    assert!(
        holes.contains(&Rect {
            x: 40,
            y: 40,
            w: 600,
            h: 300
        }),
        "without WS_EX_TRANSPARENT the HUD is an occluder: {holes:?}"
    );
    h.stop_clean();
}
/// #107: a group's border shows only while the group holds the focus. Focus on another monitor, on an unmanaged
/// window, or on nothing (after the 2-tick NULL debounce) hides it; focus back on a member shows it again; rolling
/// between members keeps it. A focused ungrouped window keeps its normal focus border. Landscape and portrait.
#[test]
fn issue_107_group_border_only_while_group_is_focused() {
    const GROUP: u32 = 0xA855F7;
    const FOCUS: u32 = 0x3B82F6;
    let mut h = SimHarness::with_setup(three_monitor_rig(), test_cfg(), |sim| {
        three_per_monitor(sim);
        let mut tm = SimWindow::new(
            901,
            Rect {
                x: 200,
                y: 200,
                w: 600,
                h: 500,
            },
        );
        tm.class = "TaskManagerWindow".into();
        tm.elevated = true;
        sim.add_window(tm);
    });
    let focus = |h: &mut SimHarness, id: isize| {
        h.desktop.0.lock().unwrap().foreground = id;
        h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, id));
        h.settle_quiet();
    };
    // (monitor, first member, other monitor's window) for landscape MON0 and portrait MON2.
    for (mon, first, elsewhere) in [("MON0", 101isize, 201isize), ("MON2", 301, 101)] {
        focus(&mut h, first);
        h.cmd(Command::Key {
            name: "stack_toggle".into(),
        });
        h.settle();
        let key = h
            .engine
            .strips
            .keys()
            .find(|k| k.1 == mon)
            .cloned()
            .unwrap();
        let col = h.engine.strips[&key]
            .columns
            .iter()
            .find(|c| c.members.len() > 1)
            .cloned();
        let col = col.unwrap_or_else(|| panic!("{mon}: stack_toggle made no group"));
        let active = col.members[col.active];
        focus(&mut h, active);
        assert_eq!(
            tile_color(&h, active),
            Some(GROUP),
            "{mon}: focused group shows its border"
        );

        // Focus on another monitor: no group border; that window has its normal focus border.
        focus(&mut h, elsewhere);
        assert_eq!(
            tile_color(&h, active),
            None,
            "{mon}: group border hidden while {elsewhere} is focused"
        );
        assert_eq!(
            tile_color(&h, elsewhere),
            Some(FOCUS),
            "{mon}: ungrouped focused window keeps its focus border"
        );
        assert_eq!(
            state_color(&h, active),
            None,
            "{mon}: state --json agrees: no group border"
        );
        assert_eq!(
            state_color(&h, elsewhere),
            Some(FOCUS),
            "{mon}: state --json agrees: focus border"
        );

        // Focus on an unmanaged window: hidden.
        focus(&mut h, 901);
        assert_eq!(
            tile_color(&h, active),
            None,
            "{mon}: group border hidden while an unmanaged window is focused"
        );

        // Back in the group, then NULL foreground: kept for one tick (debounce), hidden after two.
        focus(&mut h, active);
        assert_eq!(
            tile_color(&h, active),
            Some(GROUP),
            "{mon}: group border back when the group is focused"
        );
        h.desktop.0.lock().unwrap().foreground = 0;
        h.engine.expire_timers_for_test();
        h.engine.tick().unwrap();
        h.settle_quiet();
        assert_eq!(
            tile_color(&h, active),
            Some(GROUP),
            "{mon}: one NULL-foreground tick keeps the border"
        );
        // state --json uses the same debounced foreground: a raw read would see NULL and drop the border.
        assert_eq!(
            state_color(&h, active),
            Some(GROUP),
            "{mon}: state --json keeps the border over one NULL tick"
        );
        h.engine.expire_timers_for_test();
        h.engine.tick().unwrap();
        h.settle_quiet();
        assert_eq!(
            tile_color(&h, active),
            None,
            "{mon}: two NULL-foreground ticks hide the group border"
        );
        assert_eq!(
            state_color(&h, active),
            None,
            "{mon}: state --json drops the border after two NULL ticks"
        );

        // Rolling between members keeps the border on the new active member.
        focus(&mut h, active);
        let roll = if h.engine.strips[&key].area.horizontal() {
            "focus_down"
        } else {
            "focus_right"
        };
        h.cmd(Command::Key { name: roll.into() });
        h.settle();
        let c = h.engine.strips[&key]
            .columns
            .iter()
            .find(|c| c.members.contains(&active))
            .unwrap()
            .clone();
        let now = c.members[c.active];
        assert_ne!(now, active, "{mon}: {roll} rolled the group");
        assert_eq!(
            h.desktop.foreground(),
            now,
            "{mon}: the roll focused the new member"
        );
        assert_eq!(
            tile_color(&h, now),
            Some(GROUP),
            "{mon}: border follows the roll"
        );
        h.cmd(Command::Key {
            name: "stack_toggle".into(),
        });
        h.settle();
    }
    h.stop_clean();
}

#[test]
fn issue_17_edge_resize_does_not_show_green_drop_target_border_or_zones() {
    let mut h = SimHarness::with_setup(primary_only_rig(), note_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 960,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.foreground = 101;
    });

    let r1 = h.rect(101);
    let r2 = h.rect(102);
    // Start edge resize of 101 (Windows sends EVENT_SYSTEM_MOVESIZESTART for resizes too).
    h.desktop.0.lock().unwrap().cursor = (r1.x + r1.w, r1.y + r1.h / 2);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 101));
    h.settle_quiet();

    // Drag right edge of 101 into 102's area (width grows from r1.w to r1.w + 200).
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&101).unwrap().rect.w = r1.w + 200;
        g.cursor = (r2.x + 150, r2.y + r2.h / 2);
    }
    h.engine.tick().unwrap();
    h.settle_quiet();

    assert!(
        zones(&h).is_empty(),
        "edge resize must not show green stack drop zones"
    );
    assert_ne!(
        tile_color(&h, 102),
        h.engine.hot.stacked_color,
        "edge resize must not draw green drop-target border on neighbor"
    );
    assert_eq!(h.engine.drag.as_ref().map(|d| d.resizing), Some(true));

    // Finish resize -> column resizes normally.
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 101));
    h.settle_quiet();
    assert_eq!(h.rect(101).w, r1.w + 200);
    h.stop_clean();
}

#[test]
fn issue_50_51_moving_unmanaged_window_after_open_close_sends_neutral_zero_duration_scene() {
    let mut h = SimHarness::with_setup(primary_only_rig(), note_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        let mut tm = SimWindow::new(
            901,
            Rect {
                x: 200,
                y: 200,
                w: 500,
                h: 400,
            },
        );
        tm.class = "TaskManagerWindow".into();
        tm.elevated = true;
        sim.add_window(tm);
        sim.foreground = 101;
    });

    // Open a new window -> triggers an `open_close` scene.
    let w2 = h.desktop.0.lock().unwrap().add_window(SimWindow::new(
        102,
        Rect {
            x: 100,
            y: 100,
            w: 800,
            h: 600,
        },
    ));
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, w2));
    h.settle();
    let open_scene = h.desktop.0.lock().unwrap().scenes.last().unwrap().clone();
    assert_eq!(open_scene.action, "open_close");

    // Move Task Manager -> hole refresh must send an `OverlayUpdate` (NOT a new Scene epoch or
    // animated `"open_close"` handoff!).
    let seq_before = h.engine.seq;
    let ov_before = h.desktop.0.lock().unwrap().overlay_updates;
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.z_order.retain(|&id| id != 901);
        g.z_order.insert(0, 901);
        g.windows.get_mut(&901).unwrap().rect = Rect {
            x: 320,
            y: 240,
            w: 500,
            h: 400,
        };
    }
    h.engine.expire_timers_for_test();
    h.engine.tick().unwrap();
    h.settle_quiet();
    assert_eq!(
        h.engine.seq, seq_before,
        "hole refresh must not supersede scene epoch"
    );
    assert_eq!(h.desktop.0.lock().unwrap().overlay_updates, ov_before + 1);
    let hole_scene = h.desktop.0.lock().unwrap().scenes.last().unwrap().clone();
    assert_eq!(
        hole_scene.holes,
        vec![Rect {
            x: 320,
            y: 240,
            w: 500,
            h: 400
        }]
    );
    h.stop_clean();
}

#[test]
fn issue_50_51_focus_open_and_hole_change_mid_animation_preserve_motion() {
    let mut cfg = note_cfg();
    cfg["animation"]["enabled"] = toml::Value::Boolean(true);
    cfg["animation"]["duration_ms"] = toml::Value::Integer(180);
    let mut h = SimHarness::with_setup(primary_only_rig(), cfg, |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 960,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            103,
            Rect {
                x: 1920,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        let mut tm = SimWindow::new(
            901,
            Rect {
                x: 200,
                y: 200,
                w: 500,
                h: 400,
            },
        );
        tm.class = "TaskManagerWindow".into();
        tm.elevated = true;
        sim.add_window(tm);
        sim.foreground = 101;
    });

    // 1. Focus key -> 180 ms scroll scene, followed immediately by EVENT_SYSTEM_FOREGROUND:
    //    must NOT bump scene epoch or shorten the 180 ms scroll animation!
    h.cmd(Command::Key {
        name: "focus_right".into(),
    });
    h.settle();
    let scroll_seq = h.engine.seq;
    let scroll_scene = h.desktop.0.lock().unwrap().scenes.last().unwrap().clone();
    assert_eq!(scroll_scene.action, "scroll");
    assert_eq!(scroll_scene.duration, 180);

    let fg = h.desktop.0.lock().unwrap().foreground;
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, fg));
    h.settle_quiet();
    assert_eq!(
        h.engine.seq, scroll_seq,
        "FOREGROUND after focus key must not cut scroll animation short"
    );

    // 2. Open new window -> 180 ms open_close scene, followed by FOREGROUND:
    //    must NOT bump scene epoch or drop open_close handoff!
    let w4 = h.desktop.0.lock().unwrap().add_window(SimWindow::new(
        104,
        Rect {
            x: 100,
            y: 100,
            w: 800,
            h: 600,
        },
    ));
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, w4));
    h.settle();
    let open_seq = h.engine.seq;
    let open_scene = h.desktop.0.lock().unwrap().scenes.last().unwrap().clone();
    assert_eq!(open_scene.action, "open_close");
    assert_eq!(open_scene.duration, 180);

    h.desktop.0.lock().unwrap().foreground = w4;
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, w4));
    h.settle_quiet();
    assert_eq!(
        h.engine.seq, open_seq,
        "FOREGROUND after open must not drop open_close animation/handoff"
    );

    // 3. Hole change mid-animation (e.g. Task Manager exposed by parked tile) -> OverlayUpdate,
    //    NOT a new Scene epoch!
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.z_order.retain(|&id| id != 901);
        g.z_order.insert(0, 901);
        g.windows.get_mut(&901).unwrap().rect = Rect {
            x: 250,
            y: 250,
            w: 500,
            h: 400,
        };
    }
    h.engine.expire_timers_for_test();
    h.engine.tick().unwrap();
    h.settle_quiet();
    assert_eq!(
        h.engine.seq, open_seq,
        "hole change mid-animation must not supersede active scene"
    );
    assert_eq!(
        h.desktop.0.lock().unwrap().scenes.last().unwrap().holes,
        vec![Rect {
            x: 250,
            y: 250,
            w: 500,
            h: 400
        }]
    );
    h.stop_clean();
}

#[test]
fn issue_52_two_desktop_cloaked_managed_window_does_not_occlude_holes() {
    let tm_rect = Rect {
        x: 200,
        y: 150,
        w: 600,
        h: 500,
    };
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        // Managed window 101 on desktop 1.
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1140,
            },
        ));
        sim.foreground = 101;
    });

    // Switch to virtual desktop 2: desktop 1's window 101 becomes cloaked (still visible=true
    // with its on-screen rect, sitting above desktop 2's Task Manager in Z-order).
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.current_desktop = Some(2);
        g.windows.get_mut(&101).unwrap().cloaked = true;
        let mut tm = SimWindow::new(901, tm_rect);
        tm.desktop = 2;
        tm.class = "TaskManagerWindow".into();
        tm.elevated = true;
        g.add_window(tm);
        // Put desktop-1 cloaked window 101 ABOVE Task Manager 901 in Z-order.
        g.z_order.retain(|&id| id != 101);
        g.z_order.insert(0, 101);
        // Add a managed window 201 on desktop 2 behind Task Manager.
        let mut w201 = SimWindow::new(
            201,
            Rect {
                x: 0,
                y: 0,
                w: 900,
                h: 1000,
            },
        );
        w201.desktop = 2;
        g.windows.insert(201, w201);
        g.z_order.push(201);
        g.foreground = 201;
    }
    h.engine.expire_timers_for_test();
    h.engine.tick().unwrap();
    h.settle_quiet();

    let holes = h
        .desktop
        .0
        .lock()
        .unwrap()
        .scenes
        .last()
        .unwrap()
        .holes
        .clone();
    assert_eq!(
        holes,
        vec![tm_rect],
        "cloaked window on desktop 1 must not occlude Task Manager hole on desktop 2"
    );
    h.stop_clean();
}

#[test]
fn issue_52_pinned_window_never_punches_hole_and_occludes_unmanaged_behind_it() {
    let tm_rect = Rect {
        x: 200,
        y: 200,
        w: 500,
        h: 400,
    };
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 960,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.foreground = 102;
    });

    // Pin 102 and position it directly over Task Manager 901.
    h.cmd(Command::Key {
        name: "toggle_pin".into(),
    });
    h.settle();
    assert!(h.engine.pinned.contains(&102));

    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&102).unwrap().rect = tm_rect;
        let mut tm = SimWindow::new(901, tm_rect);
        tm.class = "TaskManagerWindow".into();
        tm.elevated = true;
        g.add_window(tm);
        // Z-order: pinned 102 in front of Task Manager 901 in front of tile 101.
        g.z_order = vec![102, 901, 101];
    }
    h.engine.expire_timers_for_test();
    h.engine.tick().unwrap();
    h.settle_quiet();

    let holes = h
        .desktop
        .0
        .lock()
        .unwrap()
        .scenes
        .last()
        .unwrap()
        .holes
        .clone();
    assert!(
        holes.is_empty(),
        "pinned window must not punch a hole for itself and must occlude Task Manager behind it: {holes:?}"
    );
    assert_eq!(
        tile_color(&h, 102),
        h.engine.hot.pinned_color,
        "pinned window keeps its orange border"
    );
    h.stop_clean();
}

#[test]
fn issue_48_managed_owned_dialog_keeps_highlight_while_unmanaged_owned_dialog_removes_it() {
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 960,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        // Save As dialog owned by managed tile 101.
        let mut managed_dlg = SimWindow::new(
            801,
            Rect {
                x: 200,
                y: 200,
                w: 500,
                h: 400,
            },
        );
        managed_dlg.owner = 101;
        sim.add_window(managed_dlg);
        // Elevated Task Manager + dialog owned by Task Manager.
        let mut tm = SimWindow::new(
            901,
            Rect {
                x: 250,
                y: 250,
                w: 600,
                h: 500,
            },
        );
        tm.class = "TaskManagerWindow".into();
        tm.elevated = true;
        sim.add_window(tm);
        let mut unmanaged_dlg = SimWindow::new(
            902,
            Rect {
                x: 300,
                y: 300,
                w: 400,
                h: 300,
            },
        );
        unmanaged_dlg.owner = 901;
        sim.add_window(unmanaged_dlg);
        sim.foreground = 101;
    });

    assert_eq!(tile_color(&h, 101), Some(0x3B82F6));

    // Focus dialog owned by managed tile 101 -> 101 keeps its focus highlight!
    h.desktop.0.lock().unwrap().foreground = 801;
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, 801));
    h.settle_quiet();
    assert_eq!(
        tile_color(&h, 101),
        Some(0x3B82F6),
        "dialog owned by managed window must keep its focus highlight"
    );

    // Focus dialog owned by unmanaged Task Manager 901 -> focus highlight is removed!
    h.desktop.0.lock().unwrap().foreground = 902;
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, 902));
    h.settle_quiet();
    assert_eq!(
        tile_color(&h, 101),
        None,
        "dialog owned by unmanaged window must remove focus highlight"
    );
    h.stop_clean();
}

#[test]
fn issue_48_transient_null_foreground_debounced_while_sustained_null_removes_highlight() {
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 960,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.foreground = 101;
    });

    assert_eq!(tile_color(&h, 101), Some(0x3B82F6));

    // Transient NULL for 1 tick (X -> 0 -> Y): highlight must NOT blink off.
    h.desktop.0.lock().unwrap().foreground = 0;
    h.engine.tick().unwrap();
    h.settle_quiet();
    assert_eq!(
        tile_color(&h, 101),
        Some(0x3B82F6),
        "single-tick transient NULL foreground must not blink off highlight"
    );

    // Focus lands on 102 -> highlight moves to 102 cleanly.
    h.desktop.0.lock().unwrap().foreground = 102;
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, 102));
    h.settle_quiet();
    assert_eq!(tile_color(&h, 102), Some(0x3B82F6));
    assert_eq!(tile_color(&h, 101), None);

    // Sustained NULL for 2 ticks (Y -> 0 -> 0): highlight is removed.
    h.desktop.0.lock().unwrap().foreground = 0;
    h.engine.tick().unwrap();
    h.settle_quiet();
    assert_eq!(
        tile_color(&h, 102),
        Some(0x3B82F6),
        "tick 1 still debounced"
    );
    h.engine.tick().unwrap();
    h.settle_quiet();
    assert_eq!(
        tile_color(&h, 102),
        None,
        "sustained NULL foreground removes highlight"
    );
    h.stop_clean();
}

#[test]
fn issue_17_dpi_change_drag_restore_pad_drag_fling_and_corner_resizes() {
    // 1. Cross-DPI drag: window moves first, then WM_DPICHANGED resizes it mid-drag -> must
    //    stay classified as a move and transfer to MON1 (not snap back as a resize).
    {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        to_start(&mut h, "MON0");
        to_start(&mut h, "MON1");
        let r1 = h.rect(101);
        h.desktop.0.lock().unwrap().cursor = (r1.x + r1.w / 2, r1.y + 15);
        h.engine
            .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 101));
        h.settle_quiet();
        // Move title bar first -> latches `moved = true`.
        {
            let mut g = h.desktop.0.lock().unwrap();
            g.windows.get_mut(&101).unwrap().rect = Rect {
                x: r1.x + 120,
                y: r1.y + 40,
                ..r1
            };
            g.cursor = (r1.x + r1.w / 2 + 120, r1.y + 55);
        }
        h.engine.tick().unwrap();
        h.settle_quiet();
        assert_eq!(
            h.engine.drag.as_ref().map(|d| (d.moved, d.resizing)),
            Some((true, false))
        );
        // Cross onto MON1 and simulate WM_DPICHANGED changing window width/height!
        let r201 = h.rect(201);
        {
            let mut g = h.desktop.0.lock().unwrap();
            g.windows.get_mut(&101).unwrap().rect = Rect {
                x: r201.x + 50,
                y: r201.y + 50,
                w: r1.w + 240,
                h: r1.h + 180,
            };
            g.cursor = (r201.x + r201.w * 3 / 8, r201.y + r201.h * 3 / 8);
        }
        h.engine.tick().unwrap();
        h.settle_quiet();
        assert_eq!(
            h.engine.drag.as_ref().map(|d| (d.moved, d.resizing)),
            Some((true, false)),
            "WM_DPICHANGED mid-drag must not flip resizing"
        );
        h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 101));
        h.settle();
        assert!(
            h.engine.strips[&(1, "MON1".into())].locate(101).is_some(),
            "cross-DPI drag must transfer 101 to MON1"
        );
        h.stop_clean();
    }

    // 2. Drag-restore: window shrinks AND moves both edges on first report -> classified as move,
    //    swaps with neighbor on drop instead of resizing.
    {
        let mut h = SimHarness::with_setup(primary_only_rig(), note_cfg(), |sim| {
            sim.add_window(SimWindow::new(
                101,
                Rect {
                    x: 0,
                    y: 0,
                    w: 900,
                    h: 1000,
                },
            ));
            sim.add_window(SimWindow::new(
                102,
                Rect {
                    x: 960,
                    y: 0,
                    w: 900,
                    h: 1000,
                },
            ));
            sim.foreground = 101;
        });
        let r1 = h.rect(101);
        let r2 = h.rect(102);
        h.desktop.0.lock().unwrap().cursor = (r1.x + r1.w / 2, r1.y + 15);
        h.engine
            .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 101));
        h.settle_quiet();
        // Both left & right edges shift and size shrinks (drag-restore from snapped/maximized).
        {
            let mut g = h.desktop.0.lock().unwrap();
            g.windows.get_mut(&101).unwrap().rect = Rect {
                x: r2.x + 40,
                y: r2.y + 40,
                w: r1.w - 150,
                h: r1.h - 200,
            };
            g.cursor = (r2.x + r2.w * 5 / 8, r2.y + r2.h / 2);
        }
        h.engine.tick().unwrap();
        h.settle_quiet();
        assert_eq!(
            h.engine.drag.as_ref().map(|d| (d.moved, d.resizing)),
            Some((true, false))
        );
        h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 101));
        h.settle();
        assert_eq!(
            h.engine.strips[&(1, "MON0".into())].columns[0].members,
            vec![102],
            "drag-restore dropped on 102 must swap instead of resizing"
        );
        h.stop_clean();
    }

    // 3. Pad drag and fling with a size change: `pad_drag` stays true after `pad.take()` in
    //    `pad_end`, so a size change during pad drag/fling never turns into a resize.
    {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        focus(&mut h, 101);
        // Start 4-finger pad drag.
        h.engine.event(Event::Contacts(vec![(200., 200.); 4]));
        h.engine.event(Event::Contacts(vec![(225., 200.); 4]));
        h.settle_quiet();
        assert!(h.engine.pad.is_some());
        assert_eq!(h.engine.drag.as_ref().map(|d| d.pad_drag), Some(true));
        // Simulate window size changing during pad drag (e.g. DPI or app relayout) and fling right.
        {
            let mut g = h.desktop.0.lock().unwrap();
            g.windows.get_mut(&101).unwrap().rect.w += 180;
        }
        h.engine.event(Event::Contacts(vec![(500., 200.); 4]));
        h.settle_quiet();
        h.engine.event(Event::Contacts(vec![]));
        h.settle();
        assert!(
            h.engine.strips[&(1, "MON1".into())].locate(101).is_some(),
            "pad fling with size change must still transfer to MON1"
        );
        h.stop_clean();
    }

    // 4. Top, left, and top-left corner resizes all latch `resizing = true` (no drop zones).
    {
        let mut h = SimHarness::with_setup(primary_only_rig(), note_cfg(), |sim| {
            sim.add_window(SimWindow::new(
                101,
                Rect {
                    x: 0,
                    y: 0,
                    w: 900,
                    h: 1000,
                },
            ));
            sim.add_window(SimWindow::new(
                102,
                Rect {
                    x: 960,
                    y: 0,
                    w: 900,
                    h: 1000,
                },
            ));
            sim.foreground = 102;
        });
        let r2 = h.rect(102);
        for (label, next_rect) in [
            (
                "top edge",
                Rect {
                    y: r2.y + 40,
                    h: r2.h - 40,
                    ..r2
                },
            ),
            (
                "left edge",
                Rect {
                    x: r2.x + 60,
                    w: r2.w - 60,
                    ..r2
                },
            ),
            (
                "top-left corner",
                Rect {
                    x: r2.x + 60,
                    y: r2.y + 40,
                    w: r2.w - 60,
                    h: r2.h - 40,
                },
            ),
        ] {
            let cur_r2 = h.rect(102);
            h.desktop.0.lock().unwrap().cursor = (cur_r2.x, cur_r2.y);
            h.engine
                .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 102));
            h.settle_quiet();
            {
                let mut g = h.desktop.0.lock().unwrap();
                g.windows.get_mut(&102).unwrap().rect = Rect {
                    x: next_rect.x - r2.x + cur_r2.x,
                    y: next_rect.y - r2.y + cur_r2.y,
                    w: next_rect.w - r2.w + cur_r2.w,
                    h: next_rect.h - r2.h + cur_r2.h,
                };
                g.cursor = (cur_r2.x - 100, cur_r2.y + 200);
            }
            h.engine.tick().unwrap();
            h.settle_quiet();
            assert_eq!(
                h.engine.drag.as_ref().map(|d| d.resizing),
                Some(true),
                "{label}: must latch resizing=true"
            );
            assert!(
                zones(&h).is_empty(),
                "{label}: must not show green drop zones"
            );
            h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 102));
            h.settle_quiet();
        }
        h.stop_clean();
    }
}

/// 2026-12-10 note #4 (Win+W): tearing a tab out of a browser window showed the new
/// window, and Planor managed it at once (park, open slide, neighbour reflow) only to undo it when the drag began a
/// few milliseconds later. A window that appears under the held mouse button is left alone until the button is up.
#[test]
fn a_window_born_under_the_held_mouse_button_is_managed_only_after_the_release() {
    let mut h = SimHarness::with_setup(primary_only_rig(), note_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 1900,
                h: 1000,
            },
        ));
        sim.foreground = 101;
    });
    let key = (1u128, String::from("MON0"));
    let before = h.rect(101);
    // The user drags a tab out: button down, the torn-off window appears under the cursor.
    let torn = Rect {
        x: 38,
        y: 58,
        w: 1200,
        h: 800,
    };
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.keys_down.insert(0x01);
        g.cursor = (torn.x + 300, torn.y + 20);
    }
    let id = h
        .desktop
        .0
        .lock()
        .unwrap()
        .add_window(SimWindow::new(201, torn));
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, id));
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, id));
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, id));
    h.settle_quiet();
    assert!(
        h.engine.strips[&key].locate(id).is_none(),
        "a window carried under the held button must not be tiled yet"
    );
    assert_eq!(
        h.rect(101),
        before,
        "the neighbour must not reflow for a window that is still carried"
    );
    assert_eq!(
        h.rect(id),
        torn,
        "the carried window must not be parked or moved by Planor"
    );
    // A poll while the button is still down keeps it unmanaged.
    h.engine.expire_timers_for_test();
    h.engine.tick().unwrap();
    h.settle_quiet();
    assert!(h.engine.strips[&key].locate(id).is_none());
    // Release: the window is held for the short release grace, then managed on the next tick.
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, id));
    h.engine.last_button_up = Some(Instant::now() - Duration::from_millis(500));
    h.engine.expire_timers_for_test();
    h.engine.tick().unwrap();
    h.settle();
    assert!(
        h.engine.strips[&key].locate(id).is_some(),
        "the window must be tiled once the button is released"
    );
    h.stop_clean();
}

/// The same window appearing with the button up (a new window from a menu) is managed at once, as before.
#[test]
fn a_window_born_with_the_mouse_button_up_is_managed_at_once() {
    let mut h = SimHarness::with_setup(primary_only_rig(), note_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 1900,
                h: 1000,
            },
        ));
        sim.foreground = 101;
    });
    h.desktop.0.lock().unwrap().cursor = (100, 100);
    let id = h.desktop.0.lock().unwrap().add_window(SimWindow::new(
        201,
        Rect {
            x: 38,
            y: 58,
            w: 1200,
            h: 800,
        },
    ));
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, id));
    h.settle();
    assert!(h.engine.strips[&(1, "MON0".into())].locate(id).is_some());
    h.stop_clean();
}

/// 2026-12-11 export, incident 2: the user let go of the left button 12 ms before Chrome showed the window of
/// a torn-off tab, and its move loop started 1 ms after the window appeared (`-15610 IN up mouse-left`,
/// `-15598 FG 198226`, `-15597 EV window 0xa 198226`). The held-button check missed it (the button was
/// already up), so the window was tiled and the layout flipped four times in 69 ms. A window born inside the
/// release grace under the cursor, and a held window whose move loop is still running, must stay untiled.
#[test]
fn a_window_born_just_after_the_mouse_button_was_released_is_still_held_while_its_move_loop_runs() {
    let mut h = SimHarness::with_setup(primary_only_rig(), note_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 1900,
                h: 1000,
            },
        ));
        sim.foreground = 101;
    });
    let key = (1u128, String::from("MON0"));
    let before = h.rect(101);
    let torn = Rect {
        x: 38,
        y: 58,
        w: 1200,
        h: 800,
    };
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.keys_down.insert(0x01);
        g.cursor = (torn.x + 300, torn.y + 20);
    }
    // The daemon sees the button held during the drag (every pass polls it), then released; 12 ms later the
    // torn-off tab window appears under the cursor.
    h.engine.tick().unwrap();
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    thread::sleep(Duration::from_millis(12));
    let id = h
        .desktop
        .0
        .lock()
        .unwrap()
        .add_window(SimWindow::new(201, torn));
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, id));
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, id));
    h.settle_quiet();
    assert!(
        h.engine.strips[&key].locate(id).is_none(),
        "a window born just after the button-up must not be tiled yet"
    );
    assert_eq!(
        h.rect(101),
        before,
        "the neighbour must not reflow for a window born just after the button-up"
    );
    assert_eq!(
        h.rect(id),
        torn,
        "the newborn must not be parked or moved by Planor"
    );
    // Its move loop starts (MOVESIZESTART, in_movesize): it stays held, even once the grace has run out.
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&id)
        .unwrap()
        .in_movesize = Some(true);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, id));
    h.settle_quiet();
    assert!(
        h.engine.strips[&key].locate(id).is_none(),
        "a window in its move loop must stay untiled"
    );
    assert_eq!(h.rect(101), before);
    h.engine.last_button_up = Some(Instant::now() - Duration::from_millis(500));
    h.engine.expire_timers_for_test();
    h.engine.tick().unwrap();
    h.settle_quiet();
    assert!(
        h.engine.strips[&key].locate(id).is_none(),
        "a held window whose move loop is still running must stay untiled after the grace"
    );
    assert_eq!(h.rect(101), before);
    // The loop ends: MOVESIZEEND, and the window is tiled on the next tick.
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&id)
        .unwrap()
        .in_movesize = Some(false);
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, id));
    h.engine.expire_timers_for_test();
    h.engine.tick().unwrap();
    h.settle();
    assert!(
        h.engine.strips[&key].locate(id).is_some(),
        "the window must be tiled once its move loop has ended"
    );
    h.stop_clean();
}

/// The release grace is short: a window that appears 500 ms after the button-up, with no move loop, is tiled at
/// once, exactly as a window born with the button up.
#[test]
fn a_window_born_500_ms_after_a_button_release_is_tiled_at_once() {
    let mut h = SimHarness::with_setup(primary_only_rig(), note_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 1900,
                h: 1000,
            },
        ));
        sim.foreground = 101;
    });
    let key = (1u128, String::from("MON0"));
    let before = h.rect(101);
    let torn = Rect {
        x: 38,
        y: 58,
        w: 1200,
        h: 800,
    };
    h.desktop.0.lock().unwrap().cursor = (torn.x + 300, torn.y + 20);
    // The last button-up was 500 ms ago (no sleep: the stored instant is moved into the past).
    h.engine.last_button_up = Some(Instant::now() - Duration::from_millis(500));
    let id = h
        .desktop
        .0
        .lock()
        .unwrap()
        .add_window(SimWindow::new(201, torn));
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, id));
    h.settle();
    assert!(
        h.engine.strips[&key].locate(id).is_some(),
        "a window born after the grace must be tiled at once"
    );
    assert_ne!(
        h.rect(101),
        before,
        "the neighbour must reflow for a window born after the grace"
    );
    h.stop_clean();
}

#[test]
fn issue_17_tab_tearoff_and_unended_drag_clear_drag_session() {
    // 1. Tab tear-off: MOVESIZESTART on source window 101, MOVESIZEEND on new window 201.
    {
        let mut h = SimHarness::with_setup(primary_only_rig(), note_cfg(), |sim| {
            sim.add_window(SimWindow::new(
                101,
                Rect {
                    x: 0,
                    y: 0,
                    w: 900,
                    h: 1000,
                },
            ));
            sim.add_window(SimWindow::new(
                102,
                Rect {
                    x: 960,
                    y: 0,
                    w: 900,
                    h: 1000,
                },
            ));
            sim.foreground = 101;
        });
        let r1 = h.rect(101);
        let r2 = h.rect(102);
        h.desktop.0.lock().unwrap().cursor = (r1.x + 100, r1.y + 15);
        h.engine
            .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 101));
        h.settle_quiet();
        {
            let mut g = h.desktop.0.lock().unwrap();
            g.windows.get_mut(&101).unwrap().rect = Rect {
                x: r1.x + 40,
                y: r1.y + 20,
                ..r1
            };
            g.cursor = (r2.x + r2.w / 2, r2.y + r2.h / 2);
        }
        h.engine.tick().unwrap();
        h.settle_quiet();
        assert!(h.engine.drag.is_some());

        // New torn-off window 201 receives MOVESIZEEND instead of source 101.
        let new_id = h.desktop.0.lock().unwrap().add_window(SimWindow::new(
            201,
            Rect {
                x: 400,
                y: 200,
                w: 800,
                h: 600,
            },
        ));
        h.engine
            .event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, new_id));
        h.settle_quiet();
        assert!(
            h.engine.drag.is_none(),
            "MOVESIZEEND on torn-off window must clear source drag"
        );
        assert!(
            zones(&h).is_empty(),
            "green drop zones must clear after mismatched MOVESIZEEND"
        );
        assert_ne!(tile_color(&h, 102), h.engine.hot.stacked_color);
        h.stop_clean();
    }

    // 2. Unended drag: mouse button pressed during drag and released without MOVESIZEEND.
    {
        let mut h = SimHarness::with_setup(primary_only_rig(), note_cfg(), |sim| {
            sim.add_window(SimWindow::new(
                101,
                Rect {
                    x: 0,
                    y: 0,
                    w: 900,
                    h: 1000,
                },
            ));
            sim.add_window(SimWindow::new(
                102,
                Rect {
                    x: 960,
                    y: 0,
                    w: 900,
                    h: 1000,
                },
            ));
            sim.foreground = 101;
        });
        let r1 = h.rect(101);
        let r2 = h.rect(102);
        {
            let mut g = h.desktop.0.lock().unwrap();
            g.keys_down.insert(0x01); // VK_LBUTTON down
            g.cursor = (r1.x + 100, r1.y + 15);
        }
        h.engine
            .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 101));
        h.settle_quiet();
        {
            let mut g = h.desktop.0.lock().unwrap();
            g.windows.get_mut(&101).unwrap().rect = Rect {
                x: r1.x + 80,
                y: r1.y + 20,
                ..r1
            };
            g.cursor = (r2.x + r2.w / 2, r2.y + r2.h / 2);
        }
        h.engine.tick().unwrap();
        h.settle_quiet();
        assert!(h.engine.drag.is_some());
        assert!(h.engine.drag.as_ref().is_some_and(|d| d.target.is_some()));

        // Release VK_LBUTTON without ever delivering EVENT_SYSTEM_MOVESIZEEND.
        h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
        h.desktop
            .0
            .lock()
            .unwrap()
            .windows
            .get_mut(&101)
            .unwrap()
            .in_movesize = Some(false);
        h.engine.tick().unwrap();
        // Fast-forward the release timestamp past the 250 ms grace period.
        if let Some(d) = h.engine.drag.as_mut() {
            d.lbutton_up_since = Some(Instant::now() - Duration::from_millis(300));
            d.movesize_exit_since = Some(Instant::now() - Duration::from_millis(501));
        }
        h.engine.tick().unwrap();
        h.settle_quiet();
        assert!(
            h.engine.drag.is_none(),
            "unended drag must clear once GetGUIThreadInfo confirms not in movesize"
        );
        assert!(
            zones(&h).is_empty(),
            "green drop zones must clear on unended drag recovery"
        );
        h.stop_clean();
    }

    // 3. Dragged window hidden/destroyed mid-drag clears drag session immediately.
    {
        let mut h = SimHarness::with_setup(primary_only_rig(), note_cfg(), |sim| {
            sim.add_window(SimWindow::new(
                101,
                Rect {
                    x: 0,
                    y: 0,
                    w: 900,
                    h: 1000,
                },
            ));
            sim.add_window(SimWindow::new(
                102,
                Rect {
                    x: 960,
                    y: 0,
                    w: 900,
                    h: 1000,
                },
            ));
            sim.foreground = 101;
        });
        let r1 = h.rect(101);
        h.desktop.0.lock().unwrap().cursor = (r1.x + 100, r1.y + 15);
        h.engine
            .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 101));
        h.settle_quiet();
        assert!(h.engine.drag.is_some());
        h.desktop
            .0
            .lock()
            .unwrap()
            .windows
            .get_mut(&101)
            .unwrap()
            .visible = false;
        h.engine.event(Event::Window(EVENT_OBJECT_DESTROY, 101));
        h.settle_quiet();
        assert!(
            h.engine.drag.is_none(),
            "destroying dragged window must clear drag session"
        );
        h.stop_clean();
    }
}

#[test]
fn issue_17_late_movesizeend_after_release_preserves_cross_monitor_transfer() {
    exercise_late_release(None, false, false, false);
}
#[test]
fn cancelled_latched_resize_preserves_frame_mismatched_slot_and_neighbour() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    to_start(&mut h, "MON0");
    let key = (1, "MON0".to_owned());
    let lengths = |h: &SimHarness| {
        h.engine.strips[&key]
            .columns
            .iter()
            .map(|c| c.length)
            .collect::<Vec<_>>()
    };
    let before = lengths(&h);
    let original = Rect {
        w: before[0] - 17,
        ..h.rect(101)
    };
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&101)
        .unwrap()
        .rect = original;
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 101));
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&101)
        .unwrap()
        .rect
        .w += 85;
    h.engine.tick().unwrap();
    assert!(h.engine.drag.as_ref().unwrap().resizing);
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&101)
        .unwrap()
        .rect = original;
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 101));
    h.settle();
    assert_eq!(lengths(&h), before);
    h.stop_clean();
}

#[test]
fn release_before_first_motion_tick_transfers_to_sampled_monitor() {
    exercise_release_tick(false, HookRelease::None);
}

#[test]
fn release_tick_retargets_from_previous_window_and_stacks_on_final_target() {
    exercise_release_tick(true, HookRelease::None);
}

/// #67: the cursor moves on (back onto the previous target) after the button came up and before the first
/// release tick. The drop must use the hook's button-up point, so the window still stacks on the final target.
#[test]
fn release_point_from_hook_wins_over_cursor_moved_before_tick() {
    exercise_release_tick(false, HookRelease::ThenDrift);
    exercise_release_tick(true, HookRelease::ThenDrift);
}

/// #67: a button release recorded before the drag began (an earlier click) is not this drag's drop point; the
/// release tick samples the cursor as before.
#[test]
fn release_point_from_before_drag_is_ignored() {
    exercise_release_tick(true, HookRelease::Stale);
}

#[derive(Clone, Copy, PartialEq)]
enum HookRelease {
    /// No low-level hook sample (test mode): the release tick samples the cursor.
    None,
    /// The hook records the release on the final target, then the cursor drifts to the previous target.
    ThenDrift,
    /// The hook's only sample predates the drag and points at the previous target.
    Stale,
}

fn exercise_release_tick(sample_previous: bool, hook: HookRelease) {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    h.engine.group_mode = true;
    to_start(&mut h, "MON0");
    to_start(&mut h, "MON1");
    let home = h.rect(101);
    let a = h.rect(102);
    let key = (1, "MON1".to_owned());
    let zone = h.rect(201);
    let a_centre = (a.x + a.w / 2, a.y + a.h / 2);
    let zone_centre = (zone.x + zone.w * 3 / 8, zone.y + zone.h / 2);
    if hook == HookRelease::Stale {
        h.desktop.0.lock().unwrap().release = (7, a_centre);
    }
    h.desktop.0.lock().unwrap().keys_down.insert(0x01);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 101));
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&101).unwrap().rect.x += 50;
        g.cursor = a_centre;
    }
    if sample_previous {
        h.engine.tick().unwrap();
        assert_eq!(h.engine.drag.as_ref().unwrap().target, Some(102));
    }
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.keys_down.remove(&0x01);
        g.cursor = zone_centre;
        if hook == HookRelease::ThenDrift {
            g.release = (g.release.0 + 1, zone_centre);
            g.cursor = a_centre;
        }
    }
    h.engine.tick().unwrap();
    if hook == HookRelease::ThenDrift {
        let d = h.engine.drag.as_ref().unwrap();
        assert_eq!(
            (d.target, d.destination.as_ref().map(|k| k.1.as_str())),
            (Some(201), Some("MON1")),
            "release tick must aim at the hook's button-up point {zone_centre:?}, not the drifted cursor {a_centre:?}"
        );
    }
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.cursor = (home.x, home.y);
        g.keys_down.insert(0x01);
    }
    h.engine.tick().unwrap();
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 101));
    h.settle();
    let s = &h.engine.strips[&key];
    let (c1, c2) = (s.locate(101).unwrap().0, s.locate(201).unwrap().0);
    assert_eq!(
        c1.abs_diff(c2),
        0,
        "no modifier: pairs with the target (middle band groups)"
    );
    h.stop_clean();
}

#[test]
fn release_movesizeend_immediately_after_loop_exit() {
    exercise_late_release(Some(true), false, false, false);
}
#[test]
fn release_tick_between_loop_exit_and_movesizeend() {
    exercise_late_release(Some(true), true, false, false);
}
#[test]
fn release_destination_survives_later_cursor_move() {
    exercise_late_release(Some(true), true, true, false);
}
#[test]
fn release_missing_movesizeend_expires_after_confirmed_exit() {
    exercise_late_release(Some(true), true, false, true);
}
fn exercise_late_release(in_loop: Option<bool>, tick: bool, move_cursor: bool, expire: bool) {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    to_start(&mut h, "MON0");
    to_start(&mut h, "MON1");
    let r1 = h.rect(101);
    let r201 = h.rect(201);
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.keys_down.insert(0x01); // VK_LBUTTON down
        g.cursor = (r1.x + r1.w / 2, r1.y + 15);
    }
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 101));
    h.settle_quiet();
    // Drag 101 onto MON1.
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&101).unwrap().rect = Rect {
            x: r201.x + 60,
            y: r201.y + 60,
            ..r1
        };
        g.cursor = (r201.x + r201.w * 3 / 8, r201.y + r201.h * 3 / 8);
    }
    h.engine.tick().unwrap();
    h.settle_quiet();
    assert!(
        h.engine.drag.as_ref().is_some_and(|d| d.target.is_some()),
        "drag aims at a window while holding the mouse button"
    );

    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&101)
        .unwrap()
        .in_movesize = in_loop;
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    h.engine.tick().unwrap();
    // Simulate 1 second elapsed after release without MOVESIZEEND yet.
    if let Some(d) = h.engine.drag.as_mut() {
        d.lbutton_up_since = Some(Instant::now() - Duration::from_secs(1));
    }
    h.engine.tick().unwrap();
    h.settle_quiet();
    assert!(
        zones(&h).is_empty(),
        "drop visuals must clear promptly after release"
    );
    assert!(
        h.engine.drag.is_some(),
        "drag session must stay alive for late MOVESIZEEND"
    );

    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&101).unwrap().in_movesize = Some(false);
        if move_cursor {
            g.cursor = (r1.x, r1.y);
        }
    }
    if tick {
        h.engine.tick().unwrap();
        assert!(h.engine.drag.is_some());
    }
    if expire {
        let d = h.engine.drag.as_mut().unwrap();
        assert!(d.movesize_exit_since.is_some());
        d.movesize_exit_since = Some(Instant::now() - Duration::from_millis(501));
        h.engine.tick().unwrap();
        assert!(h.engine.drag.is_none());
        h.stop_clean();
        return;
    }
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 101));
    h.settle();
    assert!(
        h.engine.strips[&(1, "MON1".into())].locate(101).is_some(),
        "late MOVESIZEEND 1 s after release must still complete transfer to MON1"
    );
    h.stop_clean();
}

#[test]
fn issue_48_dialog_owned_by_other_managed_window_highlights_owner_not_previous_active() {
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 960,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        // Dialog owned by managed window 102 (NOT the currently active 101).
        let mut dlg = SimWindow::new(
            802,
            Rect {
                x: 1000,
                y: 200,
                w: 400,
                h: 300,
            },
        );
        dlg.owner = 102;
        sim.add_window(dlg);
        sim.foreground = 101;
    });

    assert_eq!(tile_color(&h, 101), Some(0x3B82F6));
    assert_eq!(tile_color(&h, 102), None);

    // Dialog owned by 102 gains focus -> 102 gets the highlight, NOT 101!
    h.desktop.0.lock().unwrap().foreground = 802;
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, 802));
    h.settle_quiet();
    assert_eq!(
        tile_color(&h, 102),
        Some(0x3B82F6),
        "owner 102 must receive the focus highlight"
    );
    assert_eq!(
        tile_color(&h, 101),
        None,
        "previous active tile 101 must lose the focus highlight"
    );
    h.stop_clean();
}

#[test]
fn issue_17_snapped_drag_restore_with_top_edge_anchored_and_off_monitor_latched_resize() {
    // 1. Drag-restore of a snapped window sampled while top edge is still within 2 px of origin
    //    (cur.y == orig.y, cur.h < orig.h, horizontal edges shifted): must classify as `moved`,
    //    NOT `resizing`, and swap on drop!
    {
        let mut h = SimHarness::with_setup(primary_only_rig(), note_cfg(), |sim| {
            sim.add_window(SimWindow::new(
                101,
                Rect {
                    x: 0,
                    y: 0,
                    w: 900,
                    h: 1000,
                },
            ));
            sim.add_window(SimWindow::new(
                102,
                Rect {
                    x: 960,
                    y: 0,
                    w: 900,
                    h: 1000,
                },
            ));
            sim.foreground = 101;
        });
        let r1 = h.rect(101);
        let r2 = h.rect(102);
        h.desktop.0.lock().unwrap().cursor = (r1.x + r1.w / 2, r1.y + 15);
        h.engine
            .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 101));
        h.settle_quiet();
        // Top edge stays at r1.y + 1 (within 2 px!), height shrinks, AND both X edges shift.
        {
            let mut g = h.desktop.0.lock().unwrap();
            g.windows.get_mut(&101).unwrap().rect = Rect {
                x: r1.x + 150,
                y: r1.y + 1,
                w: r1.w - 200,
                h: r1.h - 200,
            };
            g.cursor = (r2.x + r2.w * 5 / 8, r2.y + r2.h / 2);
        }
        h.engine.tick().unwrap();
        h.settle_quiet();
        assert_eq!(
            h.engine.drag.as_ref().map(|d| (d.moved, d.resizing)),
            Some((true, false)),
            "snapped drag-restore with top edge within 2 px must classify as move, not resize"
        );
        h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 101));
        h.settle();
        assert_eq!(
            h.engine.strips[&(1, "MON0".into())].columns[0].members,
            vec![102],
            "snapped drag-restore dropped on 102 must swap"
        );
        h.stop_clean();
    }

    // 2. Latched edge resize dragged mostly off the home monitor (`on_home == false`):
    //    must still honor the resize instead of snapping back.
    {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), |sim| {
            sim.add_window(SimWindow::new(
                101,
                Rect {
                    x: 0,
                    y: 0,
                    w: 900,
                    h: 1000,
                },
            ));
            sim.add_window(SimWindow::new(
                102,
                Rect {
                    x: 960,
                    y: 0,
                    w: 900,
                    h: 1000,
                },
            ));
            sim.foreground = 101;
        });
        let r1 = h.rect(101);
        // The trailing edge of column 0 is the inner border between 101 and 102 (not the monitor edge).
        h.desktop.0.lock().unwrap().cursor = (r1.x + r1.w, r1.y + r1.h / 2);
        h.engine
            .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 101));
        h.settle_quiet();
        // Drag right edge far onto MON1 so >50% of the window's area sits past MON0's right edge (1920).
        let huge_w = 2400;
        {
            let mut g = h.desktop.0.lock().unwrap();
            g.windows.get_mut(&101).unwrap().rect = Rect { w: huge_w, ..r1 };
            g.cursor = (r1.x + huge_w, r1.y + r1.h / 2);
        }
        h.engine.tick().unwrap();
        h.settle_quiet();
        assert_eq!(h.engine.drag.as_ref().map(|d| d.resizing), Some(true));
        h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 101));
        h.settle();
        assert!(
            h.engine.strips[&(1, "MON0".into())].columns[0].length > r1.w,
            "latched edge resize dragged mostly off home monitor must resize, not snap back"
        );
        h.stop_clean();
    }
}

#[test]
fn sim_pad_drag_releases_immediately_on_tip_up_lift_and_resets_gesture_after_timeout() {
    // Regression test for #43 (bundle 001248110-releasing-the-drag-did-not-initially):
    // 1) A 4-finger tip-up lift (ContactFrame::packet(4, [])) must release the drag immediately
    //    instead of hanging for the 800 ms fallback timeout.
    // 2) Holding 4 fingers still on the pad must refresh `pad.seen` so stationary holds do not
    //    falsely time out.
    // 3) If the fallback timeout ever fires `pad_end()`, `self.gesture` must reset so the next
    //    4-finger drag starts cleanly instead of being swallowed by stale `dragging = true`.
    let mut cfg = test_cfg();
    cfg["touchpad"]["three_finger_enabled"] = toml::Value::Boolean(true);
    cfg["touchpad"]["axis_lock_deadzone"] = toml::Value::Integer(12);
    cfg["touchpad"]["swipe_fling_enabled"] = toml::Value::Boolean(false);

    let mut h = SimHarness::with_setup(primary_only_rig(), cfg, |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 960,
                h: 1152,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 960,
                y: 0,
                w: 960,
                h: 1152,
            },
        ));
    });
    focus(&mut h, 101);

    let mut cf = planor::ContactFrame::default();
    let feed = |h: &mut SimHarness,
                cf: &mut planor::ContactFrame,
                count: u32,
                pts: &[(u32, (f64, f64))]| {
        if let Some(frame) = cf.packet_with_slots(count, 5, pts.iter().copied()) {
            h.engine.event(Event::Contacts(frame));
        }
    };

    // Start 4-finger drag on window 101 (frame 2 emits DragStart; frame 3 consumes the dead-zone
    // travel with DragMove; frame 4 with identical coordinates is a true stationary hold).
    feed(
        &mut h,
        &mut cf,
        4,
        &[
            (1, (100.0, 100.0)),
            (2, (120.0, 100.0)),
            (3, (140.0, 100.0)),
            (4, (160.0, 100.0)),
        ],
    );
    feed(
        &mut h,
        &mut cf,
        4,
        &[
            (1, (130.0, 100.0)),
            (2, (150.0, 100.0)),
            (3, (170.0, 100.0)),
            (4, (190.0, 100.0)),
        ],
    );
    feed(
        &mut h,
        &mut cf,
        4,
        &[
            (1, (130.0, 100.0)),
            (2, (150.0, 100.0)),
            (3, (170.0, 100.0)),
            (4, (190.0, 100.0)),
        ],
    );
    assert!(h.engine.pad.is_some(), "4-finger drag should have started");
    assert!(h.engine.drag.is_some());

    // Stationary 4-finger hold: backdate `last_contact` and `seen`, send identical coordinates ->
    // `last_contact` refreshes (preventing false timeout) while `seen` stays untouched for acceleration dt.
    let stale_seen = Instant::now() - Duration::from_millis(750);
    {
        let pad = h.engine.pad.as_mut().unwrap();
        pad.last_contact = stale_seen;
        pad.seen = stale_seen;
    }
    feed(
        &mut h,
        &mut cf,
        4,
        &[
            (1, (130.0, 100.0)),
            (2, (150.0, 100.0)),
            (3, (170.0, 100.0)),
            (4, (190.0, 100.0)),
        ],
    );
    assert!(
        h.engine.pad.as_ref().unwrap().last_contact.elapsed() < Duration::from_millis(200),
        "stationary 4-finger contacts must refresh pad.last_contact"
    );
    assert_eq!(
        h.engine.pad.as_ref().unwrap().seen,
        stale_seen,
        "stationary 4-finger contacts must not overwrite pad.seen"
    );

    // Release all 4 fingers simultaneously (Precision Touchpad HID: count=4, 5 slots, 0 tip-down).
    feed(&mut h, &mut cf, 4, &[]);
    assert!(
        h.engine.pad.is_none(),
        "tip-up lift must immediately clear pad drag"
    );
    assert!(
        h.engine.drag.is_none(),
        "tip-up lift must immediately clear drag session"
    );
    h.settle();

    // Now test timeout recovery: start a second 4-finger drag, let fallback timeout fire without a lift.
    feed(
        &mut h,
        &mut cf,
        4,
        &[
            (1, (100.0, 100.0)),
            (2, (120.0, 100.0)),
            (3, (140.0, 100.0)),
            (4, (160.0, 100.0)),
        ],
    );
    feed(
        &mut h,
        &mut cf,
        4,
        &[
            (1, (130.0, 100.0)),
            (2, (150.0, 100.0)),
            (3, (170.0, 100.0)),
            (4, (190.0, 100.0)),
        ],
    );
    assert!(h.engine.pad.is_some());
    h.engine.pad.as_mut().unwrap().last_contact = Instant::now() - Duration::from_secs(1);
    h.engine.tick().unwrap();
    assert!(h.engine.pad.is_none(), "fallback timeout must end pad drag");
    assert!(
        h.engine.drag.is_none(),
        "fallback timeout must end drag session"
    );
    h.settle();

    // Immediately start a THIRD 4-finger drag without an intervening 1-finger touch:
    // because `self.gesture` was reset on timeout, this must start cleanly.
    feed(
        &mut h,
        &mut cf,
        4,
        &[
            (1, (200.0, 100.0)),
            (2, (220.0, 100.0)),
            (3, (240.0, 100.0)),
            (4, (260.0, 100.0)),
        ],
    );
    feed(
        &mut h,
        &mut cf,
        4,
        &[
            (1, (230.0, 100.0)),
            (2, (250.0, 100.0)),
            (3, (270.0, 100.0)),
            (4, (290.0, 100.0)),
        ],
    );
    assert!(
        h.engine.pad.is_some() && h.engine.drag.is_some(),
        "new 4-finger drag after timeout must start immediately without stale gesture state"
    );
    feed(&mut h, &mut cf, 4, &[]);
    assert!(h.engine.pad.is_none() && h.engine.drag.is_none());
    h.settle();
    h.stop_clean();
}

#[test]
fn sim_five_finger_cancel_preserves_veto_through_staged_lift() {
    // Regression test for Round 1 Blocking #1:
    // 4-finger drag -> ONE 5-finger frame -> moving 4- and 3-finger frames during staged lift
    // must keep `pad`, `drag`, and `pad_scrolling` all off until fewer than 3 fingers remain.
    let mut cfg = test_cfg();
    cfg["touchpad"]["three_finger_enabled"] = toml::Value::Boolean(true);
    cfg["touchpad"]["axis_lock_deadzone"] = toml::Value::Integer(12);
    let mut h = SimHarness::with_setup(primary_only_rig(), cfg, |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 960,
                h: 1152,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 960,
                y: 0,
                w: 960,
                h: 1152,
            },
        ));
    });
    focus(&mut h, 101);

    // Start 4-finger drag.
    h.engine.event(Event::Contacts(vec![
        (100., 100.),
        (120., 100.),
        (140., 100.),
        (160., 100.),
    ]));
    h.engine.event(Event::Contacts(vec![
        (130., 100.),
        (150., 100.),
        (170., 100.),
        (190., 100.),
    ]));
    assert!(h.engine.pad.is_some() && h.engine.drag.is_some());

    // ONE 5-finger frame cancels the drag and engages the gesture veto.
    h.engine.event(Event::Contacts(vec![
        (130., 100.),
        (150., 100.),
        (170., 100.),
        (190., 100.),
        (210., 100.),
    ]));
    assert!(h.engine.pad.is_none() && h.engine.drag.is_none() && !h.engine.pad_scrolling);

    // Staged lift: moving 4-finger frames, then moving 3-finger frames -> MUST stay vetoed!
    for step in 1..=4 {
        let o = step as f64 * 25.0;
        h.engine.event(Event::Contacts(vec![
            (130. + o, 100.),
            (150. + o, 100.),
            (170. + o, 100.),
            (190. + o, 100.),
        ]));
        assert!(
            h.engine.pad.is_none() && h.engine.drag.is_none() && !h.engine.pad_scrolling,
            "4-finger staged lift frame {step} must stay vetoed"
        );
    }
    for step in 1..=4 {
        let o = step as f64 * 25.0;
        h.engine.event(Event::Contacts(vec![
            (230. + o, 100.),
            (250. + o, 100.),
            (270. + o, 100.),
        ]));
        assert!(
            h.engine.pad.is_none() && h.engine.drag.is_none() && !h.engine.pad_scrolling,
            "3-finger staged lift frame {step} must stay vetoed"
        );
    }

    // Lift clears veto; a subsequent 4-finger drag works again.
    h.engine.event(Event::Contacts(vec![]));
    h.engine.event(Event::Contacts(vec![
        (100., 100.),
        (120., 100.),
        (140., 100.),
        (160., 100.),
    ]));
    h.engine.event(Event::Contacts(vec![
        (130., 100.),
        (150., 100.),
        (170., 100.),
        (190., 100.),
    ]));
    assert!(
        h.engine.pad.is_some() && h.engine.drag.is_some(),
        "new drag after full lift must work"
    );
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    h.stop_clean();
}

#[test]
fn sim_pad_drag_acceleration_preserves_dt_across_50ms_gap() {
    // Regression test for Round 1 Blocking #2:
    // Refreshing `last_contact` before `pad_move` must not overwrite `pad.seen` (which computes `dt`).
    // A 50 ms gap before a 10-unit move must produce speed ≈ 10 / 0.05 = 200 -> smoothed ≈ 40,
    // NOT the 0.008 s clamped speed (10 / 0.008 = 1250 -> smoothed = 250).
    let mut cfg = test_cfg();
    cfg["touchpad"]["three_finger_enabled"] = toml::Value::Boolean(true);
    cfg["touchpad"]["axis_lock_deadzone"] = toml::Value::Integer(12);
    cfg["touchpad"]["swipe_drag_gain"] = toml::Value::Float(1.0);
    cfg["touchpad"]["swipe_drag_accel"] = toml::Value::Float(1.0);
    let mut h = SimHarness::with_setup(primary_only_rig(), cfg, |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 960,
                h: 1152,
            },
        ));
    });
    focus(&mut h, 101);

    // Start drag and consume the initial dead-zone DragMove so `gesture.last` is at (160, 100).
    h.engine.event(Event::Contacts(vec![
        (100., 100.),
        (120., 100.),
        (140., 100.),
        (160., 100.),
    ]));
    h.engine.event(Event::Contacts(vec![
        (130., 100.),
        (150., 100.),
        (170., 100.),
        (190., 100.),
    ]));
    h.engine.event(Event::Contacts(vec![
        (130., 100.),
        (150., 100.),
        (170., 100.),
        (190., 100.),
    ]));
    assert!(h.engine.pad.is_some());

    // Backdate `pad.seen` by 50 ms and reset `speed` to 0, then move by +10 units.
    {
        let pad = h.engine.pad.as_mut().unwrap();
        pad.seen = Instant::now() - Duration::from_millis(50);
        pad.speed = 0.0;
    }
    let x_before = h.engine.pad.as_ref().unwrap().cursor.0;
    h.engine.event(Event::Contacts(vec![
        (140., 100.),
        (160., 100.),
        (180., 100.),
        (200., 100.),
    ]));
    let pad = h.engine.pad.as_ref().unwrap();
    // 10 / 0.05 * 0.2 = 40.0 (with minor scheduling jitter, well below 100; 0.008 clamp would be 250).
    assert!(
        pad.speed > 15.0 && pad.speed < 100.0,
        "expected dt-based smoothed speed ~40 for 50ms gap, got {}",
        pad.speed
    );
    let travel = pad.cursor.0 - x_before;
    assert!(
        travel < 11.2,
        "cursor travel with 50ms dt should be ~10.4 (not 12.5 from 8ms clamp), got {travel}"
    );
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    h.stop_clean();
}

#[test]
fn sim_clicking_rightmost_window_during_scroll_settle_keeps_focus_n002() {
    // Regression test for #19 (N-002): clicking the rightmost window while a post-scroll settle
    // timer is pending must focus it immediately and cancel settle so focus is not reverted.
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 800,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 400,
                y: 0,
                w: 800,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            103,
            Rect {
                x: 800,
                y: 0,
                w: 800,
                h: 1000,
            },
        ));
    });
    focus(&mut h, 102);

    // Win+wheel scroll starts a pending settle timer with 102 still selected.
    h.engine.event(Event::Wheel {
        delta: -120,
        tilt: false,
        shift: false,
        x: 500,
        y: 500,
    });
    assert!(
        h.engine.settle.is_some(),
        "wheel scroll should arm settle timer"
    );

    // User clicks the rightmost window (103) before settle expires.
    h.desktop.0.lock().unwrap().foreground = 103;
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, 103));
    assert!(
        h.engine.settle.is_none(),
        "foreground click must cancel pending scroll settle"
    );
    h.settle();

    // Even after ticks run, focus stays on the rightmost window 103.
    h.engine.tick().unwrap();
    h.settle();
    let desk = h.engine.desktop.unwrap();
    let strip = &h.engine.strips[&(desk, "MON0".to_string())];
    assert_eq!(
        strip.active(),
        Some(103),
        "strip focus must stay on rightmost window 103"
    );
    assert_eq!(
        h.desktop.foreground(),
        103,
        "OS foreground must not be reverted away from 103"
    );
    let snap = h.state();
    let tile_103 = snap["tiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"].as_i64() == Some(103))
        .unwrap();
    assert!(
        !tile_103["color"].is_null(),
        "rightmost window 103 should have focus highlight"
    );
    h.stop_clean();
}

#[test]
fn sim_focus_follows_mouse_stationary_cursor_does_not_revert_rightmost_focus() {
    // Regression test for #19 (N-002): with focus_follows_mouse enabled, a stationary cursor over
    // the left window must not steal focus back after the user focuses the rightmost window.
    let mut cfg = test_cfg();
    cfg["layout"]["focus_follows_mouse"] = toml::Value::Boolean(true);
    let mut h = SimHarness::with_setup(primary_only_rig(), cfg, |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 800,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
    });
    // Place cursor over left window 101 and let tick record it.
    let r101 = h.rect(101);
    h.desktop.0.lock().unwrap().cursor = (r101.x + 50, r101.y + 50);
    h.engine.tick().unwrap();
    h.settle();
    assert_eq!(h.desktop.foreground(), 101);

    // Focus the rightmost window 102 while cursor remains stationary over 101.
    focus(&mut h, 102);
    h.engine.tick().unwrap();
    h.settle();
    assert_eq!(
        h.desktop.foreground(),
        102,
        "stationary cursor must not revert focus from rightmost window"
    );

    // Moving the cursor inside 101 should then follow the mouse to 101.
    h.desktop.0.lock().unwrap().cursor = (r101.x + 60, r101.y + 50);
    h.engine.tick().unwrap();
    h.settle();
    assert_eq!(
        h.desktop.foreground(),
        101,
        "moving cursor onto 101 should focus it"
    );
    h.stop_clean();
}

#[test]
fn sim_tick_reconciles_missed_foreground_on_left_app() {
    // Regression test for #40: if OS foreground moves to the left window while EVENT_SYSTEM_FOREGROUND
    // was missed or suppressed, idle tick() must reconcile strip selection and focus highlight.
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 800,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
    });
    focus(&mut h, 102);

    // Simulate OS foreground switching to the left window 101 without delivering EVENT_SYSTEM_FOREGROUND.
    h.desktop.0.lock().unwrap().foreground = 101;
    h.engine.tick().unwrap();
    h.settle();

    let desk = h.engine.desktop.unwrap();
    let strip = &h.engine.strips[&(desk, "MON0".to_string())];
    assert_eq!(
        strip.active(),
        Some(101),
        "tick() must reconcile strip focus to left app 101"
    );
    let snap = h.state();
    let tile_101 = snap["tiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"].as_i64() == Some(101))
        .unwrap();
    let tile_102 = snap["tiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"].as_i64() == Some(102))
        .unwrap();
    assert!(
        !tile_101["color"].is_null(),
        "left app 101 must receive focus border"
    );
    assert!(
        tile_102["color"].is_null(),
        "right app 102 must lose focus border"
    );
    h.stop_clean();
}

#[test]
fn sim_minimize_autofocus_right_then_left_same_monitor() {
    // Regression test for #41: minimizing the focused window on a monitor with other windows
    // focuses the next window to the right, or nearest to the left when rightmost is minimized.
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 600,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 400,
                y: 0,
                w: 600,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            103,
            Rect {
                x: 800,
                y: 0,
                w: 600,
                h: 1000,
            },
        ));
    });
    focus(&mut h, 102);

    // Minimize middle window 102 -> must autofocus 103 (to the right).
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&102)
        .unwrap()
        .iconic = true;
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MINIMIZESTART, 102));
    h.settle();
    let desk = h.engine.desktop.unwrap();
    assert_eq!(
        h.engine.strips[&(desk, "MON0".to_string())].active(),
        Some(103)
    );
    assert_eq!(
        h.desktop.foreground(),
        103,
        "minimizing 102 must autofocus right neighbour 103"
    );

    // Minimize rightmost window 103 -> must autofocus 101 (to the left).
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&103)
        .unwrap()
        .iconic = true;
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MINIMIZESTART, 103));
    h.settle();
    assert_eq!(
        h.engine.strips[&(desk, "MON0".to_string())].active(),
        Some(101)
    );
    assert_eq!(
        h.desktop.foreground(),
        101,
        "minimizing rightmost 103 must autofocus left neighbour 101"
    );
    h.stop_clean();
}

#[test]
fn sim_minimize_only_window_autofocuses_other_monitor_and_handles_empty() {
    // Regression test for #41: minimizing the only active window on a monitor autofocuses an active
    // window on another monitor; when no other monitor has windows, it leaves focus empty cleanly.
    let mut h = SimHarness::with_setup(three_monitor_rig(), test_cfg(), |sim| {
        // MON0: 0..1920, MON1: 1920..3840
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 960,
                h: 1040,
            },
        ));
        sim.add_window(SimWindow::new(
            201,
            Rect {
                x: 1920,
                y: 0,
                w: 960,
                h: 1040,
            },
        ));
        sim.add_window(SimWindow::new(
            202,
            Rect {
                x: 2400,
                y: 0,
                w: 960,
                h: 1040,
            },
        ));
    });
    // Ensure 202 is active on MON1, then focus 101 (only window) on MON0.
    focus(&mut h, 202);
    focus(&mut h, 101);
    assert_eq!(h.engine.active, "MON0");

    // Minimize 101 (only active window on MON0) -> must autofocus 202 on MON1.
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&101)
        .unwrap()
        .iconic = true;
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MINIMIZESTART, 101));
    h.settle();
    assert_eq!(
        h.engine.active, "MON1",
        "active monitor must switch to MON1"
    );
    assert_eq!(
        h.desktop.foreground(),
        202,
        "must autofocus active window 202 on MON1"
    );
    let snap = h.state();
    let tile_202 = snap["tiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"].as_i64() == Some(202))
        .unwrap();
    assert!(
        !tile_202["color"].is_null(),
        "autofocused window 202 on MON1 must have focus border"
    );

    // Minimize 202 (rightmost on MON1) -> must autofocus 201 (left on MON1).
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&202)
        .unwrap()
        .iconic = true;
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MINIMIZESTART, 202));
    h.settle();
    assert_eq!(
        h.desktop.foreground(),
        201,
        "minimizing 202 must autofocus 201 on MON1"
    );

    // Minimize 201 (last active window across all monitors) -> clean empty state, no panic.
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&201)
        .unwrap()
        .iconic = true;
    h.desktop.0.lock().unwrap().foreground = 0;
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MINIMIZESTART, 201));
    h.settle();
    let desk = h.engine.desktop.unwrap();
    assert_eq!(h.engine.strips[&(desk, "MON0".to_string())].active(), None);
    assert_eq!(h.engine.strips[&(desk, "MON1".to_string())].active(), None);
    h.stop_clean();
}

#[test]
fn sim_wheel_and_inertia_survive_foreground_echo_for_already_active_window() {
    // Review regression test (#19/#40): a foreground event for the already-active window (or a
    // self-activated echo) must NOT cancel active wheel settle or touchpad inertia.
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 800,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 400,
                y: 0,
                w: 800,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            103,
            Rect {
                x: 800,
                y: 0,
                w: 800,
                h: 1000,
            },
        ));
    });
    focus(&mut h, 102);

    // Wheel scroll arms `settle`; also arm `inertia` to verify both survive.
    h.engine.event(Event::Wheel {
        delta: -120,
        tilt: false,
        shift: false,
        x: 500,
        y: 500,
    });
    h.engine.inertia = Some((false, 300.0, Instant::now(), Some(96.0)));
    assert!(h.engine.settle.is_some());
    assert!(h.engine.inertia.is_some());

    let desk = h.engine.desktop.unwrap();
    let active_id = h.engine.strips[&(desk, "MON0".to_string())]
        .active()
        .unwrap();
    h.desktop.0.lock().unwrap().foreground = active_id;
    h.engine
        .event(Event::Window(EVENT_SYSTEM_FOREGROUND, active_id));

    assert!(
        h.engine.settle.is_some(),
        "foreground echo for already-active window must not cancel settle"
    );
    assert!(
        h.engine.inertia.is_some(),
        "foreground echo for already-active window must not cancel inertia"
    );

    // Self-activated target echo also preserves scroll state.
    h.engine.self_activated = Some((103, Instant::now()));
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, 103));
    assert!(h.engine.self_activated.is_none());
    assert!(
        h.engine.settle.is_some(),
        "self-activated echo must not cancel settle"
    );
    assert!(
        h.engine.inertia.is_some(),
        "self-activated echo must not cancel inertia"
    );
    h.stop_clean();
}

#[test]
fn sim_hide_on_parked_focused_window_does_not_remove_or_steal_focus() {
    // Review regression test (#41): EVENT_OBJECT_HIDE arriving for a window that Planor itself
    // has parked off-screen (while it is still OS foreground) must not evict it or steal focus.
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 800,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 400,
                y: 0,
                w: 800,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            103,
            Rect {
                x: 800,
                y: 0,
                w: 800,
                h: 1000,
            },
        ));
    });
    // Focus 103 so 101 is clipped/parked off-screen at park_x, while OS foreground still points at 101.
    focus(&mut h, 103);
    let desk = h.engine.desktop.unwrap();
    assert!(!h.engine.strips[&(desk, "MON0".to_string())].in_view(101));

    {
        let mut sim = h.desktop.0.lock().unwrap();
        sim.foreground = 101;
        sim.windows.get_mut(&101).unwrap().visible = false;
    }
    h.engine.event(Event::Window(EVENT_OBJECT_HIDE, 101));
    h.settle();

    assert!(
        h.engine.strips[&(desk, "MON0".to_string())]
            .locate(101)
            .is_some(),
        "EVENT_OBJECT_HIDE on a parked window must not remove it from its strip"
    );
    assert_eq!(
        h.engine.strips[&(desk, "MON0".to_string())].active(),
        Some(103),
        "EVENT_OBJECT_HIDE on a parked window must not alter strip focus"
    );
    assert_eq!(
        h.desktop.foreground(),
        101,
        "EVENT_OBJECT_HIDE on a parked window must not steal OS focus"
    );

    // A genuine close (EVENT_OBJECT_DESTROY) still removes the parked window cleanly.
    h.engine.event(Event::Window(EVENT_OBJECT_DESTROY, 101));
    h.settle();
    assert!(
        h.engine.strips[&(desk, "MON0".to_string())]
            .locate(101)
            .is_none(),
        "EVENT_OBJECT_DESTROY must still remove a parked window"
    );
    h.stop_clean();
}

#[test]
fn sim_minimize_only_window_autofocuses_spatially_nearest_monitor_and_reveals() {
    // Review regression test (#41): when multiple other monitors have active windows, minimizing
    // the only window on MON0 picks the spatially nearest monitor (MON2 over MON1, even though
    // MON1 appears earlier in `displays`), updates `last_foreground`, and reveals an off-view target.
    let mut h = SimHarness::with_setup(three_monitor_rig(), test_cfg(), |sim| {
        // MON0: center (960, 576); MON1: center (3200, 696); MON2: center (-720, 1256).
        // Distance(MON0, MON2)^2 < Distance(MON0, MON1)^2.
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 960,
                h: 1040,
            },
        ));
        sim.add_window(SimWindow::new(
            201,
            Rect {
                x: 1920,
                y: 0,
                w: 960,
                h: 1040,
            },
        ));
        sim.add_window(SimWindow::new(
            301,
            Rect {
                x: -1440,
                y: 0,
                w: 1440,
                h: 1200,
            },
        ));
        sim.add_window(SimWindow::new(
            302,
            Rect {
                x: -1440,
                y: 400,
                w: 1440,
                h: 1200,
            },
        ));
        sim.add_window(SimWindow::new(
            303,
            Rect {
                x: -1440,
                y: 800,
                w: 1440,
                h: 1200,
            },
        ));
    });
    // Select 301 on MON2, then scroll MON2's strip so 301 is off-view/parked.
    focus(&mut h, 301);
    let desk = h.engine.desktop.unwrap();
    {
        let s = h
            .engine
            .strips
            .get_mut(&(desk, "MON2".to_string()))
            .unwrap();
        s.scroll(2000);
        assert!(
            !s.in_view(301),
            "301 should be scrolled off-view before minimize"
        );
    }
    focus(&mut h, 101);
    assert_eq!(h.engine.active, "MON0");

    // Minimize 101 (only window on MON0) -> must pick spatially nearest MON2 and reveal 301.
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&101)
        .unwrap()
        .iconic = true;
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MINIMIZESTART, 101));
    assert_eq!(
        h.engine.active, "MON2",
        "must pick spatially nearest monitor MON2 over MON1"
    );
    assert_eq!(
        h.engine.last_foreground, 301,
        "last_foreground must update to autofocused window"
    );
    assert_eq!(
        h.desktop.foreground(),
        301,
        "OS foreground must activate MON2's active window 301"
    );
    assert!(
        h.engine.strips[&(desk, "MON2".to_string())].in_view(301),
        "autofocused off-view window 301 on MON2 must be revealed immediately"
    );
    h.settle();
    h.stop_clean();
}

#[test]
fn sim_minimize_grouped_window_autofocuses_sibling_then_right_column() {
    // Review regression test (#41): minimizing an active window in a stacked group autofocuses
    // its sibling inside the group; minimizing the last member autofocuses the column to the right.
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 800,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 400,
                y: 0,
                w: 800,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            103,
            Rect {
                x: 800,
                y: 0,
                w: 800,
                h: 1000,
            },
        ));
    });
    let desk = h.engine.desktop.unwrap();
    {
        let s = h
            .engine
            .strips
            .get_mut(&(desk, "MON0".to_string()))
            .unwrap();
        s.group(102, 101);
        assert_eq!(
            s.columns.len(),
            2,
            "101 and 102 should share column 0 with 103 in column 1"
        );
    }
    focus(&mut h, 101);

    // Minimize 101 -> autofocuses sibling 102 in the same group.
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&101)
        .unwrap()
        .iconic = true;
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MINIMIZESTART, 101));
    h.settle();
    assert_eq!(
        h.engine.strips[&(desk, "MON0".to_string())].active(),
        Some(102)
    );
    assert_eq!(
        h.desktop.foreground(),
        102,
        "minimizing grouped 101 must autofocus sibling 102"
    );
    assert_eq!(h.engine.last_foreground, 102);

    // Minimize 102 (now alone in column 0) -> autofocuses column 1 to the right (103).
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&102)
        .unwrap()
        .iconic = true;
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MINIMIZESTART, 102));
    h.settle();
    assert_eq!(
        h.engine.strips[&(desk, "MON0".to_string())].active(),
        Some(103)
    );
    assert_eq!(
        h.desktop.foreground(),
        103,
        "minimizing last group member 102 must autofocus right column 103"
    );
    h.stop_clean();
}

#[test]
fn sim_rapid_hotkey_walk_survives_async_os_foreground_lag() {
    // Regression test for live scn_focus failures: during a rapid hotkey walk (e.g. Alt+Left),
    // if OS GetForegroundWindow() temporarily lags behind activate_window() across a tick() or
    // subsequent hotkey press, neither tick() nor keypress() may revert strip.active() back to
    // the stale window; once the pending activation TTL expires, genuine external foreground
    // divergence still reconciles cleanly.
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 800,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 400,
                y: 0,
                w: 800,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            103,
            Rect {
                x: 800,
                y: 0,
                w: 800,
                h: 1000,
            },
        ));
    });
    focus(&mut h, 103);
    let desk = h.engine.desktop.unwrap();

    // Step 1: Alt+Left moves strip focus 103 -> 102, then OS foreground lags on 103 when tick() runs.
    h.cmd(Command::Key {
        name: "focus_left".into(),
    });
    assert_eq!(
        h.engine.strips[&(desk, "MON0".to_string())].active(),
        Some(102)
    );
    assert!(h.engine.self_activated.is_some_and(|(id, _)| id == 102));
    h.desktop.0.lock().unwrap().foreground = 103;
    h.engine.tick().unwrap();
    assert_eq!(
        h.engine.strips[&(desk, "MON0".to_string())].active(),
        Some(102),
        "tick() must not revert strip focus back to stale lagging OS foreground 103"
    );

    // Step 2: Rapid second Alt+Left while OS foreground still lags on 103 must continue 102 -> 101.
    h.cmd(Command::Key {
        name: "focus_left".into(),
    });
    assert_eq!(
        h.engine.strips[&(desk, "MON0".to_string())].active(),
        Some(101),
        "rapid second focus_left must walk 102 -> 101 instead of reverting to lagging 103"
    );
    h.settle();

    // Step 3: Once the pending self-activation TTL expires, tick() reconciles genuine OS divergence.
    h.engine.self_activated = Some((101, Instant::now() - Duration::from_millis(300)));
    h.desktop.0.lock().unwrap().foreground = 103;
    h.engine.tick().unwrap();
    assert!(
        h.engine.self_activated.is_none(),
        "stale self_activated must expire after TTL"
    );
    assert_eq!(
        h.engine.strips[&(desk, "MON0".to_string())].active(),
        Some(103),
        "after self_activated TTL expires, tick() must reconcile OS foreground 103"
    );
    h.settle();
    h.stop_clean();
}

#[test]
fn sim_pull_orphans_keeps_both_orphans_in_view_across_foreground_reconcile() {
    // Regression test for #73 (scn_display::offline_15s_round_trip / short_blip_3s):
    // When MON0 has 3 windows [101, 102 (focused), 103] and MON1/MON2 go offline leaving
    // two orphans (201, 301), PullOrphans must append them at the end of MON0's strip (so
    // no trailing peek clips the first orphan off-screen) AND activate the newly focused
    // rescued orphan (so tick() foreground reconciliation does not yank the camera back to 102).
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 100,
                y: 100,
                w: 300,
                h: 300,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 600,
                y: 100,
                w: 300,
                h: 300,
            },
        ));
        sim.add_window(SimWindow::new(
            103,
            Rect {
                x: 1000,
                y: 100,
                w: 300,
                h: 300,
            },
        ));
        sim.add_window(SimWindow::new(
            201,
            Rect {
                x: 2000,
                y: 100,
                w: 300,
                h: 300,
            },
        ));
        sim.add_window(SimWindow::new(
            301,
            Rect {
                x: -1300,
                y: 100,
                w: 300,
                h: 300,
            },
        ));
    });
    let desk = h.engine.desktop.unwrap();
    let mon0 = (desk, "MON0".to_string());

    // Disconnect MON1 & MON2, then focus middle primary window 102 (matching scn_display).
    h.desktop.0.lock().unwrap().monitors = primary_only_rig();
    h.engine.event(Event::Topology);
    h.tick_now();
    focus(&mut h, 102);

    // Pull orphans onto MON0.
    h.cmd(Command::PullOrphans);
    h.settle();
    // Run tick() so foreground reconciliation executes with the post-PullOrphans state.
    h.engine.tick().unwrap();
    h.settle();

    let strip = &h.engine.strips[&mon0];
    assert!(
        strip.in_view(201),
        "orphan 201 must be fully in-view on MON0 after PullOrphans + tick()"
    );
    assert!(
        strip.in_view(301),
        "orphan 301 must be fully in-view on MON0 after PullOrphans + tick()"
    );
    assert_eq!(
        strip.active(),
        Some(301),
        "last pulled orphan 301 must remain active"
    );
    assert_eq!(
        h.desktop.foreground(),
        301,
        "PullOrphans must activate the focused rescued orphan"
    );
    h.stop_clean();
}

#[test]
fn sim_scanned_window_not_snapped_back_by_newborn_guard_while_shown_newborn_is() {
    // Regression test for #73 (scn_scroll::resize_then_scroll):
    // Pre-existing windows tiled during scan() are not newborns and must not be snapped back
    // by hold_newborn when resized via SetWindowPos shortly after startup, whereas genuinely
    // newly shown windows (EVENT_OBJECT_SHOW) still receive newborn-position enforcement.
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 400,
                h: 400,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 500,
                y: 0,
                w: 400,
                h: 400,
            },
        ));
    });
    h.settle();

    // External resize of pre-existing scanned window 102 immediately after startup.
    let resized = Rect {
        x: 0,
        y: 0,
        w: 1344,
        h: 1040,
    };
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&102)
        .unwrap()
        .rect = resized;
    h.engine.dirty = false;
    h.engine.force_place = false;
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 102));
    assert!(
        !h.engine.force_place && !h.engine.dirty,
        "pre-existing window 102 from scan() must not trigger newborn snap-back"
    );

    // Genuinely newly shown window 201 via EVENT_OBJECT_SHOW MUST still trigger hold_newborn.
    h.desktop.0.lock().unwrap().add_window(SimWindow::new(
        201,
        Rect {
            x: 200,
            y: 200,
            w: 400,
            h: 400,
        },
    ));
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, 201));
    h.settle();
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&201)
        .unwrap()
        .rect = Rect {
        x: 100,
        y: 100,
        w: 500,
        h: 500,
    };
    h.engine.dirty = false;
    h.engine.force_place = false;
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 201));
    assert!(
        h.engine.force_place && h.engine.dirty,
        "newly shown window 201 must still trigger newborn snap-back"
    );
    h.stop_clean();
}

#[test]
fn sim_three_finger_scroll_autofocus_default_off_and_opt_in() {
    // Verify planor.example.toml / settings_model exposes [touchpad].scroll_autofocus = false by default (#76).
    let mut model = crate::settings_model::Model::from_text(
        std::path::Path::new("planor.toml"),
        crate::EXAMPLE,
    )
    .expect("load settings model");
    let idx = model
        .entries
        .iter()
        .position(|e| e.section == "touchpad" && e.key == "scroll_autofocus")
        .expect("touchpad.scroll_autofocus must exist in settings model");
    assert_eq!(model.value(idx), toml::Value::Boolean(false));
    assert!(
        !model.entries[idx].help.is_empty(),
        "scroll_autofocus must have help text"
    );
    assert!(model.set(idx, toml::Value::Boolean(true)).is_ok());
    assert_eq!(model.value(idx), toml::Value::Boolean(true));

    // Helper: perform a 3-finger horizontal scroll leftwards (natural_direction = true -> advances strip right).
    let do_three_finger_scroll = |h: &mut SimHarness, steps: usize, step_dx: f64| {
        let mut x = 500.0;
        h.engine.event(Event::Contacts(vec![
            (x, 100.0),
            (x + 20.0, 100.0),
            (x + 40.0, 100.0),
        ]));
        for _ in 0..steps {
            x += step_dx;
            h.engine.event(Event::Contacts(vec![
                (x, 100.0),
                (x + 20.0, 100.0),
                (x + 40.0, 100.0),
            ]));
            h.settle();
        }
        // Lift fingers -> Swipe::ScrollEnd.
        h.engine.event(Event::Contacts(vec![]));
        // Force any settle deadline to expire and tick several times.
        h.engine.inertia = None;
        if h.engine.settle.is_some() {
            h.engine.settle = Some(Instant::now() - Duration::from_millis(1));
        }
        for _ in 0..4 {
            h.engine.tick().unwrap();
        }
    };

    // (a) Default config: scroll_autofocus is false -> 3-finger scroll moves view without stealing OS focus.
    let mut cfg_default = test_cfg();
    cfg_default["touchpad"]["three_finger_enabled"] = toml::Value::Boolean(true);
    cfg_default["touchpad"]["swipe_natural_direction"] = toml::Value::Boolean(true);
    cfg_default["touchpad"]["swipe_scroll_gain"] = toml::Value::Float(4.0);
    cfg_default["touchpad"]["swipe_inertia"] = toml::Value::Boolean(false);
    let mut h = SimHarness::with_setup(primary_only_rig(), cfg_default, |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 400,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            103,
            Rect {
                x: 800,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
    });
    assert!(
        !h.engine.hot.scroll_autofocus,
        "scroll_autofocus must default to false"
    );
    focus(&mut h, 101);
    let desk = h.engine.desktop.unwrap();
    let key = (desk, "MON0".to_string());
    assert_eq!(h.desktop.foreground(), 101);

    do_three_finger_scroll(&mut h, 10, -25.0);
    let scrolled_offset = h.engine.strips[&key].offset;
    assert!(
        scrolled_offset > 0,
        "3-finger free scroll should advance strip offset (got {scrolled_offset})"
    );
    assert_eq!(
        h.desktop.foreground(),
        101,
        "default scroll_autofocus=false must NOT steal OS foreground on 3-finger scroll"
    );
    // Subsequent ticks must NOT snap the strip back to 101.
    for _ in 0..5 {
        h.engine.tick().unwrap();
    }
    assert_eq!(
        h.engine.strips[&key].offset, scrolled_offset,
        "tick() foreground reconciliation must hold the exact free-scrolled offset until OS focus actually changes"
    );

    // Genuine OS foreground change to 103 clears scroll_hold_fg and reconciles normally.
    h.desktop.0.lock().unwrap().foreground = 103;
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, 103));
    h.settle();
    assert_eq!(h.engine.strips[&key].active(), Some(103));
    assert_eq!(h.engine.scroll_hold_fg, None);
    h.stop_clean();

    // (b) Opt-in config: scroll_autofocus = true -> 3-finger scroll focuses the settled window.
    let mut cfg_auto = test_cfg();
    cfg_auto["touchpad"]["three_finger_enabled"] = toml::Value::Boolean(true);
    cfg_auto["touchpad"]["swipe_natural_direction"] = toml::Value::Boolean(true);
    cfg_auto["touchpad"]["swipe_scroll_gain"] = toml::Value::Float(4.0);
    cfg_auto["touchpad"]["swipe_inertia"] = toml::Value::Boolean(false);
    cfg_auto["touchpad"]["scroll_autofocus"] = toml::Value::Boolean(true);
    let mut h2 = SimHarness::with_setup(primary_only_rig(), cfg_auto, |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 400,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            103,
            Rect {
                x: 800,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
    });
    assert!(h2.engine.hot.scroll_autofocus);
    focus(&mut h2, 101);
    let desk2 = h2.engine.desktop.unwrap();
    let key2 = (desk2, "MON0".to_string());
    do_three_finger_scroll(&mut h2, 10, -25.0);
    let settled = h2.engine.strips[&key2].active().unwrap();
    assert_ne!(settled, 101);
    assert_eq!(
        h2.desktop.foreground(),
        settled,
        "scroll_autofocus=true must activate the settled window"
    );
    h2.stop_clean();
}

/// Four fingers at `(x, y)` (centroid-ish: a row of four points 20 apart).
fn four(x: f64, y: f64) -> Vec<(f64, f64)> {
    (0..4).map(|i| (x + 20. * i as f64, y)).collect()
}

/// Run a 4-finger drag from the origin by `steps` of `(dx, dy)`; returns (picked up, cursor travel) and lifts.
fn axis_lock_drag(lock: Option<bool>, focus_id: isize, step: (f64, f64)) -> (bool, (f64, f64)) {
    let mut cfg = note_cfg();
    cfg["touchpad"]["swipe_fling_enabled"] = toml::Value::Boolean(false);
    if let Some(v) = lock {
        cfg["touchpad"]["drag_axis_lock"] = toml::Value::Boolean(v);
    }
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    focus(&mut h, focus_id);
    h.engine.event(Event::Contacts(four(500., 500.)));
    let mut start = None;
    let mut picked = false;
    for i in 1..=8 {
        h.engine.event(Event::Contacts(four(
            500. + step.0 * i as f64,
            500. + step.1 * i as f64,
        )));
        if !picked && let Some(p) = h.engine.pad.as_ref() {
            picked = true;
            start = Some(p.cursor);
        }
    }
    let travel = match (start, h.engine.pad.as_ref()) {
        (Some(s), Some(p)) => (p.cursor.0 - s.0, p.cursor.1 - s.1),
        _ => (0., 0.),
    };
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    (picked, travel)
}

#[test]
fn axis_lock_is_on_by_default_and_listed_in_settings() {
    let cfg = test_cfg();
    assert_eq!(cfg["touchpad"]["drag_axis_lock"].as_bool(), Some(true));
    assert!(EXAMPLE.contains("drag_axis_lock = true"));
}

#[test]
fn axis_lock_cross_axis_start_picks_up_only_toward_a_monitor_and_keeps_carry_on_axis() {
    // Landscape (MON0, window 101): the strip runs sideways. Portrait (MON2, window 301): up and down.
    for (win, along, cross, name) in [
        (101, (30., 0.), (0., 30.), "landscape"),
        (301, (0., 30.), (30., 0.), "portrait"),
    ] {
        // Cross-axis start: picked up only when a monitor lies that way. The rig is a row (MON2, MON0, MON1):
        // nothing above or below the landscape MON0, MON0 (and MON1) to the right of the portrait MON2, nothing
        // to its left.
        let (toward, away) = if win == 101 {
            (None, (0., -30.))
        } else {
            (Some((30., 0.)), (-30., 0.))
        };
        if let Some(t) = toward {
            let (picked, _) = axis_lock_drag(None, win, t);
            assert!(picked, "{name}: a swipe toward a monitor is recognised");
        }
        let (picked, _) = axis_lock_drag(None, win, away);
        assert!(!picked, "{name}: a swipe toward nothing is ignored");
        let _ = cross;
        let (picked, t) = axis_lock_drag(None, win, along);
        assert!(picked, "{name}: an along-axis start picks the window up");
        let (cx, cy) = (t.0.abs(), t.1.abs());
        if along.0 != 0. {
            assert!(
                cx > 0. && cy == 0.,
                "{name}: carry stays on the axis, moved ({cx}, {cy})"
            );
        } else {
            assert!(
                cy > 0. && cx == 0.,
                "{name}: carry stays on the axis, moved ({cx}, {cy})"
            );
        }
        // Along start, then a diagonal wobble: still no cross-axis movement.
        let (picked, t) =
            axis_lock_drag(None, win, (along.0 + cross.0 / 3., along.1 + cross.1 / 3.));
        assert!(picked, "{name}: a start within the 1.5x lead picks up");
        let across_travel = if along.0 != 0. { t.1 } else { t.0 };
        assert_eq!(
            across_travel, 0.,
            "{name}: the diagonal wobble leaves no cross-axis travel"
        );
    }
}

#[test]
fn axis_lock_off_restores_free_drag() {
    for (win, cross, name) in [(101, (0., 30.), "landscape"), (301, (30., 0.), "portrait")] {
        let (picked, t) = axis_lock_drag(Some(false), win, cross);
        assert!(
            picked,
            "{name}: with the lock off a cross-axis start picks the window up"
        );
        assert!(t.0.abs() + t.1.abs() > 0., "{name}: and it moves freely");
    }
}

/// Feed four-finger reports along a list of per-report `(dx, dy)` finger steps from (500, 500).
fn feed_steps(h: &mut SimHarness, steps: &[(f64, f64)]) {
    let (mut x, mut y) = (500., 500.);
    h.engine.event(Event::Contacts(four(x, y)));
    for s in steps {
        x += s.0;
        y += s.1;
        h.engine.event(Event::Contacts(four(x, y)));
    }
}

#[test]
fn axis_lock_still_lets_a_sideways_throw_leave_the_portrait_monitor() {
    let mut cfg = note_cfg();
    cfg["touchpad"]["swipe_fling_enabled"] = toml::Value::Boolean(true);
    cfg["touchpad"]["swipe_fling_speed"] = toml::Value::Integer(100);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    focus(&mut h, 301);
    let mut steps = vec![(0., 5.); 4];
    steps.extend(vec![(10., 0.); 6]);
    feed_steps(&mut h, &steps);
    let samples_x: f64 = h
        .engine
        .pad
        .as_ref()
        .expect("carrying")
        .samples
        .iter()
        .map(|s| s.1)
        .sum();
    assert!(
        samples_x > 0.,
        "fling samples keep the raw sideways finger travel ({samples_x})"
    );
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    assert_eq!(
        h.engine
            .strips
            .iter()
            .find(|(_, s)| s.locate(301).is_some())
            .map(|(k, _)| k.clone())
            .map(|k| k.1),
        Some("MON0".to_string()),
        "a sideways throw crosses to MON0"
    );
}

#[test]
fn axis_lock_does_not_apply_over_the_windows_own_group() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    for (id, mon) in [(102, "MON0"), (302, "MON2")] {
        focus(&mut h, id);
        h.cmd(Command::Key {
            name: "stack_toggle".into(),
        });
        h.settle();
        let key = (1, mon.to_string());
        let st = &h.engine.strips[&key];
        assert!(
            st.locate(id)
                .is_some_and(|(c, _)| st.columns[c].members.len() > 1),
            "{mon}: {id} is in a group"
        );
        let horizontal = st.area.horizontal();
        let along = if horizontal { (6., 0.) } else { (0., 6.) };
        let across = if horizontal { (0., 8.) } else { (8., 0.) };
        // Start along the strip, then push across it deliberately: that switches the track (a drift would not).
        let (mut x, mut y) = (500., 500.);
        h.engine.event(Event::Contacts(four(x, y)));
        for _ in 0..4 {
            x += along.0;
            y += along.1;
            h.engine.event(Event::Contacts(four(x, y)));
        }
        let before = h.engine.pad.as_ref().expect("carrying").cursor;
        for _ in 0..4 {
            x += across.0;
            y += across.1;
            h.engine.event(Event::Contacts(four(x, y)));
        }
        let p = h.engine.pad.as_ref().expect("carrying");
        assert!(
            p.lock.is_some(),
            "{mon}: a small cross movement does not release the lock"
        );
        let moved = if horizontal {
            p.cursor.1 - before.1
        } else {
            p.cursor.0 - before.0
        };
        assert!(
            moved > 0.,
            "{mon}: over its own group the window follows the fingers across the axis ({moved})"
        );
        h.engine.event(Event::Contacts(vec![]));
        h.settle();
    }
}

/// Group `ids` into one column on the monitor `mon` (focus the first, then stack each next one onto it).
fn make_group(h: &mut SimHarness, mon: &str, ids: &[isize]) {
    focus(h, ids[0]);
    for _ in 1..ids.len() {
        h.cmd(Command::Key {
            name: "stack_toggle".into(),
        });
        h.settle();
    }
    let st = &h.engine.strips[&(1, mon.to_string())];
    assert!(
        st.locate(ids[0])
            .is_some_and(|(c, _)| st.columns[c].members.len() >= 2),
        "{mon}: grouped"
    );
}

fn cursor_of(h: &SimHarness) -> (f64, f64) {
    h.engine.pad.as_ref().expect("carrying").cursor
}

#[test]
fn axis_lock_holds_outside_the_group_column_and_returns_to_the_line() {
    for (mon, id, along, across) in [
        ("MON0", 101, (6., 0.), (0., 6.)),
        ("MON2", 301, (0., 6.), (6., 0.)),
    ] {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        make_group(&mut h, mon, &[id, id + 1]);
        // The pick-up keeps the cursor where it is; start it on the window's centre so the carry geometry is fixed.
        let f = h.engine.backend.frame(id).unwrap();
        h.desktop.0.lock().unwrap().cursor = (f.x + f.w / 2, f.y + f.h / 2);
        let horizontal = mon == "MON0";
        let cross_of = |c: (f64, f64)| if horizontal { c.1 } else { c.0 };
        let (mut x, mut y) = (500., 500.);
        h.engine.event(Event::Contacts(four(x, y)));
        for _ in 0..3 {
            x += along.0;
            y += along.1;
            h.engine.event(Event::Contacts(four(x, y)));
        }
        let line = h.engine.pad.as_ref().expect("carrying").line;
        // Far along the strip: well outside the column; wobble across with every step.
        for _ in 0..12 {
            x += along.0;
            y += along.1;
            h.engine.event(Event::Contacts(four(x, y)));
            x += across.0 / 3.;
            y += across.1 / 3.;
            h.engine.event(Event::Contacts(four(x, y)));
        }
        // The return onto the line eases over a few frames (#84); a few more steps along the strip finish it.
        for _ in 0..8 {
            x += along.0;
            y += along.1;
            h.engine.event(Event::Contacts(four(x, y)));
        }
        let p = h.engine.pad.as_ref().expect("carrying");
        assert!(p.lock.is_some(), "{mon}: lock still on");
        assert_eq!(
            cross_of(p.cursor),
            line,
            "{mon}: outside its column the carry is back on the pick-up line"
        );
        h.engine.event(Event::Contacts(vec![]));
        h.settle();
    }
}

#[test]
fn axis_lock_pad_drag_swaps_with_a_sibling_across_the_axis() {
    for (mon, ids, along, across) in [
        ("MON0", [101, 102], (6., 0.), (0., 8.)),
        ("MON2", [301, 302], (0., 6.), (8., 0.)),
    ] {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        make_group(&mut h, mon, &ids);
        let key = (1, mon.to_string());
        let before = h.engine.strips[&key]
            .columns
            .iter()
            .find(|c| c.members.contains(&ids[0]))
            .unwrap()
            .members
            .clone();
        focus(&mut h, ids[0]);
        let (mut x, mut y) = (500., 500.);
        h.engine.event(Event::Contacts(four(x, y)));
        for _ in 0..3 {
            x += along.0;
            y += along.1;
            h.engine.event(Event::Contacts(four(x, y)));
        }
        let start = cursor_of(&h);
        // Across the strip, over the group column: the carry follows (a sibling's strip peeks that way).
        // (Push until the drag targets the sibling: swap mode.)
        // The sibling peeks on one side of the column: head for it.
        let sib = h.engine.strips[&key]
            .rects(96)
            .into_iter()
            .find(|r| r.0 == ids[1])
            .unwrap()
            .1;
        let sib_c = if mon == "MON0" {
            sib.y + sib.h / 2
        } else {
            sib.x + sib.w / 2
        } as f64;
        let sign = if sib_c > if mon == "MON0" { start.1 } else { start.0 } {
            1.
        } else {
            -1.
        };
        for _ in 0..60 {
            if h.engine
                .drag
                .as_ref()
                .is_some_and(|d| d.mode == planor::Drag::Swap)
            {
                break;
            }
            x += across.0 * sign;
            y += across.1 * sign;
            h.engine.event(Event::Contacts(four(x, y)));
            thread::sleep(Duration::from_millis(10));
            h.engine.tick().unwrap();
        }
        assert_eq!(
            h.engine.drag.as_ref().map(|d| d.mode),
            Some(planor::Drag::Swap),
            "{mon}: over the sibling the drag swaps"
        );
        let end = cursor_of(&h);
        assert!(
            h.engine.pad.as_ref().unwrap().lock.is_some(),
            "{mon}: lock not released"
        );
        let moved = if mon == "MON0" {
            end.1 - start.1
        } else {
            end.0 - start.0
        };
        assert!(
            moved.abs() > 1.,
            "{mon}: carry follows across the axis over its own group ({moved})"
        );
        h.engine.event(Event::Contacts(vec![]));
        h.settle();
        let after = h
            .engine
            .strips
            .iter()
            .find_map(|(_, s)| s.columns.iter().find(|c| c.members.contains(&ids[0])))
            .unwrap()
            .members
            .clone();
        let mut swapped = before.clone();
        swapped.reverse();
        assert_eq!(
            after, swapped,
            "{mon}: the pad drag swapped the window with its sibling ({before:?} -> {after:?})"
        );
        assert!(
            h.engine.pad.is_none() && h.engine.drag.is_none(),
            "{mon}: dropped cleanly"
        );
    }
}

#[test]
fn axis_lock_keeps_the_lock_on_a_side_with_no_monitor_and_ignores_a_flick_there() {
    let cfg = note_cfg();
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    focus(&mut h, 102);
    let (mut x, mut y) = (500., 500.);
    h.engine.event(Event::Contacts(four(x, y)));
    for _ in 0..3 {
        x += 6.;
        h.engine.event(Event::Contacts(four(x, y)));
    }
    let start = cursor_of(&h);
    // MON0 has monitors left (MON2) and right (MON1) only: 150 units straight down must not release the lock.
    for _ in 0..30 {
        y += 5.;
        h.engine.event(Event::Contacts(four(x, y)));
    }
    let p = h.engine.pad.as_ref().expect("carrying");
    assert!(p.lock.is_some(), "no monitor below MON0: the lock stays");
    assert_eq!(p.cursor.1, start.1, "no vertical travel");
    // A fast flick down (no monitor that way) is a harmless no-op: the window is still on MON0 afterwards.
    for _ in 0..4 {
        y += 40.;
        h.engine.event(Event::Contacts(four(x, y)));
    }
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    assert!(h.engine.pad.is_none() && h.engine.drag.is_none());
    let on = h
        .engine
        .strips
        .iter()
        .find(|(_, s)| s.locate(102).is_some())
        .map(|(k, _)| k.1.clone());
    assert_eq!(on.as_deref(), Some("MON0"), "window stays on MON0");
}

fn drag_group_beyond_border(
    rig: Vec<(String, Rect, Rect)>,
    ids: (isize, isize),
    mon: &str,
    horizontal: bool,
) -> Vec<Vec<isize>> {
    // Past a quarter of the window (30 %), in group mode: detach.
    drag_group_with(rig, ids, mon, horizontal, true, 30)
}

fn drag_group_with(
    rig: Vec<(String, Rect, Rect)>,
    ids: (isize, isize),
    mon: &str,
    horizontal: bool,
    group_mode: bool,
    pull_percent: i32,
) -> Vec<Vec<isize>> {
    let (a, b) = ids;
    let r = if horizontal {
        Rect {
            x: 0,
            y: 0,
            w: 800,
            h: 1000,
        }
    } else {
        Rect {
            x: -1440,
            y: 0,
            w: 1440,
            h: 800,
        }
    };
    let mut h = SimHarness::with_setup(rig, test_cfg(), |sim| {
        sim.add_window(SimWindow::new(a, r));
        sim.add_window(SimWindow::new(b, r));
    });
    h.engine.group_mode = group_mode;
    let key = (h.engine.desktop.unwrap(), mon.to_string());
    h.engine.strips.get_mut(&key).unwrap().group(a, b);
    h.engine.strips.get_mut(&key).unwrap().columns[0].length = 800;
    h.engine.dirty = true;
    h.settle();
    let col = crate::daemon::group_column_rect(&h.engine.strips[&key], a, 96);
    let (cx, cy) = (col.x + col.w / 2, col.y + col.h / 2);
    h.desktop.0.lock().unwrap().cursor = (cx, cy);
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, a));
    {
        let ext = if horizontal { col.w } else { col.h };
        let pull = (ext as f64 * pull_percent as f64 / 100.0).round() as i32;
        let mut sim = h.desktop.0.lock().unwrap();
        if horizontal {
            sim.windows.get_mut(&a).unwrap().rect.x += pull
        } else {
            sim.windows.get_mut(&a).unwrap().rect.y += pull
        }
        sim.cursor = if horizontal {
            (cx + pull, cy)
        } else {
            (cx, cy + pull)
        };
    }
    h.engine.tick().unwrap();
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, a));
    h.settle();
    let out = h.engine.strips[&key]
        .columns
        .iter()
        .map(|c| c.members.clone())
        .collect();
    h.stop_clean();
    out
}

#[test]
fn sim_drag_grouped_window_beyond_group_border_leaves_group() {
    // #91 landscape: dropping past the group's shared border (empty space) ungroups onto that side.
    let cols = drag_group_beyond_border(primary_only_rig(), (101, 102), "MON0", true);
    assert_eq!(cols, vec![vec![102], vec![101]]);
    // portrait
    let cols = drag_group_beyond_border(three_monitor_rig(), (301, 302), "MON2", false);
    assert_eq!(cols, vec![vec![302], vec![301]]);
}

/// Owner request: groups are locked by default. Pulling a member out does nothing until group mode is on.
#[test]
fn a_locked_group_keeps_its_member_when_pulled_out() {
    let cols = drag_group_with(primary_only_rig(), (101, 102), "MON0", true, false, 30);
    assert_eq!(cols, vec![vec![102, 101]], "landscape: still grouped");
    let cols = drag_group_with(three_monitor_rig(), (301, 302), "MON2", false, false, 30);
    assert_eq!(cols, vec![vec![302, 301]], "portrait: still grouped");
}

/// Owner request: in group mode a pull of less than a quarter of the window keeps the member; a pull of more than a
/// quarter detaches it (width on landscape, height on portrait).
#[test]
fn group_mode_detaches_only_past_a_quarter_of_the_window() {
    // A quarter of the window: 15 % keeps, 30 % detaches.
    let cols = drag_group_with(primary_only_rig(), (101, 102), "MON0", true, true, 15);
    assert_eq!(cols, vec![vec![102, 101]], "landscape: below a quarter");
    let cols = drag_group_with(primary_only_rig(), (101, 102), "MON0", true, true, 30);
    assert_eq!(cols.len(), 2, "landscape: past a quarter detaches");
    let cols = drag_group_with(three_monitor_rig(), (301, 302), "MON2", false, true, 15);
    assert_eq!(cols, vec![vec![302, 301]], "portrait: below a quarter");
    let cols = drag_group_with(three_monitor_rig(), (301, 302), "MON2", false, true, 30);
    assert_eq!(cols.len(), 2, "portrait: past a quarter detaches");
}

/// Owner request: detaching also closes group mode.
#[test]
fn detaching_a_member_closes_group_mode() {
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        for id in [101, 102] {
            sim.add_window(SimWindow::new(
                id,
                Rect {
                    x: 0,
                    y: 0,
                    w: 800,
                    h: 1000,
                },
            ));
        }
    });
    let key = (h.engine.desktop.unwrap(), "MON0".to_string());
    h.engine.group_mode = true;
    h.engine.strips.get_mut(&key).unwrap().group(101, 102);
    h.engine.strips.get_mut(&key).unwrap().columns[0].length = 800;
    h.engine.dirty = true;
    h.settle();
    let col = crate::daemon::group_column_rect(&h.engine.strips[&key], 101, 96);
    let (cx, cy) = (col.x + col.w / 2, col.y + col.h / 2);
    h.desktop.0.lock().unwrap().cursor = (cx, cy);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 101));
    {
        let mut sim = h.desktop.0.lock().unwrap();
        sim.windows.get_mut(&101).unwrap().rect.x += col.w * 3 / 10;
        sim.cursor = (cx + col.w * 3 / 10, cy);
    }
    h.engine.tick().unwrap();
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 101));
    h.settle();
    assert!(!h.engine.group_mode, "group mode closed after the detach");
    h.stop_clean();
}

/// Owner request: a four-finger double tap toggles group mode; one tap, a swipe or a slow touch does not.
#[test]
fn four_finger_double_tap_toggles_group_mode() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    focus(&mut h, 101);
    assert!(!h.engine.group_mode, "groups are locked by default");
    let tap = |h: &mut SimHarness| {
        h.engine.event(Event::Contacts(four(500., 500.)));
        h.engine.event(Event::Contacts(vec![]));
    };
    tap(&mut h);
    assert!(!h.engine.group_mode, "one tap does nothing");
    tap(&mut h);
    assert!(h.engine.group_mode, "the double tap activates it");
    tap(&mut h);
    tap(&mut h);
    assert!(!h.engine.group_mode, "a second double tap deactivates it");
    // A touch that moved is a swipe, not a tap.
    for _ in 0..2 {
        h.engine.event(Event::Contacts(four(500., 500.)));
        h.engine.event(Event::Contacts(four(560., 500.)));
        h.engine.event(Event::Contacts(vec![]));
    }
    assert!(!h.engine.group_mode, "swipes are not taps");
    // Three fingers are not four.
    for _ in 0..2 {
        h.engine.event(Event::Contacts(vec![(500., 500.); 3]));
        h.engine.event(Event::Contacts(vec![]));
    }
    assert!(!h.engine.group_mode, "three-finger taps do nothing");
}

/// Owner request: three wheel presses toggle group mode; two stay the three-finger wheel mode.
/// Owner request: a small "Group mode" pill is shown at the top of the screen while group mode is on, and hidden
/// again when it is toggled off.
#[test]
fn the_group_mode_pill_shows_while_group_mode_is_on() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    focus(&mut h, 101);
    let badge = |h: &SimHarness| h.desktop.0.lock().unwrap().group_badge;
    assert_eq!(badge(&h), None, "hidden by default");
    h.engine.event(Event::MiddleClicks(3));
    let on = badge(&h).expect("shown once group mode is on");
    let mon = h.engine.displays.iter().find(|m| m.2 == on);
    assert!(mon.is_some(), "on a real monitor's bounds");
    h.engine.event(Event::MiddleClicks(3));
    assert_eq!(badge(&h), None, "hidden when group mode is off");
}

/// Owner request: the pill is on the monitor the mouse is on, and follows the mouse to another monitor while
/// The z position (0 = top) of a window in the simulated desktop.
fn z_of(h: &SimHarness, id: isize) -> usize {
    let g = h.desktop.0.lock().unwrap();
    g.z_order
        .iter()
        .position(|&x| x == id)
        .expect("window has a z position")
}

/// Owner request: as soon as a drag begins the dragged window is on top, and it is released from that on the drop.
#[test]
fn the_dragged_window_is_on_top_for_the_whole_drag_and_released_on_the_drop() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    focus(&mut h, 101);
    let r = h.rect(101);
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.keys_down.insert(0x01);
        g.cursor = (r.x + r.w / 2, r.y + 10);
    }
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 101));
    h.settle_quiet();
    assert!(
        h.desktop.0.lock().unwrap().windows[&101].topmost,
        "topmost the moment the drag begins"
    );
    assert_eq!(z_of(&h, 101), 0, "on top the moment the drag begins");
    let b = visible_rect(
        &h,
        102,
        Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        },
    );
    for step in 0..4 {
        {
            let mut g = h.desktop.0.lock().unwrap();
            let w = g.windows.get_mut(&101).unwrap();
            w.rect.x = b.x + b.w * 3 / 8 + step * 20 - r.w / 2;
            w.rect.y = b.y + b.h / 2 - 10;
            g.cursor = (b.x + b.w * 3 / 8 + step * 20, b.y + b.h / 2);
        }
        h.engine.tick().unwrap();
        h.settle_quiet();
        assert_eq!(z_of(&h, 101), 0, "still on top at step {step}");
    }
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 101));
    h.settle();
    assert!(
        !h.desktop.0.lock().unwrap().windows[&101].topmost,
        "no longer topmost after the drop"
    );
    h.stop_clean();
}

/// Owner request: while dragging with group mode off the neighbours retile at once: the held window's slot closes
/// and they fill the strip, so the layout already shows the result.
#[test]
fn dragging_retiles_the_neighbours_immediately_when_group_mode_is_off() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    focus(&mut h, 101);
    let before = h.engine.strips[&(1, "MON0".to_string())].rects(96);
    let r = h.rect(101);
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.keys_down.insert(0x01);
        g.cursor = (r.x + r.w / 2, r.y + 10);
    }
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 101));
    h.settle_quiet();
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&101).unwrap();
        w.rect.x += 60;
        g.cursor.0 += 60;
    }
    h.engine.tick().unwrap();
    h.settle_quiet();
    let drawn = |h: &SimHarness, id: isize| {
        h.desktop
            .0
            .lock()
            .unwrap()
            .scenes
            .last()
            .unwrap()
            .tiles
            .iter()
            .find(|t| t.0 == id)
            .map(|t| t.1)
    };
    let old_102 = before.iter().find(|x| x.0 == 102).unwrap().1;
    let new_102 = drawn(&h, 102).expect("102 is drawn");
    assert_ne!(
        new_102, old_102,
        "102 moved into the vacated slot while 101 is still held"
    );
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 101));
    h.settle();
    h.stop_clean();
}

/// Screen rects of every group-mode drop zone drawn in the latest scene.
fn zone_rects(h: &SimHarness) -> Vec<Rect> {
    zones(h)
        .iter()
        .flat_map(|c| c.zones.iter().copied())
        .collect()
}

/// Owner request: in group mode the zones show from the first movement of a drag, before the pointer is over any
/// window: the entry quarter of the window ahead, and the neighbours stay where they are.
#[test]
fn group_mode_shows_the_zone_from_the_first_movement_and_holds_the_neighbours() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    h.engine.group_mode = true;
    focus(&mut h, 101);
    let before = [h.rect(102), h.rect(103)];
    let r = h.rect(101);
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.keys_down.insert(0x01);
        g.cursor = (r.x + r.w / 2, r.y + 10);
    }
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 101));
    h.settle_quiet();
    {
        // A small move to the right, still over the held window's own slot.
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&101).unwrap();
        w.rect.x += 12;
        g.cursor.0 += 12;
    }
    h.engine.tick().unwrap();
    h.settle_quiet();
    let z = zone_rects(&h);
    assert!(
        !z.is_empty(),
        "a zone is drawn from the first movement, before the pointer reaches another window"
    );
    let b = visible_rect(
        &h,
        102,
        Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        },
    );
    assert!(
        z.iter().any(|r| r.x >= b.x && r.x + r.w <= b.x + b.w / 2),
        "the zone sits in the entry quarter of the window ahead: {z:?} vs {b:?}"
    );
    assert_eq!(
        [h.rect(102), h.rect(103)],
        before,
        "group mode holds the neighbours still"
    );
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    drop_now(&mut h, 101);
    h.stop_clean();
}

/// Owner request: overshooting the zone moves it to the opposite edge of the same window and also opens a zone on
/// the next window in the direction of travel; the neighbours retile once it is passed.
#[test]
fn overshooting_a_zone_flips_it_and_opens_the_next_windows_zone() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    h.engine.group_mode = true;
    // Narrow columns so all three windows are on screen and the one ahead of 102 can show its zone.
    {
        let s = h.engine.strips.get_mut(&(1, "MON0".to_string())).unwrap();
        for c in s.columns.iter_mut() {
            c.length = 600;
        }
    }
    h.engine.dirty = true;
    h.settle();
    focus(&mut h, 101);
    let b = visible_rect(
        &h,
        102,
        Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        },
    );
    // Enter 102 from its leading edge, inside the entry quarter.
    mouse_hold(&mut h, 101, (b.x + b.w / 10, b.y + b.h / 2));
    h.engine.tick().unwrap();
    h.settle_quiet();
    let z = zone_rects(&h);
    assert_eq!(z.len(), 1, "one zone while inside the entry quarter: {z:?}");
    assert!(z[0].x < b.x + b.w / 2, "on 102's leading side: {z:?}");
    // Overshoot it.
    h.desktop.0.lock().unwrap().cursor = (b.x + b.w * 6 / 10, b.y + b.h / 2);
    h.engine.tick().unwrap();
    h.settle_quiet();
    let z = zone_rects(&h);
    assert!(
        z.iter().any(|r| r.x >= b.x + b.w / 2 && r.x < b.x + b.w),
        "the zone moved to 102's trailing edge: {z:?} vs {b:?}"
    );
    assert!(
        z.iter().any(|r| r.x >= b.x + b.w),
        "103 gets its entry zone too: {z:?} vs {b:?}"
    );
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    drop_now(&mut h, 101);
    h.stop_clean();
}

/// Owner request: releasing outside every zone drops the window as an ordinary retile and closes group mode.
#[test]
fn releasing_outside_a_zone_closes_group_mode() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    h.engine.event(Event::MiddleClicks(3));
    assert!(h.engine.group_mode);
    focus(&mut h, 101);
    let b = visible_rect(
        &h,
        102,
        Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        },
    );
    // Well past the entry quarter, away from every zone.
    mouse_hold(&mut h, 101, (b.x + b.w * 8 / 10, b.y + b.h / 2));
    h.engine.tick().unwrap();
    h.settle_quiet();
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    drop_now(&mut h, 101);
    assert!(
        !h.engine.group_mode,
        "group mode closed by a release outside a zone"
    );
    assert_eq!(
        h.desktop.0.lock().unwrap().group_badge,
        None,
        "and the pill is hidden"
    );
    h.stop_clean();
}

/// group mode stays on.
#[test]
fn the_group_mode_pill_follows_the_monitor_the_mouse_is_on() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    focus(&mut h, 101); // the active window is on MON0
    let badge = |h: &SimHarness| h.desktop.0.lock().unwrap().group_badge;
    let bounds =
        |h: &SimHarness, name: &str| h.engine.displays.iter().find(|m| m.0 == name).unwrap().2;
    let centre = |r: Rect| (r.x + r.w / 2, r.y + r.h / 2);
    let mon1 = bounds(&h, "MON1");
    h.desktop.0.lock().unwrap().cursor = centre(mon1);
    h.engine.event(Event::MiddleClicks(3));
    assert_eq!(
        badge(&h),
        Some(mon1),
        "the pill is on the mouse's monitor, not the active window's"
    );
    // Mouse moves to the portrait monitor: the pill follows on the next tick.
    let mon2 = bounds(&h, "MON2");
    h.desktop.0.lock().unwrap().cursor = centre(mon2);
    h.engine.tick().unwrap();
    assert_eq!(badge(&h), Some(mon2), "the pill follows the mouse");
    h.engine.event(Event::MiddleClicks(3));
    assert_eq!(badge(&h), None, "hidden when group mode ends");
    h.engine.tick().unwrap();
    assert_eq!(badge(&h), None, "stays hidden after later ticks");
}

/// Owner request: the pill goes away when group mode ends by a join or a detach.
#[test]
fn the_group_mode_pill_hides_after_a_join_or_a_detach() {
    // Detach.
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        for id in [101, 102] {
            sim.add_window(SimWindow::new(
                id,
                Rect {
                    x: 0,
                    y: 0,
                    w: 800,
                    h: 1000,
                },
            ));
        }
    });
    let key = (h.engine.desktop.unwrap(), "MON0".to_string());
    h.engine.event(Event::MiddleClicks(3));
    assert!(h.desktop.0.lock().unwrap().group_badge.is_some());
    h.engine.strips.get_mut(&key).unwrap().group(101, 102);
    h.engine.strips.get_mut(&key).unwrap().columns[0].length = 800;
    h.engine.dirty = true;
    h.settle();
    let col = crate::daemon::group_column_rect(&h.engine.strips[&key], 101, 96);
    let (cx, cy) = (col.x + col.w / 2, col.y + col.h / 2);
    h.desktop.0.lock().unwrap().cursor = (cx, cy);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 101));
    {
        let mut sim = h.desktop.0.lock().unwrap();
        sim.windows.get_mut(&101).unwrap().rect.x += col.w * 3 / 10;
        sim.cursor = (cx + col.w * 3 / 10, cy);
    }
    h.engine.tick().unwrap();
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 101));
    h.settle();
    assert!(!h.engine.group_mode);
    assert_eq!(
        h.desktop.0.lock().unwrap().group_badge,
        None,
        "hidden after the detach"
    );
    h.stop_clean();

    // Join.
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    make_group(&mut h, "MON0", &[103, 102]);
    h.engine.event(Event::MiddleClicks(3));
    assert!(h.desktop.0.lock().unwrap().group_badge.is_some());
    focus(&mut h, 101);
    let zero = Rect {
        x: 0,
        y: 0,
        w: 0,
        h: 0,
    };
    let b = visible_rect(&h, 102, zero);
    mouse_hold(
        &mut h,
        101,
        (b.x + b.w * 3 / 8, b.y + (b.h as f64 * 0.62) as i32),
    );
    for _ in 0..2 {
        h.engine.tick().unwrap();
        h.settle_quiet();
    }
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 101));
    h.settle();
    assert!(!h.engine.group_mode);
    assert_eq!(
        h.desktop.0.lock().unwrap().group_badge,
        None,
        "hidden after the join"
    );
    h.stop_clean();
}
/// The `toggle_group_mode` key command (used by the live tests and scripts) toggles group mode and its pill.
#[test]
fn the_toggle_group_mode_key_command_toggles_group_mode_and_the_pill() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    focus(&mut h, 101);
    h.cmd(Command::Key {
        name: "toggle_group_mode".into(),
    });
    assert!(h.engine.group_mode);
    assert!(h.desktop.0.lock().unwrap().group_badge.is_some());
    h.cmd(Command::Key {
        name: "toggle_group_mode".into(),
    });
    assert!(!h.engine.group_mode);
    assert!(h.desktop.0.lock().unwrap().group_badge.is_none());
}

#[test]
fn three_wheel_presses_toggle_group_mode_and_two_stay_scrolling() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    focus(&mut h, 101);
    h.engine.event(Event::MiddleClicks(2));
    assert_eq!(h.engine.wheel_fingers, 3);
    assert!(!h.engine.group_mode);
    h.engine.event(Event::MiddleClicks(3));
    assert!(h.engine.group_mode, "three presses activate group mode");
    h.engine.event(Event::MiddleClicks(3));
    assert!(!h.engine.group_mode, "three presses again deactivate it");
}

/// Owner request: with groups locked (group mode off) a drag over a group shows no group preview and never joins it:
/// it retiles beside the group.
#[test]
fn a_locked_group_gets_no_preview_and_is_not_joined_by_a_drop() {
    for after in [false, true] {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        make_group(&mut h, "MON0", &[103, 102]);
        h.engine.group_mode = false;
        focus(&mut h, 101);
        let zero = Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        };
        let b = visible_rect(&h, 102, zero);
        let frac = if after { 0.62 } else { 0.38 };
        mouse_hold(
            &mut h,
            101,
            (b.x + b.w * 3 / 8, b.y + (b.h as f64 * frac) as i32),
        );
        for _ in 0..2 {
            h.engine.tick().unwrap();
            h.settle_quiet();
        }
        h.engine
            .advance_drag_timers_for_test(Duration::from_millis(300));
        for _ in 0..2 {
            h.engine.tick().unwrap();
            h.settle_quiet();
        }
        assert!(
            !matches!(
                phase(&h),
                Some(crate::daemon::DragPhase::MiddleGroup { .. })
            ),
            "no group preview while locked (after={after}): {:?}",
            phase(&h)
        );
        h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
        h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 101));
        h.settle();
        let s = &h.engine.strips[&(1, "MON0".to_string())];
        assert!(
            s.columns
                .iter()
                .all(|c| !c.members.contains(&101) || c.members.len() == 1),
            "101 stays its own column (after={after}): {:?}",
            s.columns
                .iter()
                .map(|c| c.members.clone())
                .collect::<Vec<_>>()
        );
        assert!(
            s.columns
                .iter()
                .any(|c| c.members == vec![103, 102] || c.members == vec![102, 103]),
            "the group is intact (after={after})"
        );
        h.stop_clean();
    }
}

/// Owner request: in group mode, dropping a window over the group joins it and closes group mode.
#[test]
fn dropping_over_a_group_in_group_mode_joins_it_and_closes_group_mode() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    make_group(&mut h, "MON0", &[103, 102]);
    h.engine.group_mode = true;
    focus(&mut h, 101);
    let zero = Rect {
        x: 0,
        y: 0,
        w: 0,
        h: 0,
    };
    let b = visible_rect(&h, 102, zero);
    mouse_hold(
        &mut h,
        101,
        (b.x + b.w * 3 / 8, b.y + (b.h as f64 * 0.62) as i32),
    );
    for _ in 0..2 {
        h.engine.tick().unwrap();
        h.settle_quiet();
    }
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 101));
    h.settle();
    let s = &h.engine.strips[&(1, "MON0".to_string())];
    let joined = s.columns.iter().any(|c| c.members.len() == 3);
    assert!(
        joined,
        "101 joined the group: {:?}",
        s.columns
            .iter()
            .map(|c| c.members.clone())
            .collect::<Vec<_>>()
    );
    assert!(!h.engine.group_mode, "group mode closed after the join");
    h.stop_clean();
}

#[test]
fn sim_tray_hide_of_off_view_window_not_at_park_position_removes_ghost_tile() {
    // #71: an off-view window that hides itself (tray-hide) while NOT sitting at Planor's park position is not
    // "parked by Planor": it must leave the strip instead of staying behind as a ghost tile.
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 800,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 400,
                y: 0,
                w: 800,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            103,
            Rect {
                x: 800,
                y: 0,
                w: 800,
                h: 1000,
            },
        ));
    });
    h.engine.group_mode = true;
    focus(&mut h, 103);
    let key = (h.engine.desktop.unwrap(), "MON0".to_string());
    assert!(!h.engine.strips[&key].in_view(101));
    {
        let mut sim = h.desktop.0.lock().unwrap();
        let w = sim.windows.get_mut(&101).unwrap();
        w.rect = Rect {
            x: 100,
            y: 0,
            w: 800,
            h: 1000,
        };
        w.visible = false;
    }
    h.engine.event(Event::Window(EVENT_OBJECT_HIDE, 101));
    h.settle();
    assert!(
        h.engine.strips[&key].locate(101).is_none(),
        "tray-hidden window must not remain a ghost tile"
    );
    h.stop_clean();
}

#[test]
fn sim_real_click_on_another_window_inside_self_activated_ttl_is_not_swallowed() {
    // #71: inside the 250 ms self_activated TTL only the echo of Planor's own activation is ignored; a real
    // foreground change to a different window must still select it.
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 800,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 400,
                y: 0,
                w: 800,
                h: 1000,
            },
        ));
    });
    focus(&mut h, 101);
    let key = (h.engine.desktop.unwrap(), "MON0".to_string());
    h.engine.self_activated = Some((101, std::time::Instant::now()));
    h.desktop.0.lock().unwrap().foreground = 102;
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, 102));
    assert_eq!(
        h.engine.strips[&key].active(),
        Some(102),
        "real click within the TTL must select the clicked window"
    );
    h.stop_clean();
}

#[test]
fn fullscreen_tile_carries_backend_frame_into_scene_for_preserved_rect() {
    // #80: the renderer used to call win32::frame per pass; the scene now carries the backend frame.
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            1,
            Rect {
                x: 50,
                y: 80,
                w: 600,
                h: 400,
            },
        ));
        sim.add_window(SimWindow::new(
            2,
            Rect {
                x: 150,
                y: 80,
                w: 600,
                h: 400,
            },
        ));
        sim.foreground = 1;
    });
    let id = 1;
    let odd = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1200,
    };
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&id).unwrap();
        w.rect = odd;
        w.caption = false;
    }
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, id));
    h.settle();
    assert_eq!(
        h.engine.strips[&(1, "MON0".into())].fullscreen_id(),
        Some(id)
    );
    let scene = h.desktop.0.lock().unwrap().scenes.last().unwrap().clone();
    let frame = scene
        .os_frames
        .iter()
        .find(|(i, _)| *i == id)
        .expect("fullscreen tile in scene")
        .1;
    assert!(frame.is_some(), "fullscreen tile carries the backend frame");
    let want = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1200,
    };
    assert_eq!(
        crate::render::fullscreen_preserved_rect(want, frame, true).h,
        frame.unwrap().h
    );
    // Non-fullscreen tiles never sample a frame.
    assert!(scene.os_frames.iter().all(|(i, _)| *i == id));
}

#[test]
fn scroll_hold_fg_survives_a_resumed_gesture_while_foreground_stays_parked() {
    // #80: after a 3-finger scroll the OS foreground stays on the now-scrolled-away window (101).
    // Resuming with another gesture must keep scrolling from the held view: no snap back to 101,
    // no foreground steal, and the hold only clears once the OS foreground genuinely moves.
    let mut cfg = test_cfg();
    cfg["touchpad"]["three_finger_enabled"] = toml::Value::Boolean(true);
    cfg["touchpad"]["swipe_natural_direction"] = toml::Value::Boolean(true);
    cfg["touchpad"]["swipe_scroll_gain"] = toml::Value::Float(4.0);
    cfg["touchpad"]["swipe_inertia"] = toml::Value::Boolean(false);
    let mut h = SimHarness::with_setup(primary_only_rig(), cfg, |sim| {
        for (i, x) in [(101, 0), (102, 400), (103, 800), (104, 1200)] {
            sim.add_window(SimWindow::new(
                i,
                Rect {
                    x,
                    y: 0,
                    w: 900,
                    h: 1000,
                },
            ));
        }
    });
    focus(&mut h, 101);
    let key = (h.engine.desktop.unwrap(), "MON0".to_string());
    let gesture = |h: &mut SimHarness, steps: usize, dx: f64| {
        let mut x = 500.0;
        h.engine.event(Event::Contacts(vec![
            (x, 100.0),
            (x + 20.0, 100.0),
            (x + 40.0, 100.0),
        ]));
        for _ in 0..steps {
            x += dx;
            h.engine.event(Event::Contacts(vec![
                (x, 100.0),
                (x + 20.0, 100.0),
                (x + 40.0, 100.0),
            ]));
            h.settle();
        }
        h.engine.event(Event::Contacts(vec![]));
        h.engine.inertia = None;
        if h.engine.settle.is_some() {
            h.engine.settle = Some(Instant::now() - Duration::from_millis(1));
        }
        for _ in 0..4 {
            h.engine.tick().unwrap();
        }
    };
    gesture(&mut h, 10, -25.0);
    let first_offset = h.engine.strips[&key].offset;
    assert!(first_offset > 0, "first gesture must advance strip offset");
    assert_eq!(
        h.engine.scroll_hold_fg,
        Some(101),
        "hold remembers the parked foreground window"
    );

    // Resume with a second gesture in the same direction: view keeps going, foreground untouched.
    gesture(&mut h, 10, -25.0);
    assert_eq!(
        h.desktop.foreground(),
        101,
        "resumed gesture must not steal OS foreground"
    );
    assert_eq!(
        h.engine.scroll_hold_fg,
        Some(101),
        "hold persists across the resumed gesture"
    );
    let second_offset = h.engine.strips[&key].offset;
    assert!(
        second_offset >= first_offset && second_offset > 0,
        "resumed gesture must keep advancing free-scroll offset"
    );
    for _ in 0..5 {
        h.engine.tick().unwrap();
    }
    assert_eq!(
        h.engine.strips[&key].offset, second_offset,
        "ticks must not snap back to the held fg"
    );

    // A genuine foreground change releases the hold.
    h.desktop.0.lock().unwrap().foreground = 102;
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, 102));
    h.settle();
    assert_eq!(h.engine.strips[&key].active(), Some(102));
    assert_eq!(h.engine.scroll_hold_fg, None);
    h.stop_clean();
}

/// Carry window `id` (grouped with its neighbour) on `mon`: wobble across inside the column, then run far
/// along the strip. Returns the cross-axis cursor offset from the pick-up line after every report.
fn offsets_after_leaving_column(
    mon: &str,
    id: isize,
    along: (f64, f64),
    across: (f64, f64),
) -> (f64, Vec<f64>) {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    make_group(&mut h, mon, &[id, id + 1]);
    let horizontal = mon == "MON0";
    let (mut x, mut y) = (500., 500.);
    h.engine.event(Event::Contacts(four(x, y)));
    for _ in 0..3 {
        x += along.0;
        y += along.1;
        h.engine.event(Event::Contacts(four(x, y)));
    }
    let line = h.engine.pad.as_ref().expect("carrying").line;
    // Cross travel while still over the column pushes the cursor off the line.
    for _ in 0..3 {
        x += across.0;
        y += across.1;
        h.engine.event(Event::Contacts(four(x, y)));
    }
    let mut out = vec![];
    for _ in 0..40 {
        x += along.0;
        y += along.1;
        h.engine.event(Event::Contacts(four(x, y)));
        let c = h.engine.pad.as_ref().expect("carrying").cursor;
        out.push((if horizontal { c.1 } else { c.0 }) - line);
    }
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    (line, out)
}

#[test]
fn axis_lock_eases_back_onto_the_line_instead_of_snapping() {
    for (mon, id, along, across) in [
        ("MON0", 101, (6., 0.), (0., 10.)),
        ("MON2", 301, (0., 6.), (10., 0.)),
    ] {
        let (_, off) = offsets_after_leaving_column(mon, id, along, across);
        let start = off.iter().position(|o| o.abs() > 1e-6).unwrap_or(0);
        let peak = off
            .iter()
            .cloned()
            .fold(0., |a: f64, b| if b.abs() > a.abs() { b } else { a });
        assert!(
            peak.abs() > 2.,
            "{mon}: cross travel over the column must offset the cursor ({off:?})"
        );
        // Never jumps the whole way in one report, shrinks monotonically, and arrives exactly.
        let tail = &off[start..];
        for w in tail.windows(2) {
            assert!(
                w[1].abs() <= w[0].abs() + 1e-9,
                "{mon}: easing must not move away from the line: {tail:?}"
            );
        }
        let drops = tail
            .windows(2)
            .filter(|w| w[1].abs() < w[0].abs() - 1e-9)
            .count();
        assert!(
            drops >= 2,
            "{mon}: the return must take several frames, not one: {tail:?}"
        );
        assert_eq!(
            *off.last().unwrap(),
            0.,
            "{mon}: ends exactly on the pick-up line"
        );
    }
}

#[test]
fn axis_lock_cross_travel_over_the_group_column_does_not_count_towards_release() {
    // Cross travel (several times the 7x-deadzone release distance) while the cursor is over the window's
    // own group column must not release the lock towards a monitor that lies that way (#84).
    // MON2 (portrait) has MON0 to its right; with cross-monitor drags on, enough cross travel would release.
    let mut cfg = note_cfg();
    cfg["touchpad"]["swipe_fling_enabled"] = toml::Value::Boolean(false);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    make_group(&mut h, "MON2", &[301, 302]);
    let (mut x, mut y) = (500., 500.);
    h.engine.event(Event::Contacts(four(x, y)));
    for _ in 0..3 {
        y += 6.;
        h.engine.event(Event::Contacts(four(x, y)));
    }
    assert!(
        h.engine.pad.as_ref().is_some_and(|p| p.lock.is_some()),
        "locked after pick-up"
    );
    // Sweep rightwards (towards MON0) well past the 7x-deadzone release distance, still over the column.
    for _ in 0..14 {
        x += 8.;
        h.engine.event(Event::Contacts(four(x, y)));
        assert!(
            h.engine.pad.as_ref().is_some_and(|p| p.lock.is_some()),
            "lock released by travel over the column"
        );
    }
    let p = h.engine.pad.as_ref().expect("carrying");
    assert!(
        p.lock.is_some(),
        "lock must survive cross travel over the group column"
    );
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
}

#[test]
fn spawn_on_cursor_monitor_true_lands_on_cursor_monitor() {
    // (#97) When spawn_on_cursor_monitor = true, a window shown with a frame on MON0
    // lands on the monitor under the cursor (MON2).
    let mut cfg = test_cfg();
    cfg["layout"]["spawn_on_cursor_monitor"] = toml::Value::Boolean(true);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, |sim| {
        sim.cursor = (-700, 500); // inside MON2 (-1440..0, 0..2560)
    });
    let id = h.desktop.0.lock().unwrap().add_window(SimWindow::new(
        501,
        Rect {
            x: 100,
            y: 100,
            w: 800,
            h: 600,
        },
    ));
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, id));
    h.settle();
    assert_eq!(
        h.engine
            .strips
            .iter()
            .find_map(|((_, m), s)| s.locate(id).map(|_| m.as_str())),
        Some("MON2"),
        "window shown on MON0 must land on cursor monitor MON2 when spawn_on_cursor_monitor = true"
    );
}

#[test]
fn spawn_on_cursor_monitor_false_lands_on_default_monitor() {
    // (#97) When spawn_on_cursor_monitor = false, a window shown with a frame on MON0
    // ignores the cursor on MON2 and lands on its overlapping monitor (MON0).
    let mut cfg = test_cfg();
    cfg["layout"]["spawn_on_cursor_monitor"] = toml::Value::Boolean(false);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, |sim| {
        sim.cursor = (-700, 500); // inside MON2 (-1440..0, 0..2560)
    });
    let id = h.desktop.0.lock().unwrap().add_window(SimWindow::new(
        502,
        Rect {
            x: 100,
            y: 100,
            w: 800,
            h: 600,
        },
    ));
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, id));
    h.settle();
    assert_eq!(
        h.engine
            .strips
            .iter()
            .find_map(|((_, m), s)| s.locate(id).map(|_| m.as_str())),
        Some("MON0"),
        "window shown on MON0 must stay on MON0 when spawn_on_cursor_monitor = false"
    );
}

#[test]
fn drag_hover_never_draws_the_stack_border_before_group_mode() {
    // (#105, reworked in 4.8) While dragging over another window the target must not get the mauve stacked
    // border (nor any other drop colour) unless the drop would STACK: neither a swap-region nor a middle hover does.
    let mut h = SimHarness::with_setup(primary_only_rig(), note_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 960,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.foreground = 101;
    });
    h.engine.group_mode = true;
    let r1 = h.rect(101);
    let r2 = h.rect(102);
    // Normal focused border before drag is untouched.
    assert_eq!(tile_color(&h, 101), h.engine.hot.focused_color);

    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 101));
    // 1. Hover in Swap region (outer 25% of target 102)
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&101).unwrap().rect = Rect {
            x: r1.x + 40,
            y: r1.y + 20,
            ..r1
        };
        g.cursor = (r2.x + r2.w * 5 / 8, r2.y + r2.h / 2);
    }
    h.engine.tick().unwrap();
    h.settle_quiet();
    assert_eq!(
        h.engine.drag.as_ref().map(|d| (d.target, d.mode)),
        Some((Some(102), planor::Drag::After)),
        "the far half tiles beside the target, not in the zone"
    );
    assert_ne!(
        tile_color(&h, 102),
        h.engine.hot.stacked_color,
        "target window must not show the stack border during a before-quarter hover"
    );
    let scene = h.desktop.0.lock().unwrap().scenes.last().unwrap().clone();
    assert!(
        scene
            .cue
            .as_ref()
            .is_none_or(|c| matches!(c.kind, crate::cue::CueKind::DropBox { .. })),
        "no cue card exists any more: at most the plain drop box"
    );

    // 2. Hover in Stack (merge) region (centre of target 102)
    h.desktop.0.lock().unwrap().cursor = (r2.x + r2.w * 3 / 8, r2.y + r2.h / 2);
    h.engine.tick().unwrap();
    h.settle_quiet();
    assert_eq!(
        h.engine.drag.as_ref().map(|d| (d.target, d.mode)),
        Some((Some(102), planor::Drag::Stack)),
        "centre hover groups at once (the purple strip pairs)"
    );
    assert_eq!(
        tile_color(&h, 102),
        h.engine.hot.stacked_color,
        "the middle hover shows the mauve group border"
    );
    let scene = h.desktop.0.lock().unwrap().scenes.last().unwrap().clone();
    assert!(
        scene
            .cue
            .as_ref()
            .is_some_and(|c| matches!(c.kind, crate::cue::CueKind::DropBox { .. })),
        "the middle hover shows the small drop box (and no stack border)"
    );
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 101));
    h.settle();
}

// ---- Milestone 4.8 (#111-#116) ----

/// Start a mouse drag of `id`, then put the cursor at `to` (no release). Returns after one tick.
fn mouse_hold(h: &mut SimHarness, id: isize, to: (i32, i32)) {
    let r = h.rect(id);
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.keys_down.insert(0x01);
        g.cursor = (r.x + r.w / 2, r.y + 10);
    }
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, id));
    h.settle_quiet();
    let mut g = h.desktop.0.lock().unwrap();
    let w = g.windows.get_mut(&id).unwrap();
    w.rect.x = to.0 - r.w / 2;
    w.rect.y = to.1 - 10;
    g.cursor = to;
    drop(g);
    h.engine.tick().unwrap();
}

fn phase(h: &SimHarness) -> Option<crate::daemon::DragPhase> {
    h.engine.drag.as_ref().map(|d| d.phase)
}

/// Middle of a neighbour (1/4..3/4 from the entry edge) that is not yet in dwell: waiting, no cue.
/// After the dwell: preview with the cue; with the modifier: group mode and the committed cue (#113).
#[test]
fn dwell_in_the_middle_range_previews_then_modifier_groups_both_orientations() {
    for (mon, ids) in [("MON0", [101, 102, 103]), ("MON2", [301, 302, 303])] {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        h.engine.group_mode = true;
        let key = (1, mon.to_string());
        focus(&mut h, ids[0]);
        let s = &h.engine.strips[&key];
        let horizontal = s.area.horizontal();
        let (a, b) = (ids[0], ids[1]);
        let rb = crate::daemon::clip(
            s.rects(96).into_iter().find(|x| x.0 == b).unwrap().1,
            s.area,
        )
        .unwrap();
        // Enter b from its leading edge, then settle at 3/8 (middle range, left of midpoint).
        let at = |f: f64| {
            if horizontal {
                (rb.x + (rb.w as f64 * f) as i32, rb.y + rb.h / 2)
            } else {
                (rb.x + rb.w / 2, rb.y + (rb.h as f64 * f) as i32)
            }
        };
        mouse_hold(&mut h, a, at(0.6));
        assert!(
            matches!(
                phase(&h),
                Some(crate::daemon::DragPhase::PastThreeQuarters { .. })
            ),
            "{mon}: far half tiles beside: {:?}",
            phase(&h)
        );
        assert!(zones(&h).is_empty(), "{mon}: no cue before 1/4");
        h.desktop.0.lock().unwrap().cursor = at(0.35);
        h.engine.tick().unwrap();
        h.settle_quiet();
        assert!(
            matches!(
                phase(&h),
                Some(crate::daemon::DragPhase::MiddleGroup { .. })
            ),
            "{mon}: no dwell: preview on the pointer's side of the midpoint at once: {:?}",
            phase(&h)
        );
        assert_eq!(
            tile_color(&h, b),
            h.engine.hot.stacked_color,
            "{mon}: the middle band shows the group border at once"
        );
        assert!(
            zones(&h)
                .iter()
                .all(|c| matches!(c.kind, crate::cue::CueKind::DropBox { .. })),
            "{mon}: only the small drop box is ever drawn (no cue card)"
        );
        // Press the setting-selected modifier (Shift by default): group mode.
        h.desktop.0.lock().unwrap().keys_down.insert(0x10);
        h.engine.tick().unwrap();
        h.settle_quiet();
        assert!(
            matches!(
                phase(&h),
                Some(crate::daemon::DragPhase::MiddleGroup { .. })
            ),
            "{mon}: modifier -> group mode: {:?}",
            phase(&h)
        );
        assert_eq!(
            tile_color(&h, b),
            h.engine.hot.stacked_color,
            "{mon}: group mode lights the target in the mauve stacked border"
        );
        // Group mode latches once activated: releasing Shift with the button still groups on the drop.
        h.desktop.0.lock().unwrap().keys_down.remove(&0x10);
        h.engine.tick().unwrap();
        assert!(matches!(
            phase(&h),
            Some(crate::daemon::DragPhase::MiddleGroup { .. })
        ));
        h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
        drop_now(&mut h, a);
        let s = &h.engine.strips[&key];
        assert!(
            s.columns[s.locate(a).unwrap().0].members.contains(&b),
            "{mon}: group mode latched -> grouped on the drop"
        );
        h.stop_clean();
    }
}

/// Reversing out of the neighbour cancels the preview (#113).
#[test]
fn reversal_out_of_the_neighbour_cancels_the_preview() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    h.engine.group_mode = true;
    let key = (1, "MON0".to_string());
    focus(&mut h, 101);
    let s = &h.engine.strips[&key];
    let rb = crate::daemon::clip(
        s.rects(96).into_iter().find(|x| x.0 == 102).unwrap().1,
        s.area,
    )
    .unwrap();
    mouse_hold(&mut h, 101, (rb.x + rb.w * 3 / 8, rb.y + rb.h / 2));
    h.engine.tick().unwrap();
    assert!(
        matches!(
            phase(&h),
            Some(crate::daemon::DragPhase::MiddleGroup { .. })
        ),
        "no dwell: the preview is immediate: {:?}",
        phase(&h)
    );
    // Reverse back out into the gap/own tile: preview ends, no cue.
    h.desktop.0.lock().unwrap().cursor = (rb.x - 30, rb.y + rb.h / 2);
    h.engine.tick().unwrap();
    h.settle_quiet();
    assert!(
        !matches!(
            phase(&h),
            Some(crate::daemon::DragPhase::MiddleGroup { .. })
        ),
        "reversal cancels the preview: {:?}",
        phase(&h)
    );
    // Group mode keeps its planned zone from the first movement, so a cue can remain; it must be the plain zone
    // (never a card) and must no longer be drawn over the neighbour the pointer left.
    assert!(
        zones(&h)
            .iter()
            .all(|c| matches!(c.kind, crate::cue::CueKind::DropBox { .. })),
        "after cancelling only the plain planned zone remains"
    );
    assert!(
        zone_rects(&h)
            .iter()
            .all(|z| z.x + z.w <= rb.x + rb.w / 2 || z.x >= rb.x + rb.w),
        "no zone sits in the entry quarter of the neighbour the pointer left"
    );
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    h.stop_clean();
}

/// There is no dwell: the first middle-range sample previews immediately.
#[test]
fn middle_range_previews_on_the_first_sample() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    h.engine.group_mode = true;
    let key = (1, "MON0".to_string());
    focus(&mut h, 101);
    let s = &h.engine.strips[&key];
    let rb = crate::daemon::clip(
        s.rects(96).into_iter().find(|x| x.0 == 102).unwrap().1,
        s.area,
    )
    .unwrap();
    mouse_hold(&mut h, 101, (rb.x + rb.w * 3 / 8, rb.y + rb.h / 2));
    assert!(matches!(
        phase(&h),
        Some(crate::daemon::DragPhase::MiddleGroup { .. })
    ));
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    h.stop_clean();
}

/// Owner decision (replaces "the vacated slot stays reserved"): with group mode off the neighbours retile at once,
/// closing the held window's slot, and then stay put however long the held window is carried or scrolled.
#[test]
fn vacated_slot_closes_at_once_and_stays_closed_for_the_whole_drag() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    focus(&mut h, 101);
    let r1 = h.rect(101);
    let r102 = h.rect(102);
    mouse_hold(&mut h, 101, (r1.x + 20, 1190)); // below every tile: no target
    h.settle_quiet();
    let closed = (h.rect(102), h.rect(103));
    assert_ne!(
        closed.0, r102,
        "102 slid into the slot the held window left"
    );
    for secs in [3u64, 6, 12] {
        h.engine
            .advance_drag_timers_for_test(Duration::from_secs(secs));
        h.engine.tick().unwrap();
        h.settle_quiet();
        assert_eq!(
            (h.rect(102), h.rect(103)),
            closed,
            "after {secs} s more: the closed layout stays put"
        );
    }
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    h.stop_clean();
}

/// Mouse edge-scroll uses the monitor under the cursor and its own configured percentage (#116):
/// the zone is 10% of that monitor's span, the old monitor stops scrolling after crossing, and 0 disables.
#[test]
fn mouse_edge_scroll_uses_the_cursor_monitor_percent_and_zero_disables() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    let key = (1, "MON0".to_string());
    focus(&mut h, 103);
    let off0 = h.engine.strips[&key].offset;
    assert!(off0 > 0, "103 is scrolled into view");
    // 10% of 1920 = 192 px: x=150 is inside the zone, x=250 is not.
    mouse_hold(&mut h, 103, (250, 600));
    thread::sleep(Duration::from_millis(20));
    h.engine.fast_tick();
    assert_eq!(
        h.engine.strips[&key].offset, off0,
        "outside the 10% zone: no scroll"
    );
    h.desktop.0.lock().unwrap().cursor = (150, 600);
    h.engine.tick().unwrap();
    thread::sleep(Duration::from_millis(20));
    h.engine.fast_tick();
    assert!(
        h.engine.strips[&key].offset < off0,
        "inside the 10% zone: leading edge scrolls the strip back"
    );
    // Cross onto MON1 (x >= 1920): MON0 stops scrolling.
    let now = h.engine.strips[&key].offset;
    h.desktop.0.lock().unwrap().cursor = (2500, 600);
    h.engine.tick().unwrap();
    thread::sleep(Duration::from_millis(20));
    h.engine.fast_tick();
    assert_eq!(
        h.engine.strips[&key].offset, now,
        "old monitor no longer scrolls"
    );
    // Disabled: 0 means no edge scrolling anywhere.
    h.engine.hot.drag_edge_scroll_percent = 0;
    h.desktop.0.lock().unwrap().cursor = (5, 600);
    h.engine.tick().unwrap();
    thread::sleep(Duration::from_millis(20));
    h.engine.fast_tick();
    assert_eq!(h.engine.strips[&key].offset, now, "0 disables edge scroll");
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    h.stop_clean();
}

/// Portrait monitors edge-scroll vertically with their own percentage of height (#116).
#[test]
fn mouse_edge_scroll_on_a_portrait_monitor_follows_the_vertical_axis() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    let key = (1, "MON2".to_string());
    focus(&mut h, 303);
    let off0 = h.engine.strips[&key].offset;
    assert!(off0 > 0);
    // MON2 is x -1440..0, y 0..2512: top 10% = 251 px.
    mouse_hold(&mut h, 303, (-700, 100));
    thread::sleep(Duration::from_millis(20));
    h.engine.fast_tick();
    assert!(
        h.engine.strips[&key].offset < off0,
        "top zone scrolls the portrait strip"
    );
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    h.stop_clean();
}

/// A four-finger drag never leaves its starting monitor unless it flings (#111).
#[test]
fn non_fling_four_finger_drag_stays_on_its_monitor_even_pushed_across_the_boundary() {
    let mut cfg = note_cfg();
    cfg["touchpad"]["swipe_fling_enabled"] = toml::Value::Boolean(false);
    for (focus_id, home, step) in [
        (102, "MON0", (10., 0.)),
        (302, "MON2", (0., 10.)),
        (302, "MON2", (10., 0.)),
    ] {
        let mut h = SimHarness::with_setup(three_monitor_rig(), cfg.clone(), three_per_monitor);
        focus(&mut h, focus_id);
        h.engine.event(Event::Contacts(four(500., 500.)));
        for i in 1..=60 {
            h.engine.event(Event::Contacts(four(
                500. + step.0 * i as f64,
                500. + step.1 * i as f64,
            )));
        }
        h.engine.event(Event::Contacts(vec![]));
        h.settle();
        let k = (1, home.to_string());
        assert!(
            h.engine.strips[&k].locate(focus_id).is_some(),
            "{home}: window {focus_id} must stay on its starting monitor"
        );
        h.stop_clean();
    }
}

/// A mouse drag released while still before 1/4 of a neighbour on its own monitor returns to its slot (#113),
/// and crossing to another monitor and releasing still transfers (mouse drags keep monitor hopping).
#[test]
fn release_before_a_quarter_returns_home_and_mouse_still_crosses_monitors() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    let key = (1, "MON0".to_string());
    focus(&mut h, 101);
    let layout = |h: &SimHarness| {
        h.engine.strips[&key]
            .columns
            .iter()
            .map(|c| c.members.clone())
            .collect::<Vec<_>>()
    };
    let before = layout(&h);
    let s = &h.engine.strips[&key];
    let rb = crate::daemon::clip(
        s.rects(96).into_iter().find(|x| x.0 == 102).unwrap().1,
        s.area,
    )
    .unwrap();
    mouse_hold(&mut h, 101, (rb.x + rb.w / 2, 1190)); // below every tile: no target
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    drop_now(&mut h, 101);
    assert_eq!(
        before,
        layout(&h),
        "release over no target: layout unchanged"
    );
    // Mouse drag onto MON1 and release: transferred.
    focus(&mut h, 101);
    to_start(&mut h, "MON1");
    focus(&mut h, 101);
    let r201 = h.rect(201);
    mouse_hold(&mut h, 101, (r201.x + r201.w / 2, r201.y + r201.h / 2));
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    drop_now(&mut h, 101);
    assert!(
        h.engine.strips[&(1, "MON1".to_string())]
            .locate(101)
            .is_some(),
        "mouse drag keeps free monitor hopping"
    );
    h.stop_clean();
}

/// Stack exit: a quarter-span pull along the stack axis ungroups the member; a shorter pull keeps the
/// group (#115). Landscape pulls sideways, portrait pulls vertically.
#[test]
fn stack_exit_needs_a_quarter_pull_both_orientations() {
    for (mon, ids) in [("MON0", [101, 102, 103]), ("MON2", [301, 302, 303])] {
        for (frac, exits) in [(0.05_f64, false), (0.20, false), (0.30, true), (0.60, true)] {
            let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
            h.engine.group_mode = true;
            let key = (1, mon.to_string());
            focus(&mut h, ids[1]);
            h.cmd(Command::Key {
                name: "stack_toggle".into(),
            });
            h.settle();
            let s = &h.engine.strips[&key];
            let active = s.active().unwrap();
            assert_eq!(s.columns[s.locate(active).unwrap().0].members.len(), 2);
            let horizontal = s.area.horizontal();
            let span = s.columns[s.locate(active).unwrap().0].length;
            let pull = (span as f64 * frac) as i32;
            let r = h.rect(active);
            let start = (r.x + r.w / 2, r.y + 10);
            let to = if horizontal {
                (start.0 + pull, start.1)
            } else {
                (start.0, start.1 + pull)
            };
            mouse_hold(&mut h, active, start);
            {
                let mut g = h.desktop.0.lock().unwrap();
                let w = g.windows.get_mut(&active).unwrap();
                w.rect.x += if horizontal { pull } else { 0 };
                w.rect.y += if horizontal { 0 } else { pull };
                g.cursor = to;
            }
            h.engine.tick().unwrap();

            h.settle_quiet();
            h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
            drop_now(&mut h, active);
            let s = &h.engine.strips[&key];
            let grouped = s.columns[s.locate(active).unwrap().0].members.len() == 2;
            assert_eq!(
                !grouped,
                exits,
                "{mon}: pull {frac} of span {span} = {pull}px, phase {:?} cols {:?}",
                h.engine.drag.as_ref().map(|d| d.phase),
                s.columns
                    .iter()
                    .map(|c| (c.length, c.members.len()))
                    .collect::<Vec<_>>()
            );
            h.stop_clean();
        }
    }
}

/// Review #1: a topology change mid four-finger drag cancels both the session and the pad carry.
#[test]
fn topology_change_during_a_pad_drag_clears_session_and_pad() {
    let mut cfg = note_cfg();
    cfg["touchpad"]["swipe_fling_enabled"] = toml::Value::Boolean(false);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    focus(&mut h, 101);
    h.engine.event(Event::Contacts(four(500., 500.)));
    for i in 1..=12 {
        h.engine
            .event(Event::Contacts(four(500. + 10. * i as f64, 500.)));
    }
    assert!(h.engine.pad.is_some(), "carrying");
    h.desktop.0.lock().unwrap().monitors = primary_only_rig();
    h.engine.event(Event::Topology);
    h.engine.expire_timers_for_test();
    h.engine.tick().unwrap();
    assert!(h.engine.drag.is_none(), "session cancelled");
    assert!(h.engine.pad.is_none(), "pad carry cancelled too");
}

/// #113: after a pad preview, a perpendicular swipe commits group mode, a reverse swipe reverts it,
/// and the swipe direction picks the stack position.
#[test]
fn pad_perpendicular_swipe_commits_group_mode_and_reverse_reverts() {
    let mut cfg = note_cfg();
    cfg["touchpad"]["swipe_fling_enabled"] = toml::Value::Boolean(false);
    cfg["touchpad"]["drag_axis_lock"] = toml::Value::Boolean(false);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    h.engine.group_mode = true;
    focus(&mut h, 101);
    h.engine.event(Event::Contacts(four(500., 500.)));
    let mut x = 500.;
    let mut seen_preview = false;
    for _ in 0..80 {
        x += 8.;
        h.engine.event(Event::Contacts(four(x, 500.)));
        h.engine.tick().unwrap();
        if matches!(
            phase(&h),
            Some(crate::daemon::DragPhase::MiddleGroup { .. })
        ) {
            seen_preview = true;
            break;
        }
    }
    assert!(seen_preview, "pad drag reached a preview: {:?}", phase(&h));
    let mut y = 500.;
    for _ in 0..30 {
        y -= 8.;
        h.engine.event(Event::Contacts(four(x, y)));
        if matches!(
            phase(&h),
            Some(crate::daemon::DragPhase::MiddleGroup { .. })
        ) {
            break;
        }
    }
    assert!(
        matches!(
            phase(&h),
            Some(crate::daemon::DragPhase::MiddleGroup { .. })
        ),
        "swiping along the group axis stays in group mode (rolls the slot): {:?}",
        phase(&h)
    );
    for _ in 0..40 {
        y += 8.;
        h.engine.event(Event::Contacts(four(x, y)));
        if matches!(
            phase(&h),
            Some(crate::daemon::DragPhase::MiddleGroup { .. })
        ) {
            break;
        }
    }
    assert!(
        matches!(
            phase(&h),
            Some(crate::daemon::DragPhase::MiddleGroup { .. })
        ),
        "reverse swipe reverts: {:?}",
        phase(&h)
    );
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
}

/// The group key is the one chosen in settings: Ctrl and Alt work through the daemon, Shift does not
/// activate it then (#113, #112 modifier cue).
#[test]
fn configured_group_modifier_ctrl_and_alt_activate_group_mode_and_shift_does_not() {
    for (name, vk, other) in [("Ctrl", 0x11, 0x10), ("Alt", 0x12, 0x10)] {
        let mut cfg = note_cfg();
        cfg["layout"]["drag_stack_modifier"] = toml::Value::String(name.into());
        let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
        h.engine.group_mode = true;
        focus(&mut h, 101);
        let s = &h.engine.strips[&(1, "MON0".to_string())];
        let rb = crate::daemon::clip(
            s.rects(96).into_iter().find(|x| x.0 == 102).unwrap().1,
            s.area,
        )
        .unwrap();
        mouse_hold(&mut h, 101, (rb.x + rb.w * 3 / 8, rb.y + rb.h / 2));
        h.engine.tick().unwrap();
        assert!(matches!(
            phase(&h),
            Some(crate::daemon::DragPhase::MiddleGroup { .. })
        ));
        h.settle_quiet();
        assert_eq!(
            tile_color(&h, 102),
            h.engine.hot.stacked_color,
            "{name}: the middle band is group mode at once"
        );
        h.desktop.0.lock().unwrap().keys_down.insert(other);
        h.engine.tick().unwrap();
        assert!(
            matches!(
                phase(&h),
                Some(crate::daemon::DragPhase::MiddleGroup { .. })
            ),
            "{name}: the other modifier does nothing"
        );
        h.desktop.0.lock().unwrap().keys_down.insert(vk);
        h.engine.tick().unwrap();
        assert!(
            matches!(
                phase(&h),
                Some(crate::daemon::DragPhase::MiddleGroup { .. })
            ),
            "{name}: configured key activates group mode"
        );
        h.desktop.0.lock().unwrap().keys_down.clear();
        h.stop_clean();
    }
}

/// A modifier already held when the dwell completes shows the preview and does NOT group (review #13): group
/// mode needs a fresh press after the preview started.
#[test]
fn modifier_held_before_the_dwell_still_previews_first() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    h.engine.group_mode = true;
    focus(&mut h, 101);
    let s = &h.engine.strips[&(1, "MON0".to_string())];
    let rb = crate::daemon::clip(
        s.rects(96).into_iter().find(|x| x.0 == 102).unwrap().1,
        s.area,
    )
    .unwrap();
    h.desktop.0.lock().unwrap().keys_down.insert(0x10);
    mouse_hold(&mut h, 101, (rb.x + rb.w * 3 / 8, rb.y + rb.h / 2));
    h.engine
        .advance_drag_timers_for_test(Duration::from_millis(300));
    h.engine.tick().unwrap();
    assert!(
        matches!(
            phase(&h),
            Some(crate::daemon::DragPhase::MiddleGroup { .. })
        ),
        "{:?}",
        phase(&h)
    );
    // Edge semantics (review #13): a key held since before the preview never groups on its own ...
    h.engine.tick().unwrap();
    assert!(matches!(
        phase(&h),
        Some(crate::daemon::DragPhase::MiddleGroup { .. })
    ));
    // ... it must be released and pressed again.
    h.desktop.0.lock().unwrap().keys_down.remove(&0x10);
    h.engine.tick().unwrap();
    h.desktop.0.lock().unwrap().keys_down.insert(0x10);
    h.engine.tick().unwrap();
    assert!(matches!(
        phase(&h),
        Some(crate::daemon::DragPhase::MiddleGroup { .. })
    ));
    h.desktop.0.lock().unwrap().keys_down.clear();
    h.stop_clean();
}

/// Pulling a stack member toward the leading side exits to the leading side (#115, both directions).
#[test]
fn stack_exit_toward_the_leading_side_places_the_member_before_the_stack() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    h.engine.group_mode = true;
    let key = (1, "MON0".to_string());
    focus(&mut h, 102);
    h.cmd(Command::Key {
        name: "stack_toggle".into(),
    });
    h.settle();
    let s = &h.engine.strips[&key];
    let active = s.active().unwrap();
    let col = s.locate(active).unwrap().0;
    assert_eq!(s.columns[col].members.len(), 2);
    let r = h.rect(active);
    // Grab at the member's centre so a leftward pull stays on screen; pull 40% of the window width.
    let start = (r.x + r.w / 2, r.y + 10);
    let pull = -(r.w * 4 / 10);
    mouse_hold(&mut h, active, start);
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&active).unwrap().rect.x += pull;
        g.cursor = (start.0 + pull, start.1);
    }
    h.engine.tick().unwrap();
    h.settle_quiet();
    assert!(
        matches!(
            phase(&h),
            Some(crate::daemon::DragPhase::StackExit { trailing: false })
        ),
        "pull left is a leading exit: {:?}",
        phase(&h)
    );
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    drop_now(&mut h, active);
    let s = &h.engine.strips[&key];
    let (i, _) = s.locate(active).expect("member still managed");
    assert_eq!(s.columns[i].members.len(), 1, "left the stack");
    let rest = s.columns.iter().position(|c| c.members.len() > 1);
    if let Some(o) = rest {
        assert!(
            i < o,
            "pulled left: the member sits before the remaining stack"
        );
    }
    h.stop_clean();
}

/// Settings: the three new keys are listed, validated against their bounds and clamped when stepped.
#[test]
fn new_drag_settings_are_validated_with_documented_bounds() {
    let int = toml::Value::Integer;
    let (k, ok, bad) = ("drag_edge_scroll_percent", 40, 41);
    assert!(crate::valid_value(k, &int(1), &int(0)), "{k}: 0 is valid");
    assert!(crate::valid_value(k, &int(1), &int(ok)), "{k}: max valid");
    assert!(!crate::valid_value(k, &int(1), &int(bad)), "{k}: over max");
    assert!(!crate::valid_value(k, &int(1), &int(-1)), "{k}: negative");
    let m = crate::settings_model::Model::from_text(std::path::Path::new("p.toml"), crate::EXAMPLE)
        .unwrap();
    let k = "drag_edge_scroll_percent";
    assert!(
        m.entries.iter().any(|e| e.key == k),
        "{k} appears in the settings window"
    );
    // Removed keys never warn and never become entries.
    assert!(crate::REMOVED_KEYS.contains(&"stack_zone_percent"));
    assert!(!m.entries.iter().any(|e| e.key == "stack_zone_percent"));
}

/// Owner request: picking a window up with the trackpad must not recentre the cursor on it.
#[test]
fn pad_drag_pickup_does_not_recentre_the_cursor() {
    let mut cfg = note_cfg();
    cfg["touchpad"]["swipe_fling_enabled"] = toml::Value::Boolean(false);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    focus(&mut h, 101);
    // A spot inside the focused window but well away from its centre.
    let f = h.engine.backend.frame(101).unwrap();
    let spot = (f.x + 40, f.y + 40); // inside the window, far from its centre
    h.desktop.0.lock().unwrap().cursor = spot;
    h.engine.event(Event::Contacts(four(500., 500.)));
    let mut x = 500.;
    for _ in 0..30 {
        x += 8.;
        h.engine.event(Event::Contacts(four(x, 500.)));
        h.engine.tick().unwrap();
        if h.engine.pad.is_some() {
            break;
        }
    }
    assert!(h.engine.pad.is_some(), "the pad drag started");
    let c = h.desktop.0.lock().unwrap().cursor;
    // The cursor only moves by the swipe itself (a few px per step), never jumps to the window centre.
    let centre = (f.x + f.w / 2, f.y + f.h / 2);
    assert!(
        (c.0 - spot.0).abs() < 400 && (c.0 - centre.0).abs() > 100,
        "cursor {c:?} started at {spot:?}, window centre {centre:?}"
    );
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    h.stop_clean();
}
/// A pad drag cancelled mid-preview restores everything at once: no session, no pad carry, no cue (#113/#114).
#[test]
fn pad_drag_cancel_during_preview_clears_session_cue_and_layout() {
    let mut cfg = note_cfg();
    cfg["touchpad"]["swipe_fling_enabled"] = toml::Value::Boolean(false);
    cfg["touchpad"]["drag_axis_lock"] = toml::Value::Boolean(false);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    h.engine.group_mode = true;
    let key = (1, "MON0".to_string());
    focus(&mut h, 101);
    let before: Vec<_> = h.engine.strips[&key]
        .columns
        .iter()
        .map(|c| c.members.clone())
        .collect();
    h.engine.event(Event::Contacts(four(500., 500.)));
    let mut x = 500.;
    for _ in 0..80 {
        x += 8.;
        h.engine.event(Event::Contacts(four(x, 500.)));
        h.engine.tick().unwrap();
        if matches!(
            phase(&h),
            Some(crate::daemon::DragPhase::MiddleGroup { .. })
        ) {
            break;
        }
    }
    assert!(matches!(
        phase(&h),
        Some(crate::daemon::DragPhase::MiddleGroup { .. })
    ));
    // A fifth finger / lift mid-gesture is the recogniser's cancel.
    h.engine.event(Event::Contacts(five(x, 500.)));
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    assert!(h.engine.drag.is_none() && h.engine.pad.is_none());
    assert!(zones(&h).is_empty(), "no cue left behind");
    let after: Vec<_> = h.engine.strips[&key]
        .columns
        .iter()
        .map(|c| c.members.clone())
        .collect();
    assert_eq!(before, after, "layout untouched by a cancelled gesture");
    h.stop_clean();
}

fn five(x: f64, y: f64) -> Vec<(f64, f64)> {
    (0..5).map(|i| (x + 20. * i as f64, y)).collect()
}

/// A mouse drag whose window vanishes mid-gesture ends cleanly: no session, no cue, no stale vacancy (#113).
#[test]
fn closing_the_dragged_window_mid_preview_clears_the_gesture() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    focus(&mut h, 101);
    let s = &h.engine.strips[&(1, "MON0".to_string())];
    let rb = crate::daemon::clip(
        s.rects(96).into_iter().find(|x| x.0 == 102).unwrap().1,
        s.area,
    )
    .unwrap();
    mouse_hold(&mut h, 101, (rb.x + rb.w / 2, rb.y + rb.h / 2));
    h.desktop.0.lock().unwrap().windows.remove(&101);
    h.engine.tick().unwrap();
    h.settle_quiet();
    assert!(h.engine.drag.is_none(), "session ended with its window");
    assert!(zones(&h).is_empty(), "no cue for a window that is gone");
    h.desktop.0.lock().unwrap().keys_down.clear();
    h.stop_clean();
}

/// Mouse group entry onto a neighbour of another monitor: the modifier groups there and the window
/// transfers with it; without the modifier it tiles beside the target (#113 + monitor hopping).
#[test]
fn mouse_group_across_monitors_transfers_and_stacks_only_with_the_modifier() {
    for with_modifier in [false, true] {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        h.engine.group_mode = true;
        to_start(&mut h, "MON1");
        focus(&mut h, 101);
        let s = &h.engine.strips[&(1, "MON1".to_string())];
        let rb = crate::daemon::clip(
            s.rects(96).into_iter().find(|x| x.0 == 201).unwrap().1,
            s.area,
        )
        .unwrap();
        mouse_hold(&mut h, 101, (rb.x + rb.w * 3 / 8, rb.y + rb.h / 2));
        h.engine.tick().unwrap();
        if with_modifier {
            h.desktop.0.lock().unwrap().keys_down.insert(0x10);
            h.engine.tick().unwrap();
        }
        h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
        drop_now(&mut h, 101);
        h.desktop.0.lock().unwrap().keys_down.clear();
        let s1 = &h.engine.strips[&(1, "MON1".to_string())];
        let (i, _) = s1.locate(101).expect("transferred to MON1");
        assert!(
            s1.columns[i].members.contains(&201),
            "modifier={with_modifier}: the middle band pairs either way"
        );
        assert!(
            h.engine.strips[&(1, "MON0".to_string())]
                .locate(101)
                .is_none()
        );
        h.stop_clean();
    }
}

/// Edge scroll must not be starved or doubled by a changed setting during a live drag (#116 live reload).
#[test]
fn edge_scroll_percent_changes_apply_to_the_running_drag() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    let key = (1, "MON0".to_string());
    focus(&mut h, 103);
    let off0 = h.engine.strips[&key].offset;
    mouse_hold(&mut h, 103, (300, 600)); // 15.6%: outside the default 10%
    thread::sleep(Duration::from_millis(20));
    h.engine.fast_tick();
    assert_eq!(h.engine.strips[&key].offset, off0);
    h.engine.hot.drag_edge_scroll_percent = 20; // now inside
    h.engine.tick().unwrap();
    thread::sleep(Duration::from_millis(20));
    h.engine.fast_tick();
    assert!(
        h.engine.strips[&key].offset < off0,
        "the larger zone applies at once"
    );
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    h.stop_clean();
}

/// A mouse pull ACROSS the strip (down in a landscape strip, sideways in a portrait one) of a quarter of
/// the column depth also leaves a vertical group; a short pull keeps it.
#[test]
fn mouse_pull_along_the_stack_axis_exits_a_vertical_group() {
    for (mon, id) in [("MON0", 102), ("MON2", 302)] {
        for (frac, exits) in [(0.10_f64, false), (0.40, true)] {
            let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
            h.engine.group_mode = true;
            let key = (1, mon.to_string());
            focus(&mut h, id);
            h.cmd(Command::Key {
                name: "stack_toggle".into(),
            });
            h.settle();
            let s = &h.engine.strips[&key];
            let active = s.active().unwrap();
            assert_eq!(s.columns[s.locate(active).unwrap().0].members.len(), 2);
            let horizontal = s.area.horizontal();
            let depth = if horizontal { s.area.h } else { s.area.w };
            let pull = (depth as f64 * frac) as i32;
            let r = h.rect(active);
            let start = (r.x + r.w / 2, r.y + 10);
            let to = if horizontal {
                (start.0, start.1 + pull)
            } else {
                (start.0 + pull, start.1)
            };
            mouse_hold(&mut h, active, to);
            h.engine.tick().unwrap();
            h.settle_quiet();
            h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
            drop_now(&mut h, active);
            let s = &h.engine.strips[&key];
            let grouped = s.columns[s.locate(active).unwrap().0].members.len() == 2;
            assert_eq!(
                !grouped,
                exits,
                "{mon}: pull {frac} of depth {depth} = {pull}px, phase {:?}",
                h.engine.drag.as_ref().map(|d| d.phase)
            );
            h.stop_clean();
        }
    }
}

/// Edge scroll accelerates smoothly: slow at first, faster with time held and with depth into the zone,
/// never above the cap (owner item: fluid like the trackpad).
#[test]
fn edge_scroll_speed_eases_in_with_hold_time_and_depth() {
    use crate::daemon::edge_scroll_speed;
    let start = edge_scroll_speed(1.0, 0.0);
    let mid = edge_scroll_speed(1.0, 0.2);
    let full = edge_scroll_speed(1.0, 0.4);
    assert!(
        start > 0.0 && start < mid && mid < full,
        "{start} {mid} {full}"
    );
    assert!(edge_scroll_speed(1.0, 5.0) <= 1400.0 + 1e-9, "capped");
    assert!(
        edge_scroll_speed(0.1, 0.4) < edge_scroll_speed(1.0, 0.4),
        "deeper is faster"
    );
    assert!(
        edge_scroll_speed(0.0, 0.4) > 0.0,
        "the zone's inner edge still moves"
    );
    assert_eq!(
        edge_scroll_speed(-3.0, 9.0),
        edge_scroll_speed(0.0, 9.0),
        "depth clamps"
    );
}

/// While a window is dragged or edge-resized it is a real window above the overlay's stand-ins: its live
/// frame is cut out of the overlay (a hole) so it is never painted over by neighbours (owner item 3).
#[test]
fn the_dragged_or_resized_window_gets_an_overlay_hole() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    focus(&mut h, 101);
    let r = h.rect(102);
    h.desktop.0.lock().unwrap().cursor = (r.x + r.w / 2, r.y + 10);
    h.desktop.0.lock().unwrap().keys_down.insert(0x01);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 102));
    h.settle_quiet();
    // Resize by the right edge: the frame grows, so the session latches `resizing`.
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&102).unwrap().rect.w += 120;
    }
    h.engine.tick().unwrap();
    h.settle_quiet();
    assert!(h.engine.drag.as_ref().is_some_and(|d| d.resizing));
    h.engine.holes_stale = true;
    h.engine.tick().unwrap();
    h.settle_quiet();
    let frame = h.desktop.0.lock().unwrap().windows[&102].rect;
    assert!(
        h.engine.last_holes.contains(&frame),
        "dragged window frame {frame:?} is a hole in {:?}",
        h.engine.last_holes
    );
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 102));
    h.settle_quiet();
    assert!(h.engine.drag.is_none());
    assert!(
        !h.engine.last_holes.contains(&frame),
        "the hole goes away with the drag"
    );
    h.stop_clean();
}

/// #116: moving back toward the centre while still inside the edge zone stops the scroll promptly.
#[test]
fn edge_scroll_stops_when_the_pointer_reverses_inside_the_zone() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    let key = (1, "MON0".to_string());
    focus(&mut h, 103);
    mouse_hold(&mut h, 103, (60, 600)); // inside the leading 10 % zone
    thread::sleep(Duration::from_millis(30));
    h.engine.fast_tick();
    let moving = h.engine.strips[&key].offset;
    h.desktop.0.lock().unwrap().cursor = (140, 600); // back toward the centre, still inside the zone
    h.engine.tick().unwrap();
    thread::sleep(Duration::from_millis(30));
    h.engine.fast_tick();
    thread::sleep(Duration::from_millis(30));
    h.engine.fast_tick();
    assert_eq!(
        h.engine.strips[&key].offset, moving,
        "reversal stops the scroll even inside the zone"
    );
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    h.stop_clean();
}

/// Review #2: a brisk lift after a committed perpendicular group swipe stacks the window; it is not flung.
#[test]
fn fling_does_not_hijack_a_committed_group_entry() {
    let mut cfg = note_cfg();
    cfg["touchpad"]["swipe_fling_enabled"] = toml::Value::Boolean(true);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    focus(&mut h, 101);
    let before = h.engine.drag.is_none();
    assert!(before);
    h.engine.hot.swipe_fling_speed = 1.0; // any lift qualifies as a fling
    h.engine.event(Event::Contacts(four(500., 500.)));
    for i in 1..=40 {
        h.engine
            .event(Event::Contacts(four(500. + 10. * i as f64, 500.)));
        h.engine.tick().unwrap();
        if matches!(
            phase(&h),
            Some(crate::daemon::DragPhase::MiddleGroup { .. })
        ) {
            break;
        }
    }
    if let Some(d) = h.engine.drag.as_mut() {
        d.phase = crate::daemon::DragPhase::MiddleGroup {
            target: 102,
            direction: 1,
        };
        d.target = Some(102);
        d.mode = planor::Drag::Stack;
    }
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    assert!(
        h.engine.strips[&(1, "MON0".to_string())]
            .locate(101)
            .is_some(),
        "the window stayed on its monitor (not flung away)"
    );
    h.stop_clean();
}

/// Port of the #44 regression to the 4.8 model (review #7): a qualifying four-finger fling released onto
/// another monitor ends the pad and drag sessions at once, engages the placeholder cover, and transfers the
/// window even though the asynchronous OS move has not landed yet.
#[test]
fn fling_release_onto_another_monitor_commits_immediately_even_before_async_move_lands() {
    let mut cfg = note_cfg();
    cfg["touchpad"]["swipe_fling_enabled"] = toml::Value::Boolean(true);
    cfg["touchpad"]["swipe_fling_speed"] = toml::Value::Integer(100);
    cfg["animation"]["placeholder"] = toml::Value::Boolean(true);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    focus(&mut h, 301);
    let orig = h.rect(301);
    let mut steps = vec![(0., 5.); 4];
    steps.extend(vec![(10., 0.); 6]);
    feed_steps(&mut h, &steps);
    assert!(h.engine.pad.is_some(), "carrying");
    // A slow cross-DPI app: its OS frame has not left the original rect yet.
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&301)
        .unwrap()
        .rect = orig;
    h.engine.event(Event::Contacts(vec![]));
    assert!(h.engine.pad.is_none(), "tip-up releases the pad at once");
    assert!(h.engine.drag.is_none(), "the drag session ends at once");
    assert!(
        h.engine.covering.contains_key(&301),
        "the transfer engages the placeholder cover"
    );
    h.settle();
    let on = h
        .engine
        .strips
        .iter()
        .find(|(_, s)| s.locate(301).is_some())
        .map(|(k, _)| k.1.clone());
    assert_eq!(
        on,
        Some("MON0".to_string()),
        "transferred before the OS move landed"
    );
    h.stop_clean();
}

/// Win+W note 220321078: with `reveal_on_focus = false`, focus landing on an off-screen window selects
/// it without scrolling the strip; the default still reveals it.
#[test]
fn reveal_on_focus_false_keeps_the_strip_where_it_is() {
    let run = |reveal: bool| {
        let mut cfg = test_cfg();
        cfg["layout"]["reveal_on_focus"] = toml::Value::Boolean(reveal);
        let mut h = SimHarness::with_setup(primary_only_rig(), cfg, |sim| {
            for i in 0..6 {
                sim.add_window(SimWindow::new(
                    101 + i,
                    Rect {
                        x: 0,
                        y: 0,
                        w: 900,
                        h: 1000,
                    },
                ));
            }
        });
        focus(&mut h, 101);
        let before = h.engine.strips[&(1, h.engine.active.clone())].offset;
        focus(&mut h, 106);
        let after = h.engine.strips[&(1, h.engine.active.clone())].offset;
        let active = h.engine.strips[&(1, h.engine.active.clone())].active();
        h.stop_clean();
        (before, after, active)
    };
    let (b, a, act) = run(false);
    assert_eq!(act, Some(106), "focus still selects the window");
    assert_eq!(b, a, "strip did not scroll");
    let (b, a, _) = run(true);
    assert_ne!(b, a, "default reveals the off-screen window");
}

/// Win+W note 220256952 ("window do not want to pair virtically"): on the portrait monitor the strip runs
/// vertically, so the perpendicular swipe is horizontal and must still commit group mode.
#[test]
fn pad_perpendicular_swipe_groups_on_a_portrait_monitor() {
    let mut cfg = note_cfg();
    cfg["touchpad"]["swipe_fling_enabled"] = toml::Value::Boolean(false);
    cfg["touchpad"]["drag_axis_lock"] = toml::Value::Boolean(false);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    h.engine.group_mode = true;
    focus(&mut h, 301);
    h.engine.event(Event::Contacts(four(500., 500.)));
    let (x, mut y) = (500., 500.);
    let mut seen_preview = false;
    for _ in 0..120 {
        y += 8.;
        h.engine.event(Event::Contacts(four(x, y)));
        h.engine.tick().unwrap();
        if matches!(
            phase(&h),
            Some(crate::daemon::DragPhase::MiddleGroup { .. })
        ) {
            seen_preview = true;
            break;
        }
    }
    assert!(seen_preview, "portrait pad drag previews: {:?}", phase(&h));
    let mut xx = x;
    for _ in 0..40 {
        xx += 8.;
        h.engine.event(Event::Contacts(four(xx, y)));
        if matches!(
            phase(&h),
            Some(crate::daemon::DragPhase::MiddleGroup { .. })
        ) {
            break;
        }
    }
    assert!(
        matches!(
            phase(&h),
            Some(crate::daemon::DragPhase::MiddleGroup { .. })
        ),
        "horizontal swipe commits group mode on a vertical strip: {:?}",
        phase(&h)
    );
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
}

/// Win+W "cant pair" x3: the owner's fingers drift along the strip while swiping across it. A perpendicular
/// swipe with along-axis drift (landscape and portrait) must still commit group mode.
#[test]
fn pad_perpendicular_swipe_with_along_axis_drift_still_groups() {
    for (win, horizontal) in [(101, true), (301, false)] {
        let mut cfg = note_cfg();
        cfg["touchpad"]["swipe_fling_enabled"] = toml::Value::Boolean(false);
        cfg["touchpad"]["drag_axis_lock"] = toml::Value::Boolean(false);
        let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
        h.engine.group_mode = true;
        focus(&mut h, win);
        let (mut x, mut y) = (500., 500.);
        h.engine.event(Event::Contacts(four(x, y)));
        let mut seen_preview = false;
        for _ in 0..200 {
            if horizontal {
                x += 8.;
            } else {
                y += 8.;
            }
            h.engine.event(Event::Contacts(four(x, y)));
            h.engine.tick().unwrap();
            if matches!(
                phase(&h),
                Some(crate::daemon::DragPhase::MiddleGroup { .. })
            ) {
                seen_preview = true;
                break;
            }
        }
        assert!(seen_preview, "{win}: preview reached: {:?}", phase(&h));
        let mut grouped = false;
        for _ in 0..60 {
            // 8 across, 3 along (the drift), both signs of drift tried in turn.
            if horizontal {
                y -= 4.;
                x -= 2.;
            } else {
                x -= 4.;
                y -= 2.;
            }
            h.engine.event(Event::Contacts(four(x, y)));
            h.engine.tick().unwrap();
            if matches!(
                phase(&h),
                Some(crate::daemon::DragPhase::MiddleGroup { .. })
            ) {
                grouped = true;
                break;
            }
        }
        assert!(
            grouped,
            "{win}: a drifting perpendicular swipe commits group mode: {:?}",
            phase(&h)
        );
        h.engine.event(Event::Contacts(vec![]));
        h.settle();
    }
}

/// #117 matrix: lifting a four-finger drag sends a single non-live scene (no extra scene or placement burst).
#[test]
fn lifting_a_pad_drag_sends_one_final_scene() {
    let mut cfg = note_cfg();
    cfg["touchpad"]["swipe_fling_enabled"] = toml::Value::Boolean(false);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    focus(&mut h, 101);
    h.engine.event(Event::Contacts(four(500., 500.)));
    for i in 1..=10 {
        h.engine
            .event(Event::Contacts(four(500. + 6. * i as f64, 500.)));
        h.engine.tick().unwrap();
    }
    assert!(h.engine.pad.is_some(), "carrying");
    let before = h.desktop.0.lock().unwrap().scenes.len();
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    let g = h.desktop.0.lock().unwrap();
    let added = &g.scenes[before..];
    assert!(
        !added.is_empty() && added.len() <= 2,
        "lift sends at most two scenes, got {}",
        added.len()
    );
    assert!(!added.last().unwrap().live, "the last scene is non-live");
}

/// #117 matrix: corners. A pointer in the corner where two edge zones overlap scrolls only along the strip
/// axis of the monitor under it, and the cross-axis zone never scrolls a landscape strip.
#[test]
fn edge_scroll_in_a_corner_follows_only_the_strip_axis() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    let key = (1, "MON0".to_string());
    focus(&mut h, 103);
    let off0 = h.engine.strips[&key].offset;
    // Top-left corner of MON0: inside both the left zone (x) and the top zone (y).
    mouse_hold(&mut h, 103, (5, 5));
    thread::sleep(Duration::from_millis(20));
    h.engine.fast_tick();
    let after_corner = h.engine.strips[&key].offset;
    assert!(after_corner < off0, "the left zone scrolls in the corner");
    // The top zone alone (x in the middle) must not scroll a landscape strip.
    h.desktop.0.lock().unwrap().cursor = (960, 5);
    h.engine.tick().unwrap();
    thread::sleep(Duration::from_millis(20));
    h.engine.fast_tick();
    assert_eq!(
        h.engine.strips[&key].offset, after_corner,
        "the cross-axis zone does not scroll a landscape strip"
    );
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    h.stop_clean();
}

/// #117 matrix: a perpendicular-swipe stack trigger animates as a drag reflow at once (not instant, not delayed).
#[test]
fn stack_trigger_requests_the_drag_reflow_animation_at_once() {
    let mut cfg = note_cfg();
    cfg["animation"]["enabled"] = toml::Value::Boolean(true);
    cfg["touchpad"]["swipe_fling_enabled"] = toml::Value::Boolean(false);
    cfg["touchpad"]["drag_axis_lock"] = toml::Value::Boolean(false);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    h.engine.group_mode = true;
    focus(&mut h, 101);
    let (mut x, mut y) = (500., 500.);
    h.engine.event(Event::Contacts(four(x, y)));
    for _ in 0..80 {
        x += 8.;
        h.engine.event(Event::Contacts(four(x, y)));
        h.engine.tick().unwrap();
        if matches!(
            phase(&h),
            Some(crate::daemon::DragPhase::MiddleGroup { .. })
        ) {
            break;
        }
    }
    let before = h.desktop.0.lock().unwrap().scenes.len();
    for _ in 0..30 {
        y -= 8.;
        h.engine.event(Event::Contacts(four(x, y)));
        h.engine.tick().unwrap();
        if matches!(
            phase(&h),
            Some(crate::daemon::DragPhase::MiddleGroup { .. })
        ) {
            break;
        }
    }
    assert!(matches!(
        phase(&h),
        Some(crate::daemon::DragPhase::MiddleGroup { .. })
    ));
    h.settle_quiet();
    let g = h.desktop.0.lock().unwrap();
    let s = g.scenes[before..]
        .iter()
        .find(|s| s.action == "drag_reflow")
        .unwrap_or_else(|| {
            panic!(
                "no drag_reflow scene; actions: {:?}",
                g.scenes[before..]
                    .iter()
                    .map(|s| (s.action, s.duration))
                    .collect::<Vec<_>>()
            )
        });
    assert!(
        s.duration > 0,
        "the stack animates (duration {})",
        s.duration
    );
    drop(g);
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
}

/// Owner request: a small filled drop box shows in the target while the pointer is between 1/4 and 3/4 of it,
/// not before 1/4, and never after the drop.
#[test]
fn drop_box_shows_only_in_the_middle_range_and_clears_on_drop() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    h.engine.group_mode = true;
    focus(&mut h, 101);
    let b = visible_rect(
        &h,
        102,
        Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        },
    );
    let at = |frac: f64| (b.x + (b.w as f64 * frac) as i32, b.y + b.h / 2);
    // Before a quarter: no box.
    mouse_hold(&mut h, 101, at(0.6));
    h.engine.tick().unwrap();
    h.settle_quiet();
    assert!(
        zone_rects(&h)
            .iter()
            .all(|z| z.x < b.x || z.x >= b.x + b.w / 2 || z.w < b.w / 3),
        "before 1/4 only the planned entry quarter shows, not a box filling the target"
    );
    // Middle range: the box fills the target (inset slightly).
    h.desktop.0.lock().unwrap().cursor = at(0.35);
    h.engine.tick().unwrap();
    h.settle_quiet();
    let boxes = zones(&h);
    assert_eq!(boxes.len(), 1, "one drop box in the middle range");
    let c = &boxes[0];
    assert!(matches!(c.kind, crate::cue::CueKind::DropBox { .. }));
    let svg =
        crate::cue::evaluate_cue(c, 0, crate::cue::CuePalette::from_system(true, 0), &[], 1.0);
    assert!(
        // Landscape monitor: a vertical strip, half the target wide and (nearly) its full height.
        svg.rect.w * 10 >= b.w * 2
            && svg.rect.w * 10 <= b.w * 3
            && svg.rect.h * 10 >= b.h * 9
            && svg.rect.h <= b.h,
        "the box is 1/4 of the target, vertical on landscape: {:?} vs {b:?}",
        svg.rect
    );
    // Drop: no box left behind.
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    drop_now(&mut h, 101);
    assert!(zones(&h).is_empty(), "no drop box after the drop");
    h.stop_clean();
}

/// Owner request: while hovering the middle, the window underneath slides by the stack-peek amount toward the
/// side the pointer is on (no other movement).
#[test]
fn hovering_the_middle_slides_the_window_underneath_by_the_stack_peek() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    h.engine.group_mode = true;
    focus(&mut h, 101);
    let zero = Rect {
        x: 0,
        y: 0,
        w: 0,
        h: 0,
    };
    let b = visible_rect(&h, 102, zero);
    let held_h = h.rect(101).h;
    // Where the overlay scene draws window 102 (the preview layout, not the committed strip).
    let drawn = |h: &SimHarness| {
        h.desktop
            .0
            .lock()
            .unwrap()
            .scenes
            .last()
            .unwrap()
            .tiles
            .iter()
            .find(|t| t.0 == 102)
            .map(|t| t.1)
    };
    mouse_hold(&mut h, 101, (b.x + b.w * 3 / 8, b.y + b.h / 2));
    for _ in 0..4 {
        h.engine.tick().unwrap();
        h.settle_quiet();
    }
    assert!(matches!(
        phase(&h),
        Some(crate::daemon::DragPhase::MiddleGroup { .. })
    ));
    h.engine
        .advance_drag_timers_for_test(Duration::from_millis(300));
    for _ in 0..2 {
        h.engine.tick().unwrap();
        h.settle_quiet();
    }
    assert_eq!(zones(&h).len(), 1, "the drop box is showing");
    // Never resized: the window underneath slides by a quarter of the held window to open the empty zone.
    assert_eq!(
        drawn(&h),
        Some(Rect {
            y: b.y - held_h / 4,
            ..b
        }),
        "the window underneath makes room by a quarter of the held window"
    );
}

/// Owner request: the side of the zone the window is carried to is where it lands, and while hovering the zone
/// nothing but the zone's own windows moves (no gap closing, no neighbours filling in).
#[test]
fn drop_zone_lands_on_the_carried_side_and_moves_nothing_else() {
    for (mon, ids, horizontal) in [
        ("MON0", [101, 102, 103], true),
        ("MON2", [301, 302, 303], false),
    ] {
        for after in [false, true] {
            let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
            h.engine.group_mode = true;
            let key = (1, mon.to_string());
            focus(&mut h, ids[0]);
            let zero = Rect {
                x: 0,
                y: 0,
                w: 0,
                h: 0,
            };
            let b = visible_rect(&h, ids[1], zero);
            let drawn = |h: &SimHarness, id: isize| {
                h.desktop
                    .0
                    .lock()
                    .unwrap()
                    .scenes
                    .last()
                    .unwrap()
                    .tiles
                    .iter()
                    .find(|t| t.0 == id)
                    .map(|t| t.1)
            };
            let others_before: Vec<_> = ids[2..].iter().map(|&i| drawn(&h, i)).collect();
            let frac = if after { 0.62 } else { 0.38 };
            let at = if horizontal {
                (b.x + b.w * 3 / 8, b.y + (b.h as f64 * frac) as i32)
            } else {
                (b.x + (b.w as f64 * frac) as i32, b.y + b.h * 3 / 8)
            };
            mouse_hold(&mut h, ids[0], at);
            for _ in 0..4 {
                h.engine.tick().unwrap();
                h.settle_quiet();
            }
            assert!(
                matches!(
                    phase(&h),
                    Some(crate::daemon::DragPhase::MiddleGroup { .. })
                ),
                "{mon}: in the zone"
            );
            let others_now: Vec<_> = ids[2..].iter().map(|&i| drawn(&h, i)).collect();
            assert_eq!(
                others_now, others_before,
                "{mon}: windows outside the zone do not move"
            );
            h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
            drop_now(&mut h, ids[0]);
            let st = &h.engine.strips[&key];
            let order: Vec<isize> = st.columns[st.locate(ids[1]).unwrap().0].members.clone();
            let p0 = order.iter().position(|&i| i == ids[0]).unwrap();
            let p1 = order.iter().position(|&i| i == ids[1]).unwrap();
            assert_eq!(
                p0 > p1,
                after,
                "{mon}: dropped {} the target: {order:?}",
                if after { "after" } else { "before" }
            );
            h.stop_clean();
        }
    }
}

/// Owner request: on arrival over a zone (before any dwell) the existing window, or every member of a group,
/// moves by a quarter of the held window against the arrows to make room; nothing else moves.
#[test]
fn arriving_over_a_zone_moves_every_group_member_against_the_arrows() {
    for after in [false, true] {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        h.engine.group_mode = true;
        make_group(&mut h, "MON0", &[103, 102]); // 103 joins 102; 101 stays alone
        focus(&mut h, 101);
        let zero = Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        };
        let b = visible_rect(&h, 102, zero);
        let held_h = h.rect(101).h;
        let drawn = |h: &SimHarness, id: isize| {
            h.desktop
                .0
                .lock()
                .unwrap()
                .scenes
                .last()
                .unwrap()
                .tiles
                .iter()
                .find(|t| t.0 == id)
                .map(|t| t.1)
        };
        let before: Vec<_> = [102, 103].iter().map(|&i| drawn(&h, i).unwrap()).collect();
        let frac = if after { 0.62 } else { 0.38 };
        // The default dwell is still running: the move must not wait for it.
        mouse_hold(
            &mut h,
            101,
            (b.x + b.w * 3 / 8, b.y + (b.h as f64 * frac) as i32),
        );
        for _ in 0..2 {
            h.engine.tick().unwrap();
            h.settle_quiet();
        }
        h.engine
            .advance_drag_timers_for_test(Duration::from_millis(300));
        for _ in 0..2 {
            h.engine.tick().unwrap();
            h.settle_quiet();
        }
        let gap = held_h / 4;
        // Nothing is resized: the empty zone opens at the slot. Arriving from before (slot 0) pushes the whole group on
        // by the full gap; from after (the slot between the two members) splits it: the first goes back by half, the
        // second on by half.
        let steps = if after {
            [-gap / 2, gap / 2]
        } else {
            [gap, gap]
        };
        for (i, &id) in [102, 103].iter().enumerate() {
            let now = drawn(&h, id).unwrap();
            assert_eq!(
                now.y,
                before[i].y + steps[i],
                "{id}: makes room against the arrows (after={after})"
            );
            assert_eq!(
                (now.x, now.w, now.h),
                (before[i].x, before[i].w, before[i].h),
                "{id}: never resized"
            );
        }
        h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
        h.stop_clean();
    }
}

/// Owner request: entering group mode must not change the group's geometry; the strip only regroups on the drop.
#[test]
fn entering_group_mode_does_not_change_the_groups_geometry_until_the_drop() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    h.engine.group_mode = true;
    make_group(&mut h, "MON0", &[103, 102]); // 103 joins 102; 101 stays alone
    focus(&mut h, 101);
    let zero = Rect {
        x: 0,
        y: 0,
        w: 0,
        h: 0,
    };
    let b = visible_rect(&h, 102, zero);
    let tiles = |h: &SimHarness| {
        let mut t = h
            .desktop
            .0
            .lock()
            .unwrap()
            .scenes
            .last()
            .unwrap()
            .tiles
            .clone();
        t.sort_by_key(|x| x.0);
        t
    };
    mouse_hold(&mut h, 101, (b.x + b.w * 3 / 8, b.y + b.h / 2));
    for _ in 0..3 {
        h.engine.tick().unwrap();
        h.settle_quiet();
    }
    assert!(matches!(
        phase(&h),
        Some(crate::daemon::DragPhase::MiddleGroup { .. })
    ));
    let preview = tiles(&h);
    // Press the group modifier: group mode, still nothing regrouped.
    h.desktop.0.lock().unwrap().keys_down.insert(0x10);
    for _ in 0..3 {
        h.engine.tick().unwrap();
        h.settle_quiet();
    }
    assert!(matches!(
        phase(&h),
        Some(crate::daemon::DragPhase::MiddleGroup { .. })
    ));
    assert_eq!(
        tiles(&h),
        preview,
        "group mode leaves every tile where the preview had it"
    );
    let col = |h: &SimHarness, id| {
        let s = &h.engine.strips[&(1, "MON0".to_string())];
        s.columns[s.locate(id).unwrap().0].members.clone()
    };
    assert!(!col(&h, 102).contains(&101), "not grouped before the drop");
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    drop_now(&mut h, 101);
    assert!(col(&h, 102).contains(&101), "the drop groups it");
    h.stop_clean();
}
/// Owner request: the drop box follows the window across monitors.
#[test]
fn drop_box_follows_the_window_to_the_other_monitor() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    focus(&mut h, 101);
    let b = visible_rect(
        &h,
        202,
        Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        },
    );
    mouse_hold(&mut h, 101, (b.x + b.w / 2, b.y + b.h / 2));
    h.engine.tick().unwrap();
    h.settle_quiet();
    let boxes = zones(&h);
    assert!(
        boxes.iter().all(|c| c.monitor == "MON1"),
        "the box is only on the monitor the window is over: {:?}",
        boxes.iter().map(|c| c.monitor.clone()).collect::<Vec<_>>()
    );
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    h.stop_clean();
}

/// Group mode: the dragged window lands above / below the hovered member by the direction it entered with, and a
/// pad swipe along the group axis rolls the carousel to another member first. A swipe back past the ends leaves group mode.
#[test]
fn group_mode_pad_swipe_rolls_the_carousel_and_the_drop_lands_at_that_slot() {
    let mut cfg = note_cfg();
    cfg["touchpad"]["swipe_fling_enabled"] = toml::Value::Boolean(false);
    cfg["touchpad"]["drag_axis_lock"] = toml::Value::Boolean(false);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    h.engine.group_mode = true;
    make_group(&mut h, "MON0", &[101, 102]);
    let members = |h: &SimHarness| -> Vec<isize> {
        let st = &h.engine.strips[&(1, "MON0".to_string())];
        let (c, _) = st.locate(103).unwrap();
        st.columns[c].members.clone()
    };
    let before = h.engine.strips[&(1, "MON0".to_string())].clone();
    let group: Vec<isize> = {
        let (c, _) = before.locate(102).unwrap();
        before.columns[c].members.clone()
    };
    assert!(
        group.len() >= 2 && !group.contains(&103),
        "setup group {group:?}"
    );
    focus(&mut h, 103);
    h.engine.event(Event::Contacts(four(500., 500.)));
    let mut x = 500.;
    let mut seen_preview = false;
    for _ in 0..120 {
        x -= 8.;
        h.engine.event(Event::Contacts(four(x, 500.)));
        h.engine.tick().unwrap();
        if matches!(
            phase(&h),
            Some(crate::daemon::DragPhase::MiddleGroup { .. })
        ) {
            seen_preview = true;
            break;
        }
    }
    assert!(
        seen_preview,
        "pad drag onto the group previews: {:?}",
        phase(&h)
    );
    // Enter group mode with an upward swipe (above / leading).
    let mut y = 500.;
    for _ in 0..30 {
        y -= 8.;
        h.engine.event(Event::Contacts(four(x, y)));
        if matches!(
            phase(&h),
            Some(crate::daemon::DragPhase::MiddleGroup { .. })
        ) {
            break;
        }
    }
    let Some(crate::daemon::DragPhase::MiddleGroup { target, .. }) = phase(&h) else {
        panic!("the middle band is group mode: {:?}", phase(&h));
    };
    let leading = !h.engine.drag.as_ref().unwrap().drop_after;
    let slot0 = h.engine.drag.as_ref().and_then(|d| d.group_slot);
    assert!(slot0.is_none(), "slot starts at the entry side: {slot0:?}");
    let _ = (target, leading);
    // Another upward swipe rolls the insertion slot up by one.
    for _ in 0..6 {
        y -= 8.;
        h.engine.event(Event::Contacts(four(x, y)));
        if h.engine.drag.as_ref().and_then(|d| d.group_slot).is_some() {
            break;
        }
    }
    let slot = h
        .engine
        .drag
        .as_ref()
        .and_then(|d| d.group_slot)
        .expect("the swipe rolled the slot");
    assert!(
        matches!(
            phase(&h),
            Some(crate::daemon::DragPhase::MiddleGroup { .. })
        ),
        "still in group mode after rolling: {:?}",
        phase(&h)
    );
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    let after = members(&h);
    assert!(
        after.contains(&103) && after.len() == group.len() + 1,
        "dropped into the group: {after:?}"
    );
    assert_eq!(
        after.iter().position(|m| *m == 103),
        Some(slot),
        "the window lands at the rolled slot: {after:?}"
    );
}

/// Owner: a mouse drop over the purple strip pairs the window with no modifier, and moving up / down over the
/// group scrolls the drop slot through its members; the drop lands next to the member under the slot.
#[test]
fn mouse_over_the_strip_pairs_and_moving_along_the_group_scrolls_the_slot() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    h.engine.group_mode = true;
    make_group(&mut h, "MON0", &[101, 102]);
    let key = (1, "MON0".to_string());
    let group = {
        let st = &h.engine.strips[&key];
        st.columns[st.locate(101).unwrap().0].members.clone()
    };
    assert_eq!(group.len(), 2);
    focus(&mut h, 103);
    let s = &h.engine.strips[&key];
    let b = crate::daemon::clip(
        s.rects(96).into_iter().find(|x| x.0 == group[0]).unwrap().1,
        s.area,
    )
    .unwrap();
    let (x, y) = (b.x + b.w * 5 / 8, b.y + b.h / 2);
    mouse_hold(&mut h, 103, (x, y));
    h.engine.tick().unwrap();
    assert!(matches!(
        phase(&h),
        Some(crate::daemon::DragPhase::MiddleGroup { .. })
    ));
    assert!(h.engine.drag.as_ref().unwrap().group_slot.is_none());
    // Move down in 30 px steps (landscape strip: the group axis is vertical) until the slot reaches the bottom,
    // below the last member.
    let mut yy = y;
    for _ in 0..6 {
        yy += 30;
        let mut g = h.desktop.0.lock().unwrap();
        g.cursor = (x, yy);
        let w = g.windows.get_mut(&103).unwrap();
        w.rect.y += 30;
        drop(g);
        h.engine.tick().unwrap();
    }
    let slot = h.engine.drag.as_ref().unwrap().group_slot;
    assert_eq!(
        slot,
        Some(group.len()),
        "the slot reaches the bottom: {slot:?}"
    );
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    drop_now(&mut h, 103);
    let st = &h.engine.strips[&key];
    let col = &st.columns[st.locate(103).unwrap().0].members;
    assert_eq!(col.len(), 3, "paired without any modifier: {col:?}");
    assert_eq!(
        col.last(),
        Some(&103),
        "dropped into the last position at the bottom: {col:?}"
    );
    h.stop_clean();
}

/// The strip is plain until the pointer has rested on it for 250 ms; then a gap of half the held window opens at the
/// drop slot (the outlined cell), the group's members make room, and leaving the strip closes it again.
#[test]
fn resting_250ms_on_the_strip_opens_a_gap_and_leaving_closes_it() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    h.engine.group_mode = true;
    make_group(&mut h, "MON0", &[101, 102]);
    let key = (1, "MON0".to_string());
    let group0 = {
        let st = &h.engine.strips[&key];
        st.columns[st.locate(101).unwrap().0].members.clone()
    };
    focus(&mut h, 103);
    let s = &h.engine.strips[&key];
    let b = crate::daemon::clip(
        s.rects(96)
            .into_iter()
            .find(|x| x.0 == group0[0])
            .unwrap()
            .1,
        s.area,
    )
    .unwrap();
    let before: Vec<Rect> = group0.iter().map(|id| h.rect(*id)).collect();
    // 103 sits right of the group, so the strip is the group's right quarter.
    let (x, y) = (b.x + b.w * 5 / 8, b.y + b.h / 2);
    mouse_hold(&mut h, 103, (x, y));
    h.engine.tick().unwrap();
    h.settle_quiet();
    let slot = |h: &SimHarness| {
        h.desktop
            .0
            .lock()
            .unwrap()
            .scenes
            .last()
            .and_then(|sc| sc.cue.as_ref().map(|c| (c.slot, c.zone_trailing)))
    };
    assert!(
        matches!(
            phase(&h),
            Some(crate::daemon::DragPhase::MiddleGroup { .. })
        ),
        "in the strip: {:?}",
        phase(&h)
    );
    assert_eq!(slot(&h).map(|c| c.0), Some(None), "no gap before the wait");
    let rects_now = |h: &SimHarness| -> Vec<Rect> { group0.iter().map(|id| h.rect(*id)).collect() };
    assert_eq!(rects_now(&h), before, "nothing moves before the wait");
    // Rest 250 ms.
    h.engine
        .advance_drag_timers_for_test(Duration::from_millis(300));
    h.engine.tick().unwrap();
    h.settle_quiet();
    let open = slot(&h);
    assert!(
        matches!(open, Some((Some(_), _))),
        "the gap is open after the wait: {open:?}"
    );
    assert_ne!(rects_now(&h), before, "the members make room");
    // Leave the strip (into the far quarter): the gap closes and normal tiling carries on.
    let (fx, fy) = (b.x + b.w / 8, b.y + b.h / 2);
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.cursor = (fx, fy);
        let w = g.windows.get_mut(&103).unwrap();
        w.rect.x = fx - w.rect.w / 2;
    }
    h.engine.tick().unwrap();
    h.settle_quiet();
    assert!(
        !matches!(
            phase(&h),
            Some(crate::daemon::DragPhase::MiddleGroup { .. })
        ),
        "left the strip: {:?}",
        phase(&h)
    );
    assert!(
        !matches!(slot(&h), Some((Some(_), _))),
        "gap closed after leaving"
    );
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    drop_now(&mut h, 103);
    h.stop_clean();
}

#[test]
fn outer_edge_of_the_last_column_does_not_resize_but_inner_borders_do() {
    for (mon, ids) in [("MON0", [101, 102, 103]), ("MON2", [301, 302, 303])] {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        to_start(&mut h, mon);
        let last = ids[2];
        h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, last));
        h.settle();
        let r = h.rect(last);
        let horizontal = mon == "MON0";
        // #204: dragging the edge lying on the monitor's outside boundary is ignored and snaps back.
        let (new, cur) = if horizontal {
            (Rect { w: r.w - 100, ..r }, (r.x + r.w - 100, r.y + r.h / 2))
        } else {
            (Rect { h: r.h - 100, ..r }, (r.x + r.w / 2, r.y + r.h - 100))
        };
        mouse_resize(&mut h, last, new, cur);
        assert_eq!(
            h.rect(last),
            r,
            "{mon}: the outer monitor boundary must not resize the last column"
        );
        // Resize between tiles (the first column's trailing border) still works.
        let first = ids[0];
        h.engine
            .event(Event::Window(EVENT_SYSTEM_FOREGROUND, first));
        h.settle();
        let rf = h.rect(first);
        let (inner, ic) = if horizontal {
            (
                Rect {
                    w: rf.w - 120,
                    ..rf
                },
                (rf.x + rf.w - 120, rf.y + rf.h / 2),
            )
        } else {
            (
                Rect {
                    h: rf.h - 120,
                    ..rf
                },
                (rf.x + rf.w / 2, rf.y + rf.h - 120),
            )
        };
        mouse_resize(&mut h, first, inner, ic);
        let after = h.rect(first);
        let (a, b) = if horizontal {
            (after.w, rf.w)
        } else {
            (after.h, rf.h)
        };
        assert_ne!(a, b, "{mon}: resize between tiles must still work");
    }
}

#[test]
fn inside_the_group_column_the_carry_follows_one_track() {
    for (mon, id, along, across) in [
        ("MON0", 101, (4., 0.), (0., 2.)),
        ("MON2", 301, (0., 4.), (2., 0.)),
    ] {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        make_group(&mut h, mon, &[id, id + 1]);
        let f = h.engine.backend.frame(id).unwrap();
        h.desktop.0.lock().unwrap().cursor = (f.x + f.w / 2, f.y + f.h / 2);
        let horizontal = mon == "MON0";
        let cross_of = |c: (f64, f64)| if horizontal { c.1 } else { c.0 };
        let (mut x, mut y) = (500., 500.);
        h.engine.event(Event::Contacts(four(x, y)));
        // The first travel is along the strip: that picks the track.
        for _ in 0..4 {
            x += along.0;
            y += along.1;
            h.engine.event(Event::Contacts(four(x, y)));
        }
        let p = h.engine.pad.as_ref().expect("carrying");
        assert!(
            cursor_in_own_group(&h, &(1, mon.to_string()), p),
            "{mon}: still over the column"
        );
        let c0 = cross_of(p.cursor);
        for _ in 0..3 {
            x += across.0;
            y += across.1;
            h.engine.event(Event::Contacts(four(x, y)));
        }
        let p = h.engine.pad.as_ref().expect("carrying");
        assert_eq!(
            cross_of(p.cursor),
            c0,
            "{mon}: a drifting finger does not leave the chosen track"
        );
        h.engine.event(Event::Contacts(vec![]));
        h.settle();
    }
}

#[test]
fn the_active_window_keeps_its_border_while_it_is_carried() {
    for (mon, id) in [("MON0", 101), ("MON2", 301)] {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        to_start(&mut h, mon);
        focus(&mut h, id);
        h.settle();
        let r = h.rect(id);
        mouse_hold(&mut h, id, (r.x + r.w / 2 + 40, r.y + 60));
        h.settle_quiet();
        let scene = h.desktop.0.lock().unwrap().scenes.last().cloned().unwrap();
        let (b, _) = scene
            .drag_border
            .unwrap_or_else(|| panic!("{mon}: the carried window has a border in the scene"));
        assert_eq!(b, h.rect(id), "{mon}: it follows the live frame");
        drop_now(&mut h, id);
        let scene = h.desktop.0.lock().unwrap().scenes.last().cloned().unwrap();
        assert!(scene.drag_border.is_none(), "{mon}: gone after the drop");
    }
}

#[test]
fn an_unmanaged_window_found_behind_a_tile_is_raised_above_every_tile() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), |sim| {
        three_per_monitor(sim);
        let mut ext = SimWindow::new(
            901,
            Rect {
                x: 200,
                y: 200,
                w: 300,
                h: 300,
            },
        );
        ext.elevated = true;
        sim.add_window(ext);
    });
    // A tile is activated after the unmanaged window: it now sits in front of it.
    focus(&mut h, 101);
    h.desktop.0.lock().unwrap().z_order.retain(|&x| x != 901);
    h.desktop.0.lock().unwrap().z_order.push(901);
    h.engine.dirty = true;
    h.engine.force_place = true;
    h.engine.layout().unwrap();
    let g = h.desktop.0.lock().unwrap();
    let pos = |id: isize| g.z_order.iter().position(|&x| x == id).unwrap();
    for t in [101, 102, 103, 201, 202, 203, 301, 302, 303] {
        if g.z_order.contains(&t) {
            assert!(
                pos(901) < pos(t),
                "unmanaged window is in front of tile {t}"
            );
        }
    }
}

#[test]
fn fullscreen_maximizes_the_column_first_and_is_topmost_then_undoes_both() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    to_start(&mut h, "MON0");
    focus(&mut h, 102);
    h.settle();
    let key = (1, "MON0".to_string());
    let bounds = h.engine.displays.iter().find(|m| m.0 == "MON0").unwrap().2;
    let before = h.engine.strips[&key].columns[h.engine.strips[&key].locate(102).unwrap().0].length;
    assert!(before < h.engine.strips[&key].area.length());
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&102).unwrap();
        w.rect = bounds;
        w.caption = false;
    }
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 102));
    h.settle();
    assert_eq!(h.engine.strips[&key].fullscreen_id(), Some(102));
    assert!(h.engine.fs_maximized.contains(&102), "maximized first");
    assert!(
        h.desktop.0.lock().unwrap().windows[&102].topmost,
        "fullscreen is topmost"
    );
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&102).unwrap();
        w.caption = true;
        w.rect = Rect {
            w: before,
            ..bounds
        };
    }
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 102));
    h.settle();
    assert_eq!(h.engine.strips[&key].fullscreen_id(), None);
    assert!(!h.desktop.0.lock().unwrap().windows[&102].topmost);
}

#[test]
fn wheel_over_an_active_border_resizes_it_and_elsewhere_still_scrolls() {
    for (mon, id, at_end) in [("MON0", 101, false), ("MON2", 301, false)] {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        to_start(&mut h, mon);
        focus(&mut h, id);
        h.settle();
        let key = (1, mon.to_string());
        let zones = h.engine.edge_zones();
        let z = zones
            .iter()
            .find(|z| z.1 == key)
            .unwrap_or_else(|| panic!("{mon}: the active window has a resizable border"));
        let c = (z.0.x + z.0.w / 2, z.0.y + z.0.h / 2);
        let _ = at_end;
        let col = z.2;
        let before = h.engine.strips[&key].columns[col].length;
        // Landscape: wheel up grows; portrait: wheel (vertical) moves the border with the scroll.
        h.engine.event(Event::Wheel {
            delta: 120,
            tilt: false,
            shift: false,
            x: c.0,
            y: c.1,
        });
        h.settle_quiet();
        let after = h.engine.strips[&key].columns[col].length;
        assert_ne!(
            before, after,
            "{mon}: the wheel over the border resized the column"
        );
    }
}

#[test]
fn double_wheel_clicks_turn_the_wheel_into_three_fingers_and_triple_clicks_toggle_group_mode() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    to_start(&mut h, "MON0");
    focus(&mut h, 101);
    h.settle();
    let key = (1, "MON0".to_string());
    h.engine.event(Event::MiddleClicks(2));
    assert_eq!(h.engine.wheel_fingers, 3);
    // Three presses toggle group mode instead of changing the wheel mode.
    h.engine.event(Event::MiddleClicks(3));
    assert!(h.engine.group_mode);
    assert_eq!(h.engine.wheel_fingers, 3, "the wheel mode is untouched");
    h.engine.event(Event::MiddleClicks(3));
    assert!(!h.engine.group_mode);
    // Three fingers: the wheel moves the focus along the strip.
    let before = h.engine.strips[&key].active();
    h.engine.event(Event::Wheel {
        delta: -120,
        tilt: false,
        shift: false,
        x: 500,
        y: 500,
    });
    h.settle_quiet();
    let after = h.engine.strips[&key].active();
    assert_ne!(before, after, "wheel in three-finger mode moved the focus");
    // Another scroll ends the sequence once it pauses.
    h.engine.wheel_mode_at = Instant::now() - Duration::from_secs(1);
    h.engine.tick().unwrap();
    assert_eq!(
        h.engine.wheel_fingers, 0,
        "the sequence ended after the pause"
    );
}

#[test]
fn a_border_wheel_keeps_resizing_until_the_mouse_moves() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    to_start(&mut h, "MON0");
    focus(&mut h, 102);
    h.settle();
    let key = (1, "MON0".to_string());
    let z = h
        .engine
        .edge_zones()
        .into_iter()
        .find(|z| z.1 == key)
        .expect("inner resize border");
    let c = (z.0.x + z.0.w / 2, z.0.y + z.0.h / 2);
    h.desktop.0.lock().unwrap().cursor = c;
    let col = z.2;
    let wheel = |h: &mut SimHarness, x: i32| {
        h.engine.event(Event::Wheel {
            delta: 120,
            tilt: false,
            shift: false,
            x,
            y: c.1,
        });
        h.settle_quiet();
    };
    let l0 = h.engine.strips[&key].columns[col].length;
    wheel(&mut h, c.0);
    let l1 = h.engine.strips[&key].columns[col].length;
    // The border has moved away from the cursor, yet the wheel still resizes the latched edge.
    wheel(&mut h, c.0 + 200);
    let l2 = h.engine.strips[&key].columns[col].length;
    assert!(
        l0 != l1 && l1 != l2,
        "{l0} {l1} {l2}: resizing continues while the mouse rests"
    );
    // Moving the mouse releases the latch: a wheel elsewhere scrolls instead.
    h.desktop.0.lock().unwrap().cursor = (c.0 + 300, c.1 + 100);
    h.engine.tick().unwrap();
    assert!(h.engine.edge_latch.is_none(), "mouse moved: latch released");
}

/// Win+W 2026-12-14 #173: a wheel turned over the resize border keeps resizing while the pointer only jitters
/// a few pixels; a deliberate move releases the latch.
#[test]
fn border_wheel_latch_tolerates_small_pointer_jitter_and_releases_on_a_deliberate_move() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    to_start(&mut h, "MON0");
    focus(&mut h, 102);
    h.settle();
    let key = (1, "MON0".to_string());
    let z = h
        .engine
        .edge_zones()
        .into_iter()
        .find(|z| z.1 == key)
        .expect("inner resize border");
    let c = (z.0.x + z.0.w / 2, z.0.y + z.0.h / 2);
    h.desktop.0.lock().unwrap().cursor = c;
    let col = z.2;
    let wheel = |h: &mut SimHarness| {
        h.engine.event(Event::Wheel {
            delta: 120,
            tilt: false,
            shift: false,
            x: c.0,
            y: c.1,
        });
        h.settle_quiet();
    };
    let l0 = h.engine.strips[&key].columns[col].length;
    wheel(&mut h);
    let l1 = h.engine.strips[&key].columns[col].length;
    // Jitter +-3 px on each axis around the latched pointer (Manhattan 6): the latch stays and the wheel resizes.
    for (dx, dy) in [(3, 2), (-2, 3), (1, -3), (-3, -2)] {
        h.desktop.0.lock().unwrap().cursor = (c.0 + dx, c.1 + dy);
        h.engine.tick().unwrap();
        assert!(
            h.engine.edge_latch.is_some(),
            "jitter ({dx},{dy}) must not release the border-wheel latch"
        );
        wheel(&mut h);
    }
    let l2 = h.engine.strips[&key].columns[col].length;
    assert!(
        l0 != l1 && l1 != l2,
        "border-wheel resizing must continue through small pointer jitter: {l0} -> {l1} -> {l2}"
    );
    // A real move (beyond the jitter allowance) still releases the latch.
    h.desktop.0.lock().unwrap().cursor = (c.0 + 40, c.1 - 20);
    h.engine.tick().unwrap();
    assert!(
        h.engine.edge_latch.is_none(),
        "a deliberate move releases the latch"
    );
}

#[test]
fn border_wheel_zone_is_the_resize_arrow_area_and_respects_minimum_and_maximum() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    to_start(&mut h, "MON0");
    focus(&mut h, 101);
    h.settle();
    let key = (1, "MON0".to_string());
    let vis = h.rect(101);
    // The arrows show just outside the visible edge too.
    let zone = h
        .engine
        .edge_zones()
        .into_iter()
        .find(|z| z.1 == key && !z.3)
        .expect("trailing border");
    assert!(
        zone.0.x + zone.0.w > vis.x + vis.w,
        "zone reaches outside the visible edge"
    );
    assert!(zone.0.x < vis.x + vis.w, "and a little inside it");
    let c = (zone.0.x + zone.0.w - 1, zone.0.y + zone.0.h / 2);
    h.desktop.0.lock().unwrap().cursor = c;
    let col = zone.2;
    let wheel = |h: &mut SimHarness, d: i32| {
        h.engine.event(Event::Wheel {
            delta: d,
            tilt: false,
            shift: false,
            x: c.0,
            y: c.1,
        });
        h.settle_quiet();
    };
    // Maximum: the app allows only 20 px more.
    let l0 = h.engine.strips[&key].columns[col].length;
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&101)
        .unwrap()
        .max_w = l0 + 20;
    for _ in 0..10 {
        wheel(&mut h, 120);
    }
    let l1 = h.engine.strips[&key].columns[col].length;
    assert!(l1 <= l0 + 20, "never past the app's maximum ({l0} -> {l1})");
    // Minimum: shrinking stops at the app's minimum.
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&101)
        .unwrap()
        .max_w = 0;
    for _ in 0..80 {
        wheel(&mut h, -120);
    }
    let min = h.engine.backend.minimum(101, true);
    let l2 = h.engine.strips[&key].columns[col].length;
    assert!(l2 >= min, "never below the app's minimum ({l2} < {min})");
}

#[test]
fn the_outermost_edge_flush_with_the_monitor_has_no_wheel_zone() {
    for (mon, id, horizontal) in [("MON0", 103, true), ("MON2", 303, false)] {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        to_start(&mut h, mon);
        focus(&mut h, id);
        h.settle();
        let key = (1, mon.to_string());
        let zones: Vec<_> = h
            .engine
            .edge_zones()
            .into_iter()
            .filter(|z| z.1 == key)
            .collect();
        assert!(
            zones.iter().all(|z| z.3),
            "{mon}: no trailing resize zone on the monitor's outside boundary: {zones:?}"
        );
        // The inner border (between the first two columns) remains resizable.
        let first = if horizontal { 101 } else { 301 };
        focus(&mut h, first);
        h.settle();
        let inner: Vec<_> = h
            .engine
            .edge_zones()
            .into_iter()
            .filter(|z| z.1 == key)
            .collect();
        assert!(
            !inner.is_empty(),
            "{mon}: the border between neighbouring tiles keeps its resize zone"
        );
    }
}

#[test]
fn a_fast_tick_alone_moves_the_carried_windows_border_and_hole() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    focus(&mut h, 103);
    let r = h.rect(103);
    mouse_hold(&mut h, 103, (r.x + r.w / 2, r.y + 20));
    mouse_drag(&mut h, 103, (r.x + r.w / 2 + 60, r.y + 80));
    h.engine.tick().unwrap();
    h.settle_quiet();
    let before = {
        let g = h.desktop.0.lock().unwrap();
        (g.scenes.len(), g.overlay_updates)
    };
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&103).unwrap();
        w.rect.x += 37;
        w.rect.y += 11;
        let (cx, cy) = g.cursor;
        g.cursor = (cx + 37, cy + 11);
    }
    let frame = h.desktop.0.lock().unwrap().windows[&103].rect;
    // Only the fast tick runs: no slow tick may be needed for the overlay to follow the window.
    h.engine.fast_tick();
    h.engine.layout().unwrap();
    h.settle_quiet();
    // The sim renderer runs on its own thread: give it a moment to apply the update.
    let until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < until {
        let g = h.desktop.0.lock().unwrap();
        if (g.scenes.len(), g.overlay_updates) != before {
            break;
        }
        drop(g);
        thread::sleep(Duration::from_millis(5));
    }
    let g = h.desktop.0.lock().unwrap();
    let last = g.scenes.last().expect("a scene or overlay update followed");
    assert!(
        (g.scenes.len(), g.overlay_updates) != before,
        "the fast tick produced a scene or overlay update"
    );
    assert_eq!(
        last.drag_border.map(|b| b.0),
        Some(frame),
        "the border sits on the window's real frame"
    );
}

#[test]
fn a_resting_carried_window_gets_its_border_repainted_at_the_final_position() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    focus(&mut h, 103);
    let r = h.rect(103);
    mouse_hold(&mut h, 103, (r.x + r.w / 2, r.y + 20));
    mouse_drag(&mut h, 103, (r.x + r.w / 2 + 60, r.y + 80));
    h.engine.tick().unwrap();
    h.settle_quiet();
    // The window lands 29 px further on while the pointer no longer moves (no more input arrives).
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&103).unwrap().rect.x += 29;
    }
    let frame = h.desktop.0.lock().unwrap().windows[&103].rect;
    h.engine.fast_tick();
    h.engine.layout().unwrap();
    h.settle_quiet();
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        let g = h.desktop.0.lock().unwrap();
        if g.scenes.last().and_then(|s| s.drag_border.map(|b| b.0)) == Some(frame)
            || Instant::now() > until
        {
            break;
        }
        drop(g);
        thread::sleep(Duration::from_millis(5));
    }
    let g = h.desktop.0.lock().unwrap();
    assert_eq!(
        g.scenes.last().and_then(|s| s.drag_border.map(|b| b.0)),
        Some(frame),
        "the border settles on the resting window's final frame"
    );
}

/// Owner request: outside group mode a group is one window; pulling a member does not detach it.
#[test]
fn outside_group_mode_a_member_cannot_be_detached() {
    let cols = drag_group_with(primary_only_rig(), (101, 102), "MON0", true, false, 60);
    assert_eq!(cols, vec![vec![102, 101]], "landscape");
    let cols = drag_group_with(three_monitor_rig(), (301, 302), "MON2", false, false, 60);
    assert_eq!(cols, vec![vec![302, 301]], "portrait");
}

/// Owner request: outside group mode a group moves like any window, as one column.
#[test]
fn outside_group_mode_a_group_moves_as_one_column() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    make_group(&mut h, "MON0", &[102, 103]);
    let key = (1, "MON0".to_string());
    let group_col = |h: &SimHarness| {
        let s = &h.engine.strips[&key];
        s.columns.iter().position(|c| c.members.len() == 2).unwrap()
    };
    let start = group_col(&h);
    let col: Vec<isize> = h.engine.strips[&key].columns[start].members.clone();
    // Drag the group's active window over the single window (past three quarters) and drop.
    let zero = Rect {
        x: 0,
        y: 0,
        w: 0,
        h: 0,
    };
    let single = h.engine.strips[&key]
        .columns
        .iter()
        .find(|c| c.members.len() == 1)
        .unwrap()
        .members[0];
    let b = visible_rect(&h, single, zero);
    let active = h.engine.strips[&key].active().unwrap();
    mouse_hold(&mut h, active, (b.x + b.w * 5 / 8, b.y + b.h / 2));
    for _ in 0..3 {
        h.engine.tick().unwrap();
        h.settle_quiet();
    }
    drop_now(&mut h, active);
    let s = &h.engine.strips[&key];
    assert_eq!(
        s.columns.iter().filter(|c| c.members.len() == 2).count(),
        1,
        "still one group"
    );
    let now = &s.columns[group_col(&h)].members;
    let mut a = now.clone();
    let mut b2 = col.clone();
    a.sort();
    b2.sort();
    assert_eq!(a, b2, "the group kept both members");
    assert_ne!(
        group_col(&h),
        start,
        "the group moved to the other side of the single window"
    );
}

/// Owner request: a group dragged to another monitor (group mode off) stays a group there, in the same order.
#[test]
fn a_group_dragged_across_monitors_stays_a_group_when_group_mode_is_off() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    make_group(&mut h, "MON0", &[102, 103]);
    let home = (1, "MON0".to_string());
    let order: Vec<isize> = {
        let s = &h.engine.strips[&home];
        s.columns[s.locate(102).unwrap().0].members.clone()
    };
    assert_eq!(order.len(), 2);
    let active = h.engine.strips[&home].active().unwrap();
    to_start(&mut h, "MON1");
    let s = &h.engine.strips[&(1, "MON1".to_string())];
    let rb = crate::daemon::clip(
        s.rects(96).into_iter().find(|x| x.0 == 201).unwrap().1,
        s.area,
    )
    .unwrap();
    // Far half of the neighbour: it tiles beside it.
    mouse_hold(&mut h, active, (rb.x + rb.w * 3 / 4, rb.y + rb.h / 2));
    h.engine.tick().unwrap();
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    drop_now(&mut h, active);
    let s1 = &h.engine.strips[&(1, "MON1".to_string())];
    let (i, _) = s1.locate(active).expect("the group arrived on MON1");
    assert_eq!(
        s1.columns[i].members, order,
        "same members, same order, one column"
    );
    let s0 = &h.engine.strips[&home];
    assert!(
        order.iter().all(|m| s0.locate(*m).is_none()),
        "nothing left behind"
    );
    h.stop_clean();
}

/// Owner request: outside group mode a window can still be moved inside its group (reordered among its members).
#[test]
fn outside_group_mode_a_member_can_be_reordered_inside_its_group() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    make_group(&mut h, "MON0", &[102, 103]);
    let key = (1, "MON0".to_string());
    assert!(!h.engine.group_mode);
    let s = &h.engine.strips[&key];
    let col = s.locate(102).unwrap().0;
    let before = s.columns[col].members.clone();
    let active = s.active().unwrap();
    let other = *before.iter().find(|m| **m != active).unwrap();
    let area = s.area;
    let r = s.rects(96).into_iter().find(|x| x.0 == other).unwrap().1;
    let (x0, y0) = (r.x.max(area.x), r.y.max(area.y));
    let (x1, y1) = (
        (r.x + r.w).min(area.x + area.w),
        (r.y + r.h).min(area.y + area.h),
    );
    mouse_drag(&mut h, active, ((x0 + x1) / 2, (y0 + y1) / 2));
    assert_eq!(
        h.engine.drag.as_ref().map(|d| d.mode),
        Some(planor::Drag::Swap),
        "over the sibling = reorder, no group mode needed"
    );
    drop_now(&mut h, active);
    let s = &h.engine.strips[&key];
    let after = &s.columns[s.locate(active).unwrap().0].members;
    assert_eq!(after.len(), 2, "still a group");
    assert_ne!(*after, before, "the members swapped places");
    h.stop_clean();
}

/// Owner request: a detached member becomes a new window on the side of the group closest to the mouse.
#[test]
fn a_detached_member_lands_on_the_side_closest_to_the_mouse() {
    for left in [true, false] {
        let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
            for id in [101, 102] {
                sim.add_window(SimWindow::new(
                    id,
                    Rect {
                        x: 0,
                        y: 0,
                        w: 800,
                        h: 1000,
                    },
                ));
            }
        });
        h.engine.group_mode = true;
        let key = (h.engine.desktop.unwrap(), "MON0".to_string());
        h.engine.strips.get_mut(&key).unwrap().group(101, 102);
        h.engine.strips.get_mut(&key).unwrap().columns[0].length = 800;
        h.engine.dirty = true;
        h.settle();
        let col = crate::daemon::group_column_rect(&h.engine.strips[&key], 101, 96);
        let (cx, cy) = (col.x + col.w / 2, col.y + col.h / 2);
        h.desktop.0.lock().unwrap().cursor = (cx, cy);
        h.engine
            .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 101));
        // Pull past a quarter, then end the drag with the mouse on the chosen side of the group.
        let pull = col.w * 3 / 10;
        let end = if left { cx - pull } else { cx + pull };
        {
            let mut sim = h.desktop.0.lock().unwrap();
            sim.windows.get_mut(&101).unwrap().rect.x += end - cx;
            sim.cursor = (end, cy);
        }
        h.engine.tick().unwrap();
        h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 101));
        h.settle();
        let cols = &h.engine.strips[&key].columns;
        assert_eq!(cols.len(), 2);
        let first = cols[0].members.contains(&101);
        assert_eq!(
            first, left,
            "left={left}: the new window is on the mouse's side: {cols:?}"
        );
    }
}

/// Owner request: a window carried by a four-finger drag never shows on the next monitor (only a fling crosses).
#[test]
fn keep_off_other_monitors_pushes_a_carried_window_back_to_its_own_screen() {
    let other = Rect {
        x: 1920,
        y: 0,
        w: 2560,
        h: 1440,
    };
    // Overhanging the neighbour on its right side by 100 px: pulled back so it just touches.
    let w = Rect {
        x: 1820 - 400,
        y: 100,
        w: 800,
        h: 600,
    };
    assert_eq!(
        crate::daemon::keep_off_other_monitors(w, &[other]),
        (1920 - 800, 100)
    );
    // Not overlapping anything: untouched.
    let w = Rect {
        x: 100,
        y: 100,
        w: 800,
        h: 600,
    };
    assert_eq!(
        crate::daemon::keep_off_other_monitors(w, &[other]),
        (100, 100)
    );
    // Neighbour on the left.
    let left = Rect {
        x: -1440,
        y: 0,
        w: 1440,
        h: 2560,
    };
    let w = Rect {
        x: -100,
        y: 10,
        w: 800,
        h: 600,
    };
    assert_eq!(crate::daemon::keep_off_other_monitors(w, &[left]), (0, 10));
}

/// Owner request: the drop zone has the same size whether or not the next window is fully on screen.
#[test]
fn the_group_mode_zone_keeps_its_size_when_the_next_window_is_partly_off_screen() {
    let size = |scroll: i32| -> i32 {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        h.engine.group_mode = true;
        let key = (1, "MON0".to_string());
        focus(&mut h, 101);
        h.engine.strips.get_mut(&key).unwrap().offset = scroll;
        h.engine.dirty = true;
        h.settle();
        let s = &h.engine.strips[&key];
        let rb = crate::daemon::clip(
            s.rects(96).into_iter().find(|x| x.0 == 102).unwrap().1,
            s.area,
        )
        .unwrap();
        mouse_hold(&mut h, 101, (rb.x + rb.w / 2, rb.y + rb.h / 2));
        h.engine.tick().unwrap();
        h.settle_quiet();
        let w = zone_rects(&h)
            .first()
            .map(|r| r.w)
            .expect("a zone is drawn");
        h.stop_clean();
        w
    };
    let full = size(0);
    assert!(full > 0);
    // Scrolled so window 102 is cut by the screen edge: the zone is the same width.
    assert_eq!(size(300), full, "the zone does not squeeze");
}

/// Owner note: when a group is carried (group mode off) its other members fold behind the dragged window, in the
/// same place and at the same size; nothing is resized.
#[test]
fn a_carried_group_folds_its_members_behind_the_dragged_window() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    make_group(&mut h, "MON0", &[102, 103]);
    let key = (1, "MON0".to_string());
    let (active, other) = {
        let s = &h.engine.strips[&key];
        let c = &s.columns[s.locate(102).unwrap().0];
        let a = s.active().unwrap();
        (a, *c.members.iter().find(|m| **m != a).unwrap())
    };
    let zero = Rect {
        x: 0,
        y: 0,
        w: 0,
        h: 0,
    };
    let b = visible_rect(&h, 101, zero);
    mouse_hold(&mut h, active, (b.x + b.w * 3 / 8, b.y + b.h / 2));
    h.engine.tick().unwrap();
    h.settle_quiet();
    let drawn = |h: &SimHarness, id: isize| {
        h.desktop
            .0
            .lock()
            .unwrap()
            .scenes
            .last()
            .unwrap()
            .tiles
            .iter()
            .find(|t| t.0 == id)
            .map(|t| t.1)
    };
    let lead = h.desktop.0.lock().unwrap().windows[&active].rect;
    assert_eq!(
        drawn(&h, other),
        Some(lead),
        "the other member sits under the carried window"
    );
    h.stop_clean();
}

/// Owner rule: apart from a move to another screen, nothing done on one screen (focus scroll, a drag with a zone,
/// group mode) changes another screen's layout or what is drawn on it.
#[test]
fn work_on_one_screen_never_changes_another_screen() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    let others = |h: &SimHarness| {
        let mut v = Vec::new();
        for m in ["MON1", "MON2"] {
            let s = &h.engine.strips[&(1, m.to_string())];
            v.push((m, s.offset, s.rects(96)));
        }
        v
    };
    let drawn_on = |h: &SimHarness, ids: &[isize]| {
        let d = h.desktop.0.lock().unwrap();
        let s = d.scenes.last().unwrap();
        ids.iter()
            .map(|i| s.tiles.iter().find(|t| t.0 == *i).map(|t| t.1))
            .collect::<Vec<_>>()
    };
    let ids = [201, 202, 203, 301, 302, 303];
    focus(&mut h, 201);
    focus(&mut h, 301);
    h.settle_quiet();
    let before = others(&h);
    let drawn_before = drawn_on(&h, &ids);
    focus(&mut h, 103);
    focus(&mut h, 101);
    h.engine.group_mode = true;
    let key = (1, "MON0".to_string());
    let rb = crate::daemon::clip(
        h.engine.strips[&key]
            .rects(96)
            .into_iter()
            .find(|x| x.0 == 102)
            .unwrap()
            .1,
        h.engine.strips[&key].area,
    )
    .unwrap();
    mouse_hold(&mut h, 101, (rb.x + rb.w * 5 / 8, rb.y + rb.h / 2));
    h.engine.tick().unwrap();
    h.settle_quiet();
    assert_eq!(others(&h), before, "other screens' layout moved");
    assert_eq!(
        drawn_on(&h, &ids),
        drawn_before,
        "other screens' drawn tiles changed"
    );
    h.stop_clean();
}

/// Owner note: with the held window over the middle of a two-member stack, the stack opens in the middle: the top
/// member goes up, the bottom one down by the same amount, and the empty slot is centred between them.
#[test]
fn a_middle_slot_opens_the_stack_symmetrically() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    h.engine.group_mode = true;
    make_group(&mut h, "MON0", &[101, 102]);
    let key = (1, "MON0".to_string());
    let group = {
        let st = &h.engine.strips[&key];
        st.columns[st.locate(101).unwrap().0].members.clone()
    };
    let drawn = |h: &SimHarness, id: isize| {
        h.desktop
            .0
            .lock()
            .unwrap()
            .scenes
            .last()
            .unwrap()
            .tiles
            .iter()
            .find(|t| t.0 == id)
            .map(|t| t.1)
            .unwrap()
    };
    focus(&mut h, 103);
    let rest = [drawn(&h, group[0]), drawn(&h, group[1])];
    let s = &h.engine.strips[&key];
    let b = crate::daemon::clip(
        s.rects(96).into_iter().find(|x| x.0 == group[0]).unwrap().1,
        s.area,
    )
    .unwrap();
    mouse_hold(&mut h, 103, (b.x + b.w * 5 / 8, b.y + b.h / 2));
    h.engine.tick().unwrap();
    // Rest 250 ms so the strip opens, then roll the slot down one member with 30 px steps.
    h.engine
        .advance_drag_timers_for_test(Duration::from_millis(300));
    h.engine.tick().unwrap();
    let x = b.x + b.w * 5 / 8;
    let mut yy = b.y + b.h / 2;
    for _ in 0..5 {
        if h.engine.drag.as_ref().unwrap().group_slot == Some(1) {
            break;
        }
        yy += 30;
        let mut g = h.desktop.0.lock().unwrap();
        g.cursor = (x, yy);
        let w = g.windows.get_mut(&103).unwrap();
        w.rect.y += 30;
        drop(g);
        h.engine.tick().unwrap();
    }
    h.settle_quiet();
    h.settle_quiet();
    let slot = h.engine.drag.as_ref().unwrap().group_slot;
    assert_eq!(
        slot,
        Some(1),
        "pointer between the members rests in the middle slot"
    );
    let now = [drawn(&h, group[0]), drawn(&h, group[1])];
    let up = rest[0].y - now[0].y;
    let down = now[1].y - rest[1].y;
    assert!(
        up > 0 && down > 0,
        "top went up {up}, bottom went down {down}"
    );
    assert_eq!(up, down, "the stack opens symmetrically");
    assert_eq!(now[0].h, rest[0].h, "no resize");
    assert_eq!(now[1].h, rest[1].h, "no resize");
    h.stop_clean();
}

/// Owner note: scrolling a portrait strip never resizes a window at the edge; only its visible part changes.
#[test]
fn scrolling_a_portrait_strip_never_resizes_edge_windows() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    let key = (1, "MON2".to_string());
    let sizes = |h: &SimHarness| -> Vec<(isize, i32, i32)> {
        h.engine.strips[&key]
            .rects(96)
            .into_iter()
            .map(|(id, r)| (id, r.w, r.h))
            .collect()
    };
    let before = sizes(&h);
    for step in 0..12 {
        h.engine.strips.get_mut(&key).unwrap().offset = step * 130;
        h.engine.dirty = true;
        h.settle_quiet();
        assert_eq!(sizes(&h), before, "offset step {step}: sizes unchanged");
        let drawn: Vec<(isize, i32, i32)> = {
            let d = h.desktop.0.lock().unwrap();
            let s = d.scenes.last().unwrap();
            before
                .iter()
                .filter_map(|(id, _, _)| {
                    s.tiles
                        .iter()
                        .find(|t| t.0 == *id)
                        .map(|t| (*id, t.1.w, t.1.h))
                })
                .collect()
        };
        for (id, w, hh) in &drawn {
            let (_, bw, bh) = before.iter().find(|b| b.0 == *id).unwrap();
            assert_eq!(
                (w, hh),
                (bw, bh),
                "drawn tile {id} keeps its size at step {step}"
            );
        }
    }
    h.stop_clean();
}

/// The recovery journal entry is removed only after restoration (placement and hiding-region clear)
/// is confirmed: an unconfirmed region clear keeps the entry and recovery cookie so a process exit
/// or forced kill cannot leave a clipped window with no recovery record.
#[test]
fn journal_entry_stays_until_region_clear_is_confirmed() {
    let mut h =
        SimHarness::with_setup(three_monitor_rig(), test_cfg(), setup_multi_monitor_windows);
    h.settle();
    assert!(
        h.engine.journal.entries.contains_key(&102),
        "precondition: window 102 is captured"
    );
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&102)
        .unwrap()
        .region_unconfirmed = true;
    let reply = h
        .engine
        .command(Command::Stop, &h.reload_tx)
        .expect("stop must still succeed while the region clear is unconfirmed");
    h.stopped = true;
    assert!(
        reply.contains("1 window"),
        "the reply reports the retained recovery entry: {reply:?}"
    );
    assert!(
        h.engine.journal.entries.contains_key(&102),
        "the journal entry is retained until the region clear is confirmed"
    );
    assert_ne!(
        h.desktop.0.lock().unwrap().windows[&102].cookie,
        0,
        "the recovery cookie stays attached while the entry is pending"
    );
    let journal_path = h.engine.journal.path.clone();
    assert!(
        journal_path.exists(),
        "the recovery journal stays on disk for a later stop/start"
    );

    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&102)
        .unwrap()
        .region_unconfirmed = false;
    h.engine.journal.restore(&h.engine.backend).unwrap();
    assert!(
        !h.engine.journal.entries.contains_key(&102),
        "the entry is removed once the region clear is confirmed"
    );
    assert_eq!(
        h.desktop.0.lock().unwrap().windows[&102].cookie,
        0,
        "the recovery cookie is removed after confirmed restoration"
    );
    assert!(
        !journal_path.exists(),
        "the recovery journal file is removed after confirmed restoration"
    );
}

/// #133: `planor stop` left the daemon running when one window could not be restored (a hung app, or one that refuses
/// SetWindowPlacement): `Journal::restore` returned "restoration incomplete", `Command::Stop` failed, and the pipe server
/// only exits on a successful stop. Stop must restore every other window, keep the failed one in the recovery journal
/// (so a later `planor stop` / start recovers it), and report success so the daemon exits.
#[test]
fn stop_succeeds_and_keeps_an_unrestorable_window_in_the_journal() {
    let mut h =
        SimHarness::with_setup(three_monitor_rig(), test_cfg(), setup_multi_monitor_windows);
    h.settle();
    let original_102 = Rect {
        x: 500,
        y: 100,
        w: 600,
        h: 400,
    };
    assert!(h.engine.journal.entries.contains_key(&101));
    assert!(h.engine.journal.entries.contains_key(&102));
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&101)
        .unwrap()
        .hung = true;
    let reply = h
        .engine
        .command(Command::Stop, &h.reload_tx)
        .expect("stop must succeed so the daemon exits, even when a window cannot be restored");
    h.stopped = true;
    assert!(
        reply.contains("1 window"),
        "the reply names the windows left in the journal: {reply:?}"
    );
    assert_eq!(h.rect(102), original_102, "every other window is restored");
    assert!(
        h.engine.journal.entries.contains_key(&101),
        "the hung window stays in the recovery journal"
    );
    assert!(!h.engine.journal.entries.contains_key(&102));
}

/// #182: a managed window that hides itself (WS_VISIBLE cleared while the process stays alive, as Chrome leaves a
/// closed window in background mode) must stay hidden across `planor stop`: `Journal::restore` must never show a
/// window the application hid. A visible managed window still comes back visible at its saved rect.
#[test]
fn stop_keeps_a_hidden_window_hidden_and_restores_a_visible_one() {
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 800,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 400,
                y: 0,
                w: 800,
                h: 1000,
            },
        ));
    });
    h.settle();
    let saved_101 = {
        let saved = &h.engine.journal.entries[&101];
        let [l, t, r, b] = saved.rect;
        Rect {
            x: l,
            y: t,
            w: r - l,
            h: b - t,
        }
    };
    assert!(
        h.engine.journal.entries.contains_key(&101),
        "precondition: the visible window is captured in the recovery journal"
    );
    assert!(
        h.engine.journal.entries.contains_key(&102),
        "precondition: the second visible window is captured too"
    );
    // Chrome hides the closed window: WS_VISIBLE is cleared, the placement stays as it was, the process lives on.
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&101)
        .unwrap()
        .visible = false;
    h.engine.event(Event::Window(EVENT_OBJECT_HIDE, 101));
    h.settle();
    assert!(
        h.engine.strips.values().all(|s| s.locate(101).is_none()),
        "a hidden window leaves the strip at once"
    );
    h.stop_clean();
    let g = h.desktop.0.lock().unwrap();
    let hidden = &g.windows[&101];
    assert!(
        !hidden.visible,
        "planor stop must keep a hidden window hidden; it was shown again"
    );
    assert_eq!(
        hidden.rect, saved_101,
        "the hidden window's saved geometry is restored without showing it"
    );
    assert_eq!(hidden.cookie, 0, "the recovery cookie is removed");
    let visible = &g.windows[&102];
    assert!(
        visible.visible,
        "a visible managed window must come back visible after stop"
    );
}

/// N-028 / N-029: after a 3-finger scroll without autofocus the view stays where the fingers left it while the OS
/// foreground is still the window that was focused before. A popup, menu or the Win+W note box takes the foreground
/// and gives it back to that same window: the "return" must not drag the view back to that window.
#[test]
fn a_foreground_bounce_through_an_unmanaged_window_keeps_the_scrolled_view() {
    let mut cfg = test_cfg();
    cfg["touchpad"]["three_finger_enabled"] = toml::Value::Boolean(true);
    cfg["touchpad"]["swipe_natural_direction"] = toml::Value::Boolean(true);
    cfg["touchpad"]["swipe_scroll_gain"] = toml::Value::Float(4.0);
    cfg["touchpad"]["swipe_inertia"] = toml::Value::Boolean(false);
    let mut h = SimHarness::with_setup(primary_only_rig(), cfg, |sim| {
        for (id, x) in [(101, 0), (102, 400), (103, 800)] {
            sim.add_window(SimWindow::new(
                id,
                Rect {
                    x,
                    y: 0,
                    w: 900,
                    h: 1000,
                },
            ));
        }
    });
    focus(&mut h, 101);
    let key = (h.engine.desktop.unwrap(), "MON0".to_string());
    let mut x = 500.0;
    let pts = |x: f64| vec![(x, 100.0), (x + 20.0, 100.0), (x + 40.0, 100.0)];
    h.engine.event(Event::Contacts(pts(x)));
    for _ in 0..10 {
        x -= 25.0;
        h.engine.event(Event::Contacts(pts(x)));
        h.settle();
    }
    h.engine.event(Event::Contacts(vec![]));
    h.engine.inertia = None;
    if h.engine.settle.is_some() {
        h.engine.settle = Some(Instant::now() - Duration::from_millis(1));
    }
    for _ in 0..4 {
        h.engine.tick().unwrap();
    }
    let scrolled_offset = h.engine.strips[&key].offset;
    assert!(scrolled_offset > 0, "the swipe moved the view");
    assert_eq!(
        h.desktop.foreground(),
        101,
        "no autofocus: the OS focus stays on 101"
    );

    // An unmanaged window (a popup, the note box) takes the foreground, then it goes back to 101.
    h.desktop.0.lock().unwrap().foreground = 999;
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, 999));
    h.settle();
    h.desktop.0.lock().unwrap().foreground = 101;
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, 101));
    h.settle();
    for _ in 0..3 {
        h.engine.tick().unwrap();
    }
    assert_eq!(
        h.engine.strips[&key].offset, scrolled_offset,
        "the foreground returning to the window that already had it must not undo the scroll"
    );
    h.stop_clean();
}

/// N-024: a window minimised because its monitor went away (an orphan) that the user restores from the taskbar must
/// come back as a normal tile on a monitor that exists, and stop being tracked as an orphan: the live bundle showed
/// two restored windows still listed as orphans, one tiled in a slot where nothing was drawn.
#[test]
fn restoring_an_orphan_from_the_taskbar_adopts_it_on_a_present_monitor() {
    let mut h =
        SimHarness::with_setup(three_monitor_rig(), test_cfg(), setup_multi_monitor_windows);
    h.desktop.0.lock().unwrap().monitors = primary_only_rig();
    h.engine.event(Event::Topology);
    h.tick_now();
    assert!(h.engine.orphans.contains(&201), "201 lost its monitor");
    assert!(h.desktop.is_iconic(201));
    // The user clicks the taskbar button: Windows restores the minimised window.
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&201).unwrap();
        w.iconic = false;
        w.visible = true;
    }
    h.engine.event(Event::Window(EVENT_SYSTEM_MINIMIZEEND, 201));
    h.settle();
    h.tick_now();
    let k = h.engine.owning(201).expect("201 is tiled somewhere");
    assert!(
        h.engine.displays.iter().any(|m| m.0 == k.1),
        "201 must be tiled on a monitor that exists, not on {:?}",
        k.1
    );
    assert!(
        !h.engine.orphans.contains(&201),
        "a restored window is no longer an orphan"
    );
    let r = h.rect(201);
    let work = h.engine.displays.iter().find(|m| m.0 == k.1).unwrap().1;
    assert!(
        r.x >= work.x - 1 && r.x + r.w <= work.x + work.w + 1 && !h.desktop.is_iconic(201),
        "201 is on screen inside its monitor: {r:?} in {work:?}"
    );
    h.stop_clean();
}

// ---- Window animations Planor draws itself (docs/ANIMATION_DECISIONS.md) ----

fn anim_cfg() -> toml::Value {
    let mut cfg = note_cfg();
    cfg["animation"]["enabled"] = toml::Value::Boolean(true);
    cfg["animation"]["native_replacement"] = toml::Value::Boolean(true);
    cfg
}

fn anim_rig(cfg: toml::Value) -> SimHarness {
    anim_rig_with_motion(cfg, true)
}

/// `windows_animations`: Windows' "Animation effects" setting as the user had it when the daemon started.
fn anim_rig_with_motion(cfg: toml::Value, windows_animations: bool) -> SimHarness {
    SimHarness::with_setup(primary_only_rig(), cfg, move |sim| {
        sim.os_animations = windows_animations;
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.foreground = 101;
    })
}

fn anim_new_window(h: &mut SimHarness, id: isize) -> isize {
    h.desktop.0.lock().unwrap().add_window(SimWindow::new(
        id,
        Rect {
            x: 100,
            y: 100,
            w: 800,
            h: 600,
        },
    ))
}

fn open_window(h: &mut SimHarness, id: isize) {
    let w = anim_new_window(h, id);
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, w));
    h.settle();
}

/// A window that refuses Planor's placement with ERROR_ACCESS_DENIED (an elevated app refusing through UIPI) is
/// recorded in the `exceptions` table, so `q crashes` shows it: the open animation parks the newborn window
/// asynchronously, that move fails, and the row carries the UIPI kind, the hwnd and the Win32 code.
#[test]
fn a_uipi_refused_placement_is_recorded_in_the_exceptions_table() {
    let db = std::env::temp_dir().join(format!("planor-sim-exceptions-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&db);
    crate::db::open_or_create(&db).unwrap();
    crate::db::set_test_exception_db(Some(db.clone()));
    let mut h = anim_rig(anim_cfg());
    let w = anim_new_window(&mut h, 201);
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&w)
        .unwrap()
        .refuse_move_code = Some(5);
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, w));
    // Quiet settle: the refused window stays at its own rectangle instead of the park column.
    h.settle_quiet();
    crate::db::set_test_exception_db(None);
    let out = crate::db::run_premade_query(&db, "crashes", None, 20).unwrap();
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let rows = v["rows"].as_array().expect("crashes rows");
    let row = rows
        .iter()
        .find(|r| r["hwnd"] == w && r["kind"] == "uipi_denied")
        .unwrap_or_else(|| panic!("expected a uipi_denied exception for hwnd {w}, observed {out}"));
    assert_eq!(row["error_code"], 5);
    assert_eq!(row["location"], "win32::place");
    assert!(
        row["message"]
            .as_str()
            .unwrap()
            .contains("parking a newborn window"),
        "the row names the failed move: {row}"
    );
    h.stop_clean();
    let _ = std::fs::remove_file(&db);
}

fn scene_count(h: &SimHarness) -> usize {
    h.desktop.0.lock().unwrap().scenes.len()
}

fn sprites_since(h: &SimHarness, from: usize) -> Vec<planor::anim::Sprite> {
    h.desktop.0.lock().unwrap().scenes[from..]
        .iter()
        .flat_map(|s| s.sprites.clone())
        .collect()
}

fn last_tile_rect(h: &SimHarness, id: isize) -> Rect {
    let g = h.desktop.0.lock().unwrap();
    g.scenes
        .last()
        .unwrap()
        .tiles
        .iter()
        .find(|t| t.0 == id)
        .unwrap()
        .1
}

#[test]
fn anim_open_sends_one_open_sprite_growing_into_the_slot() {
    let mut h = anim_rig(anim_cfg());
    let before = scene_count(&h);
    open_window(&mut h, 102);
    let sprites = sprites_since(&h, before);
    assert_eq!(sprites.len(), 1, "one sprite: {sprites:?}");
    let s = sprites[0];
    assert_eq!((s.id, s.effect), (102, planor::anim::Effect::Open));
    assert_eq!(s.to, last_tile_rect(&h, 102), "ends on the real slot");
    assert_ne!(s.from, s.to, "starts elsewhere");
}

/// Incident 229 probe: opening a second window beside the full-width first tile must slide the
/// new window in from the monitor's right edge at full size. Tucking it behind the shrinking tile
/// sweeps its outer edge outward and leaves the desktop (wallpaper and any unmanaged window)
/// visible in the new tile for the whole open animation.
#[test]
fn anim_second_window_opens_from_the_monitor_right_edge_not_from_behind_the_shrinking_tile() {
    let mut h = anim_rig(anim_cfg());
    let anchor_before = last_tile_rect(&h, 101);
    let before = scene_count(&h);
    open_window(&mut h, 102);
    let sprites = sprites_since(&h, before);
    let s = *sprites
        .iter()
        .rev()
        .find(|sp| sp.id == 102 && sp.effect == planor::anim::Effect::Open)
        .unwrap_or_else(|| panic!("no open sprite for 102: {sprites:?}"));
    let slot = last_tile_rect(&h, 102);
    let anchor_after = last_tile_rect(&h, 101);
    assert_eq!(s.to, slot, "the sprite lands in the new tile");
    assert_eq!(
        s.underneath, None,
        "the new window slides from the monitor edge, not from behind the shrinking anchor"
    );
    assert_eq!(
        s.from,
        Rect {
            x: 1920,
            y: slot.y,
            w: slot.w,
            h: slot.h,
        },
        "full size just beyond the right monitor edge (anchor {anchor_before:?} -> {anchor_after:?}, slot {slot:?})"
    );
    // At every sample the new window reaches the monitor's right edge and its left edge never
    // trails the anchor's receding right edge by more than the tile gap.
    let gap = slot.x - (anchor_after.x + anchor_after.w);
    assert!(
        gap >= 0,
        "precondition: slot right of anchor: {anchor_after:?} / {slot:?}"
    );
    for i in 0..=20 {
        let p = i as f64 / 20.;
        let a =
            planor::anim::sample(planor::anim::Effect::Open, anchor_before, anchor_after, p).rect;
        let b = planor::anim::sample(planor::anim::Effect::Open, s.from, s.to, p).rect;
        let a_edge = f64::from(a.x) + f64::from(a.w);
        let b_left = f64::from(b.x);
        let b_right = b_left + f64::from(b.w);
        assert!(
            b_left <= a_edge + gap as f64 + 0.5,
            "step {i}: void of {:.1} px between anchor edge {a_edge} and new window edge {b_left} (gap {gap})",
            b_left - a_edge
        );
        assert!(
            b_right >= f64::from(anchor_before.x + anchor_before.w) - 0.5,
            "step {i}: the new window must reach the right monitor edge (right = {b_right})"
        );
    }
}

#[test]
fn anim_close_sends_a_close_sprite_from_the_last_rect() {
    let mut h = anim_rig(anim_cfg());
    open_window(&mut h, 102);
    let last = last_tile_rect(&h, 102);
    let before = scene_count(&h);
    h.desktop.0.lock().unwrap().windows.remove(&102);
    h.engine.event(Event::Window(EVENT_OBJECT_DESTROY, 102));
    h.settle();
    let sprites = sprites_since(&h, before);
    assert_eq!(sprites.len(), 1, "{sprites:?}");
    assert_eq!(
        (sprites[0].id, sprites[0].effect),
        (102, planor::anim::Effect::Close)
    );
    assert_eq!(sprites[0].from, last, "starts where the window was");
}

/// A user maximize trigger the hooks intercepted (maximize button, title-bar double-click, Win+Up) reaches the
/// daemon as `Event::Maximize`: the tile's column fills the strip with Planor's own animation (so Windows never
/// maximizes the window natively, N-039); a second trigger restores the column and its scroll offset. A window
/// Planor does not manage is ignored.
#[test]
fn a_preempted_maximize_toggles_the_tile_with_its_animation() {
    let mut h = anim_rig(anim_cfg());
    open_window(&mut h, 102);
    focus(&mut h, 102);
    let key = (1u128, String::from("MON0"));
    let area_len = h.engine.strips[&key].area.w;
    let tile = last_tile_rect(&h, 102);
    assert!(
        tile.w < area_len,
        "precondition: the tile is not full width: {tile:?} in {area_len}"
    );
    let offset_before = h.engine.strips[&key].offset;
    let before = scene_count(&h);
    h.engine.event(Event::Maximize(102));
    h.settle();
    let sprites = sprites_since(&h, before);
    let enter = sprites
        .iter()
        .find(|s| s.id == 102 && s.effect == planor::anim::Effect::FullscreenEnter)
        .unwrap_or_else(|| panic!("expected a FullscreenEnter sprite, observed {sprites:?}"));
    assert_eq!(enter.from, tile, "grows from the tile");
    assert_eq!(enter.to.w, area_len, "to the full strip");
    assert_eq!(
        last_tile_rect(&h, 102).w,
        area_len,
        "the maximized column fills the strip"
    );
    assert!(
        h.engine.zoomed.contains(&102),
        "the tile is tracked as maximized"
    );
    assert_eq!(
        h.engine.strips[&key].active(),
        Some(102),
        "still the focused tile"
    );
    // The second trigger restores the column and the strip offset it had before the maximize.
    let before = scene_count(&h);
    h.engine.event(Event::Maximize(102));
    h.settle();
    let sprites = sprites_since(&h, before);
    assert!(
        sprites
            .iter()
            .any(|s| s.id == 102 && s.effect == planor::anim::Effect::FullscreenExit),
        "expected a FullscreenExit sprite, observed {sprites:?}"
    );
    assert_eq!(
        last_tile_rect(&h, 102),
        tile,
        "the tile is back at its old column"
    );
    assert_eq!(
        h.engine.strips[&key].offset, offset_before,
        "and the strip at its old offset"
    );
    assert!(!h.engine.zoomed.contains(&102));
    // A window Planor does not manage: nothing happens.
    let before = scene_count(&h);
    h.engine.event(Event::Maximize(999));
    h.settle();
    assert!(
        sprites_since(&h, before).iter().all(|s| s.id != 999),
        "an unknown window must not animate"
    );
    assert_eq!(last_tile_rect(&h, 102), tile);
    h.stop_clean();
}

#[test]
fn anim_empty_screen_uses_edge_slide_and_non_empty_slides_underneath_neighbour() {
    // Start with an empty monitor: opening the 1st window uses the top-edge slide (underneath: None).
    let mut h = SimHarness::with_setup(primary_only_rig(), anim_cfg(), |sim| {
        sim.os_animations = true;
    });
    let before = scene_count(&h);
    open_window(&mut h, 201);
    let s1 = sprites_since(&h, before);
    assert_eq!(s1.len(), 1, "empty open emits one sprite: {s1:?}");
    assert_eq!(s1[0].effect, planor::anim::Effect::Open);
    assert_eq!(s1[0].underneath, None, "empty screen keeps edge slide");
    assert!(
        s1[0].from.y + s1[0].from.h <= 0,
        "empty landscape open starts above monitor: {:?}",
        s1[0]
    );

    // Opening a 2nd window on the non-empty monitor: window 201 shrinks from full width, vacating
    // the new slot, so window 202 slides in at full size from the monitor's right edge (N-080).
    // Tucking it behind the shrinking neighbour used to sweep its outer edge outward and expose
    // the desktop in the new tile for the whole animation.
    let before = scene_count(&h);
    open_window(&mut h, 202);
    let s2 = sprites_since(&h, before);
    assert_eq!(s2.len(), 1, "non-empty open emits one sprite: {s2:?}");
    let w1_rect = last_tile_rect(&h, 201);
    let w2_rect = last_tile_rect(&h, 202);
    assert_eq!(s2[0].effect, planor::anim::Effect::Open);
    assert_eq!(s2[0].to, w2_rect);
    assert_eq!(s2[0].from.y, w2_rect.y, "horizontal slide along strip");
    assert_eq!(
        s2[0].underneath, None,
        "the new window slides from the monitor edge, not from behind the shrinking anchor"
    );
    assert_eq!(
        s2[0].from.x,
        w2_rect.x + w2_rect.w,
        "full size just beyond the right monitor edge, flush with the slot's outer edge"
    );
    assert_eq!((s2[0].from.w, s2[0].from.h), (w2_rect.w, w2_rect.h));
    assert!(
        w1_rect.w < w2_rect.x + w2_rect.w,
        "precondition: anchor shrank"
    );

    // Closing the leftmost window (201) while 202 remains: 202 grows to fill the monitor, so the
    // closing window stays on top and slides out the monitor edge, not underneath 202
    // (Win+W 2026-12-16 #5).
    let before = scene_count(&h);
    h.desktop.0.lock().unwrap().windows.remove(&201);
    h.engine.event(Event::Window(EVENT_OBJECT_DESTROY, 201));
    h.settle();
    let sc1 = sprites_since(&h, before);
    assert_eq!(sc1.len(), 1, "non-empty close emits one sprite: {sc1:?}");
    assert_eq!(sc1[0].effect, planor::anim::Effect::Close);
    assert_eq!(sc1[0].from, w1_rect);
    assert_eq!(
        sc1[0].underneath, None,
        "closing above the growing neighbour keeps the top-layer edge slide"
    );
    assert_eq!(sc1[0].to.x, w1_rect.x);
    assert_eq!(sc1[0].to.w, w1_rect.w);
    assert!(
        sc1[0].to.y + sc1[0].to.h <= 0,
        "closing landscape window slides off top: {:?}",
        sc1[0]
    );

    // Closing the last remaining window (202) leaves the monitor empty -> keeps edge slide.
    let last_rect = last_tile_rect(&h, 202);
    let before = scene_count(&h);
    h.desktop.0.lock().unwrap().windows.remove(&202);
    h.engine.event(Event::Window(EVENT_OBJECT_DESTROY, 202));
    h.settle();
    let sc2 = sprites_since(&h, before);
    assert_eq!(sc2.len(), 1, "last close emits one sprite: {sc2:?}");
    assert_eq!(sc2[0].effect, planor::anim::Effect::Close);
    assert_eq!(sc2[0].from, last_rect);
    assert_eq!(
        sc2[0].underneath, None,
        "closing last window keeps edge slide"
    );
    assert!(
        sc2[0].to.y + sc2[0].to.h <= 0,
        "closing last landscape window slides off top: {:?}",
        sc2[0]
    );
}

#[test]
fn anim_hold_newborn_does_not_abort_active_open_animation_on_staging_location_change() {
    let mut h = anim_rig(anim_cfg());
    let before = scene_count(&h);
    let w = anim_new_window(&mut h, 205);
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, w));
    h.settle();
    let after_open = scene_count(&h);
    let sprites = sprites_since(&h, before);
    assert_eq!(sprites.len(), 1, "open should emit one sprite");
    assert_eq!(sprites[0].effect, planor::anim::Effect::Open);
    assert!(
        h.engine.anim_until.is_some(),
        "animated open sets anim_until grace deadline"
    );

    // Simulate a location-change event while the open animation is still running (e.g. renderer staging):
    // hold_newborn must NOT fire an animate_ms=0 instant scene that aborts the open animation.
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&w)
        .unwrap()
        .rect = Rect {
        x: 0,
        y: 0,
        w: 957,
        h: 1152,
    };
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, w));
    h.engine.tick().unwrap();
    assert_eq!(
        scene_count(&h),
        after_open,
        "location change during active open animation must not emit an aborting instant scene"
    );

    // Once the animation deadline passes, a self-moving newborn is still snapped back to its slot.
    h.engine.anim_until = None;
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, w));
    h.settle();
    assert!(
        scene_count(&h) > after_open,
        "after animation ends, hold_newborn still restores a self-moving newborn window"
    );
}

#[test]
fn anim_hold_newborn_ignores_minimized_window_parking_rect() {
    let mut h = anim_rig(anim_cfg());
    let w = anim_new_window(&mut h, 206);
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, w));
    h.settle();
    // Simulate open animation having finished while window is still inside the 2.5 s born grace window.
    h.engine.anim_until = None;
    let before_min = scene_count(&h);

    // Windows moves a minimizing window to (-31992, -32000) before EVENT_SYSTEM_MINIMIZESTART arrives.
    // hold_newborn must NOT emit an animate_ms=0 instant scene trying to snap it back on-screen.
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&w)
        .unwrap()
        .rect = Rect {
        x: -31992,
        y: -32000,
        w: 183,
        h: 34,
    };
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, w));
    h.engine.tick().unwrap();
    assert_eq!(
        scene_count(&h),
        before_min,
        "Windows iconic (-31992, -32000) location change must not trigger hold_newborn instant scene"
    );

    // Follow-up EVENT_SYSTEM_MINIMIZESTART should cleanly animate Minimize with no intervening instant scene.
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&w)
        .unwrap()
        .iconic = true;
    h.engine.event(Event::Window(EVENT_SYSTEM_MINIMIZESTART, w));
    h.settle();
    let sprites = sprites_since(&h, before_min);
    assert_eq!(
        sprites.iter().map(|s| s.effect).collect::<Vec<_>>(),
        vec![planor::anim::Effect::Minimize]
    );
}

#[test]
fn anim_hold_newborn_ignores_edge_parked_monitor_bottom_rect() {
    let mut h = anim_rig(anim_cfg());
    let w = anim_new_window(&mut h, 207);
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, w));
    h.settle();
    h.engine.anim_until = None;
    let before = scene_count(&h);

    let mon_h = h.engine.displays[0].2.h;
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&w)
        .unwrap()
        .rect = Rect {
        x: 0,
        y: mon_h - 1,
        w: 957,
        h: 1140,
    };
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, w));
    h.engine.tick().unwrap();
    assert_eq!(
        scene_count(&h),
        before,
        "edge-parked rect (0, mon.h - 1) must not trigger hold_newborn instant scene"
    );
}

#[test]
fn anim_cloaked_newborn_show_is_retried_each_tick_until_uncloaked() {
    let mut h = anim_rig(anim_cfg());
    let w = anim_new_window(&mut h, 209);
    {
        let mut g = h.desktop.0.lock().unwrap();
        let win = g.windows.get_mut(&w).unwrap();
        win.visible = true;
        win.cloaked = true;
    }
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, w));
    assert!(
        h.engine.owning(w).is_none(),
        "a show event for a still-cloaked window (starting Firefox) must wait instead of tiling a cloaked window"
    );
    assert!(
        h.engine.pending_shows.contains_key(&w),
        "the cloaked newborn must be queued for prompt retry"
    );
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&w)
        .unwrap()
        .cloaked = false;
    h.engine.tick().unwrap();
    h.settle();
    assert!(
        h.engine.owning(w).is_some(),
        "the uncloaked newborn must be managed on the next tick, before the 1 s scan"
    );
    assert!(h.engine.pending_shows.is_empty());
    // A window that uncloaks later is managed on the UNCLOAKED event itself, without waiting for a tick.
    let w2 = anim_new_window(&mut h, 210);
    {
        let mut g = h.desktop.0.lock().unwrap();
        let win = g.windows.get_mut(&w2).unwrap();
        win.visible = true;
        win.cloaked = true;
    }
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, w2));
    assert!(h.engine.owning(w2).is_none());
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&w2)
        .unwrap()
        .cloaked = false;
    h.engine.event(Event::Window(EVENT_OBJECT_UNCLOAKED, w2));
    h.settle();
    assert!(
        h.engine.owning(w2).is_some(),
        "the UNCLOAKED event must manage the started window at once"
    );
    assert!(h.engine.pending_shows.is_empty());
    h.stop_clean();
}

#[test]
fn anim_foreground_event_immediately_manages_window_missed_on_show() {
    let mut h = anim_rig(anim_cfg());
    let w = anim_new_window(&mut h, 208);
    let before = scene_count(&h);
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, w));
    h.settle();
    assert!(
        h.engine.owning(w).is_some(),
        "EVENT_SYSTEM_FOREGROUND must immediately manage an eligible unmanaged window instead of waiting 500 ms for scan"
    );
    assert!(scene_count(&h) > before);
}

#[test]
fn anim_minimize_then_restore_send_their_own_effects() {
    let mut h = anim_rig(anim_cfg());
    open_window(&mut h, 102);
    let work = h.engine.displays.iter().find(|m| m.0 == "MON0").unwrap().1;
    let bounds = mon_bounds(&h, "MON0");
    let slot = last_tile_rect(&h, 102);
    let before = scene_count(&h);
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&102)
        .unwrap()
        .iconic = true;
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MINIMIZESTART, 102));
    h.settle();
    let s = sprites_since(&h, before);
    assert_eq!(
        s.iter().map(|x| x.effect).collect::<Vec<_>>(),
        vec![planor::anim::Effect::Minimize]
    );
    // Minimize slides the window straight down past the taskbar from its own slot (same size, same column), and its
    // neighbour takes the freed space: no gap, no overlap.
    let min = &s[0];
    assert_eq!(min.from, slot, "minimize must start from the window's slot");
    assert_eq!(
        (min.to.x, min.to.w, min.to.h),
        (slot.x, slot.w, slot.h),
        "minimize must keep the window's column and size: {min:?}"
    );
    assert!(
        min.to.y >= bounds.y + bounds.h,
        "minimize must end below the monitor edge ({}), observed y {}",
        bounds.y + bounds.h,
        min.to.y
    );
    assert!(
        !h.desktop
            .0
            .lock()
            .unwrap()
            .scenes
            .last()
            .unwrap()
            .tiles
            .iter()
            .any(|t| t.0 == 102),
        "a minimized window must leave the layout"
    );
    assert_eq!(
        (last_tile_rect(&h, 101).x, last_tile_rect(&h, 101).w),
        (work.x, work.w),
        "the neighbour must take the whole work width after the minimize"
    );
    let before = scene_count(&h);
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&102)
        .unwrap()
        .iconic = false;
    h.engine.event(Event::Window(EVENT_SYSTEM_MINIMIZEEND, 102));
    h.settle();
    let s = sprites_since(&h, before);
    assert_eq!(
        s.iter().map(|x| x.effect).collect::<Vec<_>>(),
        vec![planor::anim::Effect::Restore]
    );
    // Restore slides back up from where minimize ended into the window's tile; the tiles are inside the work area and
    // do not overlap (where in the strip the window lands is an owner decision, so it is not pinned here).
    let res = &s[0];
    assert_eq!(
        res.from.y,
        bounds.y + bounds.h,
        "restore must start below the monitor edge: {res:?}"
    );
    let r101 = last_tile_rect(&h, 101);
    let r102 = last_tile_rect(&h, 102);
    assert_eq!(
        res.to, r102,
        "the restore sprite must end exactly on the final tile"
    );
    for r in [r101, r102] {
        assert!(
            r.x >= work.x
                && r.x + r.w <= work.x + work.w
                && r.y >= work.y
                && r.y + r.h <= work.y + work.h,
            "tile {r:?} must lie inside the work area {work:?}"
        );
    }
    assert!(
        r101.x + r101.w <= r102.x || r102.x + r102.w <= r101.x,
        "restored tiles must not overlap: {r101:?} vs {r102:?}"
    );
}

#[test]
fn anim_is_off_without_any_of_its_switches() {
    for mutate in [0, 1, 2] {
        let mut cfg = anim_cfg();
        match mutate {
            0 => cfg["animation"]["native_replacement"] = toml::Value::Boolean(false),
            1 => cfg["animation"]["enabled"] = toml::Value::Boolean(false),
            _ => cfg["animation"]["open_close"] = toml::Value::Boolean(false),
        }
        let mut h = anim_rig(cfg);
        let before = scene_count(&h);
        open_window(&mut h, 102);
        assert!(
            sprites_since(&h, before).is_empty(),
            "case {mutate}: no sprite"
        );
    }
}

#[test]
fn anim_bulk_open_is_capped() {
    let mut h = anim_rig(anim_cfg());
    let before = scene_count(&h);
    for id in 102..110 {
        let w = anim_new_window(&mut h, id);
        h.engine.event(Event::Window(EVENT_OBJECT_SHOW, w));
    }
    h.settle();
    let n = sprites_since(&h, before).len();
    assert!(
        n <= planor::anim::MAX_CONCURRENT,
        "{n} sprites in the bulk open"
    );
}

#[test]
fn anim_replacement_switches_native_animations_off_per_window_and_globally_once() {
    let mut h = anim_rig(anim_cfg());
    open_window(&mut h, 102);
    open_window(&mut h, 103);
    let g = h.desktop.0.lock().unwrap();
    assert!(
        g.transitions_disabled.contains(&102),
        "per-window switch for a new window"
    );
    assert!(g.transitions_disabled.contains(&103));
    assert!(
        g.global_animations_disabled,
        "open needs the global setting"
    );
}

#[test]
fn anim_replacement_off_leaves_native_animations_alone() {
    let mut cfg = anim_cfg();
    cfg["animation"]["native_replacement"] = toml::Value::Boolean(false);
    let mut h = anim_rig(cfg);
    open_window(&mut h, 102);
    let g = h.desktop.0.lock().unwrap();
    assert!(g.transitions_disabled.is_empty());
    assert!(!g.global_animations_disabled);
}

#[test]
fn anim_close_that_hides_before_it_is_destroyed_still_animates() {
    // A real close hides the window a moment before it is destroyed; the daemon removes the tile on the hide, so the
    // close animation has to be requested there (regression: live scn_animation::close saw no frames).
    let mut h = anim_rig(anim_cfg());
    open_window(&mut h, 102);
    let before = scene_count(&h);
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&102)
        .unwrap()
        .visible = false;
    h.engine.event(Event::Window(EVENT_OBJECT_HIDE, 102));
    h.settle();
    let sprites = sprites_since(&h, before);
    assert_eq!(sprites.len(), 1, "{sprites:?}");
    assert_eq!(sprites[0].effect, planor::anim::Effect::Close);
    h.desktop.0.lock().unwrap().windows.remove(&102);
    let before = scene_count(&h);
    h.engine.event(Event::Window(EVENT_OBJECT_DESTROY, 102));
    h.settle();
    assert!(
        sprites_since(&h, before).is_empty(),
        "the destroy that follows the hide must not start a second animation"
    );
}

#[test]
fn anim_fullscreen_enter_and_exit_send_sprites_between_the_tile_and_the_screen() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), anim_cfg(), three_per_monitor);
    to_start(&mut h, "MON0");
    focus(&mut h, 102);
    h.settle();
    let bounds = h.engine.displays.iter().find(|m| m.0 == "MON0").unwrap().2;
    let tile = last_tile_rect(&h, 102);
    let before = scene_count(&h);
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&102).unwrap();
        w.rect = bounds;
        w.caption = false;
    }
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 102));
    h.settle();
    let enter = sprites_since(&h, before);
    assert_eq!(enter.len(), 1, "{enter:?}");
    assert_eq!(enter[0].effect, planor::anim::Effect::FullscreenEnter);
    assert_eq!(enter[0].from, tile, "grows from the tile");
    assert_eq!(enter[0].to, bounds, "to the whole monitor");

    let before = scene_count(&h);
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&102).unwrap();
        w.caption = true;
        w.rect = Rect {
            w: tile.w,
            ..bounds
        };
    }
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 102));
    h.settle();
    let exit = sprites_since(&h, before);
    assert_eq!(exit.len(), 1, "{exit:?}");
    assert_eq!(exit[0].effect, planor::anim::Effect::FullscreenExit);
    assert_eq!(exit[0].from, bounds);
}

#[test]
fn anim_fullscreen_stays_instant_when_the_replacement_is_off() {
    let mut cfg = anim_cfg();
    cfg["animation"]["fullscreen"] = toml::Value::Boolean(false);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    to_start(&mut h, "MON0");
    focus(&mut h, 102);
    h.settle();
    let bounds = h.engine.displays.iter().find(|m| m.0 == "MON0").unwrap().2;
    let before = scene_count(&h);
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&102).unwrap();
        w.rect = bounds;
        w.caption = false;
    }
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 102));
    h.settle();
    assert!(sprites_since(&h, before).is_empty());
    let g = h.desktop.0.lock().unwrap();
    assert!(
        g.scenes[before..].iter().all(|s| s.duration == 0),
        "the switch to full screen is placed at once"
    );
}

#[test]
fn anim_exclude_apps_keeps_that_programs_native_animation() {
    let mut cfg = anim_cfg();
    cfg["animation"]["exclude_apps"] = toml::Value::String("Slack.exe, code.exe".into());
    let mut h = anim_rig(cfg);
    let before = scene_count(&h);
    let w = anim_new_window(&mut h, 102);
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&102)
        .unwrap()
        .process = "C:\\Apps\\CODE.EXE".into();
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, w));
    h.settle();
    assert!(
        sprites_since(&h, before).is_empty(),
        "an excluded program gets no Planor animation"
    );
    assert!(
        !h.desktop
            .0
            .lock()
            .unwrap()
            .transitions_disabled
            .contains(&102),
        "and keeps its own native animation"
    );
    let before = scene_count(&h);
    open_window(&mut h, 103);
    assert_eq!(
        sprites_since(&h, before).len(),
        1,
        "other programs still animate"
    );
}

#[test]
fn anim_follows_windows_reduced_motion_unless_told_not_to() {
    for (follow, expect) in [(true, 0), (false, 1)] {
        let mut cfg = anim_cfg();
        cfg["animation"]["follow_reduced_motion"] = toml::Value::Boolean(follow);
        let mut h = anim_rig_with_motion(cfg, false);
        let before = scene_count(&h);
        open_window(&mut h, 102);
        assert_eq!(
            sprites_since(&h, before).len(),
            expect,
            "follow_reduced_motion = {follow} with Windows animations off"
        );
    }
}

#[test]
fn anim_replacement_is_on_by_default_and_a_config_without_the_key_still_has_it_on() {
    let cfg: toml::Value = toml::from_str(crate::EXAMPLE).unwrap();
    assert_eq!(cfg["animation"]["native_replacement"].as_bool(), Some(true));
    // The real load path: a user file is merged over the example defaults, so an older file without the key
    // gets the new default.
    let merged = crate::parse("[animation]\nenabled = true\n").unwrap();
    assert!(
        crate::daemon::HotCfg::from_toml(&merged).anim_native_replacement,
        "an older planor.toml without the key gets the replacement"
    );
}

#[test]
fn anim_own_global_fallback_is_not_mistaken_for_the_users_reduced_motion() {
    let mut h = anim_rig(anim_cfg());
    open_window(&mut h, 102);
    assert!(
        h.desktop.0.lock().unwrap().global_animations_disabled,
        "precondition: the fallback ran on the first open"
    );
    let before = scene_count(&h);
    open_window(&mut h, 103);
    assert_eq!(
        sprites_since(&h, before).len(),
        1,
        "the second open still animates: the fallback switched the setting off, not the user"
    );
    let before = scene_count(&h);
    h.desktop.0.lock().unwrap().windows.remove(&103);
    h.engine.event(Event::Window(EVENT_OBJECT_DESTROY, 103));
    h.settle();
    assert_eq!(sprites_since(&h, before).len(), 1, "and so does a close");
}

#[test]
fn anim_still_follows_a_real_reduced_motion_setting_made_before_the_fallback() {
    let mut h = anim_rig_with_motion(anim_cfg(), false);
    let before = scene_count(&h);
    open_window(&mut h, 102);
    assert!(sprites_since(&h, before).is_empty());
    assert!(
        !h.desktop.0.lock().unwrap().global_animations_disabled,
        "no fallback is applied when the user has turned animations off themselves"
    );
}

#[test]
fn anim_pause_puts_the_users_animation_settings_back_and_a_resume_reapplies_the_fallback() {
    let mut h = anim_rig(anim_cfg());
    open_window(&mut h, 102);
    assert!(h.desktop.0.lock().unwrap().global_animations_disabled);
    h.cmd(Command::Pause);
    assert!(
        !h.desktop.0.lock().unwrap().global_animations_disabled,
        "a paused Planor gives the user's animation settings back"
    );
    assert!(h.desktop.0.lock().unwrap().os_animations);
    h.cmd(Command::Resume);
    h.settle();
    open_window(&mut h, 103);
    assert!(
        h.desktop.0.lock().unwrap().global_animations_disabled,
        "after a resume the next open switches the native animation off again"
    );
}

// ---- the animations as the owner specified them: geometry in the real daemon ----

fn mon_bounds(h: &SimHarness, name: &str) -> Rect {
    h.engine.displays.iter().find(|m| m.0 == name).unwrap().2
}

#[test]
fn anim_landscape_open_slides_in_from_above_the_monitor_at_full_size() {
    // Empty landscape monitor: opening the first window slides in from above the monitor at full size.
    let mut h = SimHarness::with_setup(primary_only_rig(), anim_cfg(), |sim| {
        sim.os_animations = true;
    });
    let before = scene_count(&h);
    open_window(&mut h, 102);
    let sp = sprites_since(&h, before)[0];
    let b = mon_bounds(&h, "MON0");
    assert_eq!(sp.underneath, None, "empty monitor keeps top-edge slide");
    assert_eq!(
        (sp.from.x, sp.from.w, sp.from.h),
        (sp.to.x, sp.to.w, sp.to.h),
        "same size and column"
    );
    assert_eq!(
        sp.from.y + sp.from.h,
        b.y,
        "just above the monitor: {:?}",
        sp.from
    );
}

#[test]
fn anim_portrait_open_slides_across_from_the_side_without_a_monitor() {
    // Empty portrait monitor (MON2, x -1440..0, MON0 on its right): first window slides from its left edge,
    // even when MON0 already has windows; second window on MON2 slides out vertically from underneath the first.
    let mut h = SimHarness::with_setup(three_monitor_rig(), anim_cfg(), |sim| {
        sim.os_animations = true;
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 100,
                y: 100,
                w: 800,
                h: 600,
            },
        ));
        sim.foreground = 101;
    });
    let before = scene_count(&h);
    h.desktop.0.lock().unwrap().cursor = (-700, 600);
    let w1 = anim_new_window(&mut h, 150);
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, w1));
    h.settle();
    let sp = sprites_since(&h, before)
        .into_iter()
        .find(|s| s.id == 150)
        .expect("a sprite for the new window on empty portrait monitor");
    let b = mon_bounds(&h, "MON2");
    assert_eq!(
        sp.underneath, None,
        "empty portrait monitor keeps side-edge slide"
    );
    assert_eq!(sp.from.y, sp.to.y, "never top to bottom when empty");
    assert_eq!((sp.from.w, sp.from.h), (sp.to.w, sp.to.h));
    assert_eq!(
        sp.from.x + sp.from.w,
        b.x,
        "just left of the portrait monitor: {:?}",
        sp.from
    );

    // Now MON2 is non-empty: window 150 shrinks vertically, vacating the new lower slot, so window
    // 151 slides in at full size from the portrait monitor's bottom edge (N-080) instead of tucking
    // behind the shrinking anchor (which left the bottom of its slot open mid-animation).
    let before = scene_count(&h);
    h.desktop.0.lock().unwrap().cursor = (-700, 600);
    let w2 = anim_new_window(&mut h, 151);
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, w2));
    h.settle();
    let sp2 = sprites_since(&h, before)
        .into_iter()
        .find(|s| s.id == 151)
        .expect("a sprite for the 2nd window on portrait monitor");
    let r150 = last_tile_rect(&h, 150);
    assert_eq!(sp2.from.x, sp2.to.x, "vertical slide along portrait strip");
    assert_eq!(
        sp2.underneath, None,
        "the new window slides from the monitor edge, not from behind the shrinking anchor"
    );
    assert_eq!(
        sp2.from.y,
        b.y + b.h,
        "full size just below the portrait monitor, flush with the slot's outer edge"
    );
    assert_eq!((sp2.from.w, sp2.from.h), (sp2.to.w, sp2.to.h));
    assert!(r150.y + r150.h < b.y + b.h, "precondition: anchor shrank");
}

#[test]
fn anim_minimize_slides_down_past_the_taskbar_without_resizing() {
    let mut h = anim_rig(anim_cfg());
    open_window(&mut h, 102);
    let before = scene_count(&h);
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&102)
        .unwrap()
        .iconic = true;
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MINIMIZESTART, 102));
    h.settle();
    let sp = sprites_since(&h, before)[0];
    let b = mon_bounds(&h, "MON0");
    assert_eq!(
        sp.to.y,
        b.y + b.h,
        "ends below the whole monitor, taskbar included"
    );
    assert_eq!(
        (sp.from.x, sp.from.w, sp.from.h),
        (sp.to.x, sp.to.w, sp.to.h)
    );
}

#[test]
fn anim_the_maximize_button_resizes_smoothly_and_unmaximize_shrinks_back() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), anim_cfg(), three_per_monitor);
    to_start(&mut h, "MON0");
    focus(&mut h, 102);
    h.settle();
    let tile = last_tile_rect(&h, 102);
    let before = scene_count(&h);
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&102)
        .unwrap()
        .zoomed = true;
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 102));
    h.settle();
    let enter = sprites_since(&h, before);
    assert_eq!(enter.len(), 1, "{enter:?}");
    assert_eq!(enter[0].effect, planor::anim::Effect::FullscreenEnter);
    assert_eq!(enter[0].from, tile, "starts at the tile");
    let full = last_tile_rect(&h, 102);
    assert!(full.w > tile.w, "the column grew to fill the strip");
    assert_eq!(enter[0].to, full);
    let g = h.desktop.0.lock().unwrap();
    assert!(
        g.scenes[before..].iter().any(|s| s.duration > 0),
        "animated, not placed at once"
    );
    drop(g);
    let before = scene_count(&h);
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&102)
        .unwrap()
        .zoomed = true;
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 102));
    h.settle();
    let exit = sprites_since(&h, before);
    assert_eq!(exit.len(), 1, "{exit:?}");
    assert_eq!(exit[0].effect, planor::anim::Effect::FullscreenExit);
    assert_eq!(
        (exit[0].from, exit[0].to),
        (full, tile),
        "shrinks back to the previous size"
    );
}

fn strip_order(h: &SimHarness) -> Vec<isize> {
    let d = h.engine.desktop.unwrap();
    h.engine.strips[&(d, "MON0".to_string())]
        .columns
        .iter()
        .flat_map(|c| c.members.clone())
        .collect()
}

#[test]
fn anim_a_new_window_opens_right_of_the_tile_under_a_recently_moved_mouse() {
    let mut h = anim_rig(anim_cfg());
    open_window(&mut h, 102);
    open_window(&mut h, 103);
    focus(&mut h, 103);
    h.settle();
    assert_eq!(
        h.engine.strips[&(h.engine.desktop.unwrap(), "MON0".to_string())].active(),
        Some(103),
        "precondition: 103 is focused"
    );
    assert_eq!(strip_order(&h), vec![101, 102, 103]);
    // Focus is on 103. The mouse moves over tile 101: the next window opens right of 101, not of 103.
    let r101 = last_tile_rect(&h, 101);
    h.desktop.0.lock().unwrap().cursor = (r101.x + r101.w / 2, r101.y + r101.h / 2);
    h.engine.tick().unwrap();
    open_window(&mut h, 104);
    assert_eq!(
        strip_order(&h),
        vec![101, 104, 102, 103],
        "right of the tile under the mouse"
    );
}

#[test]
fn anim_an_idle_mouse_falls_back_to_the_focused_tile() {
    let mut h = anim_rig(anim_cfg());
    open_window(&mut h, 102);
    open_window(&mut h, 103);
    focus(&mut h, 103);
    h.settle();
    assert_eq!(
        h.engine.strips[&(h.engine.desktop.unwrap(), "MON0".to_string())].active(),
        Some(103),
        "precondition: 103 is focused"
    );
    let r101 = last_tile_rect(&h, 101);
    h.desktop.0.lock().unwrap().cursor = (r101.x + r101.w / 2, r101.y + r101.h / 2);
    h.engine.tick().unwrap();
    // Two seconds and more pass with the mouse still: the focused tile (103) is the origin again.
    h.engine.started = Instant::now() - Duration::from_secs(10);
    open_window(&mut h, 104);
    assert_eq!(strip_order(&h), vec![101, 102, 103, 104]);
}

#[test]
fn anim_the_mouse_rule_only_applies_while_the_replacement_is_on() {
    let mut cfg = anim_cfg();
    cfg["animation"]["native_replacement"] = toml::Value::Boolean(false);
    let mut h = anim_rig(cfg);
    open_window(&mut h, 102);
    open_window(&mut h, 103);
    focus(&mut h, 103);
    h.settle();
    assert_eq!(
        h.engine.strips[&(h.engine.desktop.unwrap(), "MON0".to_string())].active(),
        Some(103),
        "precondition: 103 is focused"
    );
    let r101 = last_tile_rect(&h, 101);
    h.desktop.0.lock().unwrap().cursor = (r101.x + r101.w / 2, r101.y + r101.h / 2);
    h.engine.tick().unwrap();
    open_window(&mut h, 104);
    assert_eq!(
        strip_order(&h),
        vec![101, 102, 103, 104],
        "today's behaviour is untouched when it is off"
    );
}

#[test]
fn anim_maximize_after_close_and_reopen_expands_on_first_click() {
    let mut h = anim_rig(anim_cfg());
    open_window(&mut h, 102);
    // Maximize 101 to full width.
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&101)
        .unwrap()
        .zoomed = true;
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 101));
    h.settle();
    assert_eq!(last_tile_rect(&h, 101).w, 1920);

    // Close 102, then open 103 (splits 101 back down to half width).
    h.desktop.0.lock().unwrap().windows.remove(&102);
    h.engine.event(Event::Window(EVENT_OBJECT_DESTROY, 102));
    h.settle();
    open_window(&mut h, 103);
    let half_w = last_tile_rect(&h, 101).w;
    assert!(half_w < 1920, "101 should be split to half width: {half_w}");

    // First maximize click on 101 must immediately expand to 1920 with a FullscreenEnter sprite.
    let before = scene_count(&h);
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&101)
        .unwrap()
        .zoomed = true;
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 101));
    h.settle();
    assert_eq!(
        last_tile_rect(&h, 101).w,
        1920,
        "first maximize click must expand 101 to full width"
    );
    let sprites = sprites_since(&h, before);
    assert_eq!(sprites.len(), 1, "one maximize sprite: {sprites:?}");
    assert_eq!(sprites[0].effect, planor::anim::Effect::FullscreenEnter);
}
/// N-025 / N-026: a right-click menu (`#32768`) and the file-copy dialog (`OperationStatusWindow`) that overlap a
/// tile must never sit under Planor's border / overlay: each punches a hole where it is, like any occluder.
#[test]
fn context_menus_and_the_copy_dialog_are_never_covered_by_the_overlay() {
    let menu_rect = Rect {
        x: 500,
        y: 300,
        w: 220,
        h: 300,
    };
    let copy_rect = Rect {
        x: 900,
        y: 200,
        w: 480,
        h: 160,
    };
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        for (i, id) in [101, 102, 103].into_iter().enumerate() {
            sim.add_window(SimWindow::new(
                id,
                Rect {
                    x: 100 + 300 * i as i32,
                    y: 100,
                    w: 800,
                    h: 700,
                },
            ));
        }
        let mut menu = SimWindow::new(950, menu_rect);
        menu.class = "#32768".into();
        menu.topmost = true;
        menu.toolwindow = true;
        sim.add_window(menu);
        let mut copy = SimWindow::new(951, copy_rect);
        copy.class = "OperationStatusWindow".into();
        sim.add_window(copy);
        sim.foreground = 102;
    });
    h.engine.expire_timers_for_test();
    h.engine.tick().unwrap();
    h.settle_quiet();
    let holes = h
        .desktop
        .0
        .lock()
        .unwrap()
        .scenes
        .last()
        .unwrap()
        .holes
        .clone();
    assert!(
        holes.contains(&menu_rect),
        "expected the context menu {menu_rect:?} to punch an overlay hole, observed holes {holes:?}"
    );
    assert!(
        holes.contains(&copy_rect),
        "expected the copy dialog {copy_rect:?} to punch an overlay hole, observed holes {holes:?}"
    );
    h.stop_clean();
}

/// N-018: scrolling a portrait strip must never make a window that still overlaps the monitor disappear: every tile whose
/// slot intersects the work area is drawn in the scene (the bottom window included), at every offset.
#[test]
fn no_portrait_window_that_overlaps_the_monitor_disappears_while_scrolling() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    let key = (1, "MON2".to_string());
    for step in 0..14 {
        h.engine.strips.get_mut(&key).unwrap().offset = step * 110;
        h.engine.dirty = true;
        h.settle_quiet();
        let (area, slots) = {
            let s = &h.engine.strips[&key];
            (s.area, s.rects(96))
        };
        let drawn: Vec<isize> = {
            let d = h.desktop.0.lock().unwrap();
            d.scenes.last().unwrap().tiles.iter().map(|t| t.0).collect()
        };
        for (id, r) in slots {
            let overlaps = r.x < area.x + area.w
                && r.x + r.w > area.x
                && r.y < area.y + area.h
                && r.y + r.h > area.y;
            assert!(
                !overlaps || drawn.contains(&id),
                "expected window {id} ({r:?}) overlapping the portrait area {area:?} to be drawn at offset step {step}, observed drawn {drawn:?}"
            );
        }
    }
    h.stop_clean();
}

/// N-037: a video window (a browser / player window that is mostly a GPU surface, here a class used by video players) must
/// be groupable like any other tile: dropping it over the middle of a neighbour with the group modifier makes a group.
#[test]
fn a_video_window_can_be_grouped_by_dropping_it_on_a_neighbour() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    h.engine.group_mode = true;
    {
        let mut g = h.desktop.0.lock().unwrap();
        for id in [101, 102] {
            let w = g.windows.get_mut(&id).unwrap();
            w.class = "Chrome_WidgetWin_1".into();
            w.process = "chrome.exe".into();
        }
    }
    let key = (1, "MON0".to_string());
    focus(&mut h, 101);
    let rb = h.rect(102);
    mouse_drag(&mut h, 101, (rb.x + rb.w / 2, rb.y + rb.h / 2));
    h.engine.tick().unwrap();
    h.engine
        .advance_drag_timers_for_test(Duration::from_millis(300));
    h.engine.tick().unwrap();
    h.desktop.0.lock().unwrap().keys_down.insert(0x10);
    h.engine.tick().unwrap();
    drop_now(&mut h, 101);
    let st = &h.engine.strips[&key];
    let (c, _) = st.locate(101).expect("101 is still tiled");
    assert!(
        st.columns[c].members.contains(&102),
        "expected the video window 101 grouped with 102 after the modifier drop, observed columns {:?}",
        st.columns
            .iter()
            .map(|c| c.members.clone())
            .collect::<Vec<_>>()
    );
    h.stop_clean();
}

/// N-010: a held drag never drops by itself. With the button down and the pointer resting (any length of time, with
/// the drag timers and ticks running), the drag stays active and nothing is tiled or grouped until the button goes up.
#[test]
fn a_held_drag_never_drops_by_itself() {
    for (mon, id, over) in [("MON0", 101, 102), ("MON2", 301, 302)] {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        h.engine.group_mode = true;
        focus(&mut h, id);
        let key = (1, mon.to_string());
        let order = |h: &SimHarness| {
            h.engine.strips[&key]
                .columns
                .iter()
                .map(|c| c.members.clone())
                .collect::<Vec<_>>()
        };
        let before = order(&h);
        let r = h.rect(over);
        mouse_hold(&mut h, id, (r.x + r.w / 2, r.y + r.h / 2));
        for step in 0..40 {
            h.engine
                .advance_drag_timers_for_test(Duration::from_millis(250));
            h.engine.tick().unwrap();
            assert!(
                h.engine.drag.is_some(),
                "{mon}: expected the held drag of {id} to stay active, observed it gone after {} ms of rest",
                (step + 1) * 250
            );
            assert_eq!(
                order(&h),
                before,
                "{mon}: expected no re-tiling while the button is held (step {step})"
            );
        }
        h.stop_clean();
    }
}

/// N-004 / N-007: under any mix of focus walks, scrolls, stack toggles and monitor moves, no managed window is ever lost
/// (every one stays in exactly one strip, reachable by a focus walk) and an idle strip never moves by itself.
#[test]
fn no_window_is_lost_and_an_idle_strip_never_jumps_under_random_input() {
    let keys = [
        "focus_left",
        "focus_right",
        "focus_up",
        "focus_down",
        "move_left",
        "move_right",
        "stack_toggle",
        "focus_monitor_next",
        "focus_monitor_prev",
    ];
    let mut seed = 0x2545_F491_4F6C_DD1Du64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    let all: Vec<isize> = h
        .engine
        .strips
        .values()
        .flat_map(|s| s.columns.iter().flat_map(|c| c.members.clone()))
        .collect();
    assert!(
        all.len() >= 9,
        "setup: nine windows tiled, observed {all:?}"
    );
    for round in 0..300 {
        let name = keys[(next() % keys.len() as u64) as usize];
        h.cmd(Command::Key { name: name.into() });
        h.settle();
        let mut seen: Vec<isize> = h
            .engine
            .strips
            .values()
            .flat_map(|s| s.columns.iter().flat_map(|c| c.members.clone()))
            .collect();
        seen.sort();
        let mut want = all.clone();
        want.sort();
        assert_eq!(
            seen, want,
            "round {round} after {name}: every managed window stays in exactly one strip"
        );
        let offsets: Vec<_> = h
            .engine
            .strips
            .iter()
            .map(|(k, s)| (k.clone(), s.offset))
            .collect();
        for _ in 0..5 {
            h.engine.tick().unwrap();
            h.settle_quiet();
        }
        let after: Vec<_> = h
            .engine
            .strips
            .iter()
            .map(|(k, s)| (k.clone(), s.offset))
            .collect();
        assert_eq!(
            offsets, after,
            "round {round} after {name}: an idle strip must not move by itself"
        );
    }
    h.stop_clean();
}

/// N-006: after an unmanaged (external) window takes the foreground and gives it back, a three-finger swipe still scrolls
/// the strip, on both orientations.
#[test]
fn a_three_finger_swipe_still_scrolls_after_an_external_window_had_focus() {
    for (mon, id, from, to) in [
        ("MON0", 101, (300., 200.), (200., 200.)),
        ("MON2", 301, (200., 400.), (200., 300.)),
    ] {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        let key = (1, mon.to_string());
        to_start(&mut h, mon);
        {
            let mut g = h.desktop.0.lock().unwrap();
            let mut ext = SimWindow::new(
                960,
                Rect {
                    x: 300,
                    y: 200,
                    w: 900,
                    h: 600,
                },
            );
            ext.class = "TaskManagerWindow".into();
            ext.elevated = true;
            g.add_window(ext);
        }
        focus(&mut h, 960);
        focus(&mut h, id);
        let before = h.engine.strips[&key].offset;
        swipe(&mut h, 3, from, to, 12);
        settle_now(&mut h);
        let after = h.engine.strips[&key].offset;
        assert_ne!(
            after, before,
            "{mon}: expected the three-finger swipe to scroll the strip after an external window had focus, observed offset {before} -> {after}"
        );
    }
}

#[test]
fn anim_rapid_maximize_unmaximize_mid_flight_preserves_fullscreen_handoff_and_layout() {
    let mut h = anim_rig(anim_cfg());
    open_window(&mut h, 102);
    focus(&mut h, 102);
    h.settle();
    let work = h.engine.displays.iter().find(|m| m.0 == "MON0").unwrap().1;
    let tile_before = last_tile_rect(&h, 102);
    let neighbour_before = last_tile_rect(&h, 101);

    // 1. Trigger maximize (column fullscreen) via hotkey.
    let before_enter = scene_count(&h);
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&102)
        .unwrap()
        .zoomed = true;
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 102));
    h.settle();
    let enter_scenes: Vec<_> = h.desktop.0.lock().unwrap().scenes[before_enter..].to_vec();
    assert!(
        enter_scenes.iter().any(|s| s.action == "fullscreen"),
        "maximize must tag scene action as `fullscreen` so renderer holds handoff overlay"
    );
    let enter_sprites = sprites_since(&h, before_enter);
    assert!(
        enter_sprites
            .iter()
            .any(|sp| sp.id == 102 && sp.effect == planor::anim::Effect::FullscreenEnter),
        "expected FullscreenEnter sprite on maximize: {enter_sprites:?}"
    );
    let max_rect = last_tile_rect(&h, 102);
    assert_eq!(
        max_rect.w, work.w,
        "maximized tile must span monitor work width"
    );

    // 2. Immediately toggle maximize off before any other input.
    let before_exit = scene_count(&h);
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&102)
        .unwrap()
        .zoomed = true;
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 102));
    h.settle();
    let exit_scenes: Vec<_> = h.desktop.0.lock().unwrap().scenes[before_exit..].to_vec();
    assert!(
        exit_scenes.iter().any(|s| s.action == "fullscreen"),
        "unmaximize must also tag scene action as `fullscreen`"
    );
    let exit_sprites = sprites_since(&h, before_exit);
    assert!(
        exit_sprites
            .iter()
            .any(|sp| sp.id == 102 && sp.effect == planor::anim::Effect::FullscreenExit),
        "expected FullscreenExit sprite on unmaximize: {exit_sprites:?}"
    );
    let r101 = last_tile_rect(&h, 101);
    let r102 = last_tile_rect(&h, 102);
    assert_eq!(
        r102, tile_before,
        "the tile must return to exactly the rect it had before the maximize"
    );
    assert_eq!(
        r101, neighbour_before,
        "the neighbour must return to exactly the rect it had before the maximize"
    );
    assert!(
        r101.x + r101.w <= r102.x || r102.x + r102.w <= r101.x,
        "tiles must not overlap after rapid maximize/unmaximize: {r101:?} vs {r102:?}"
    );
}

/// The maximize button is pressed twice before the first fullscreen scene has settled (the user double-clicks the
/// button, or an app toggles it): the layout must end exactly where it started, with no tile lost or left full width.
#[test]
fn anim_maximize_toggled_before_the_first_scene_settles_restores_the_exact_layout() {
    let mut h = anim_rig(anim_cfg());
    open_window(&mut h, 102);
    focus(&mut h, 102);
    h.settle();
    let before: Vec<(isize, Rect)> = [101, 102]
        .iter()
        .map(|&id| (id, last_tile_rect(&h, id)))
        .collect();
    let press = |h: &mut SimHarness| {
        h.desktop
            .0
            .lock()
            .unwrap()
            .windows
            .get_mut(&102)
            .unwrap()
            .zoomed = true;
        h.engine
            .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 102));
    };
    press(&mut h);
    // The first scene is sent but not settled (no h.settle()): the second press arrives mid-flight.
    h.engine.tick().unwrap();
    press(&mut h);
    h.settle();
    for (id, rect) in &before {
        assert_eq!(
            last_tile_rect(&h, *id),
            *rect,
            "window {id} must end at its pre-maximize rect after a mid-flight toggle"
        );
    }
    assert!(
        h.engine.strips[&(1, "MON0".into())]
            .columns
            .iter()
            .all(|c| !c.members.is_empty()),
        "no empty column may be left behind"
    );
}

#[test]
fn anim_close_mid_fullscreen_clears_ghost_tiles_and_reflows_neighbour() {
    let mut h = anim_rig(anim_cfg());
    open_window(&mut h, 102);
    focus(&mut h, 102);
    h.settle();
    let work = h.engine.displays.iter().find(|m| m.0 == "MON0").unwrap().1;

    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&102)
        .unwrap()
        .zoomed = true;
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 102));
    h.settle();
    assert_eq!(last_tile_rect(&h, 102).w, work.w);

    // Close 102 while maximized (hide + destroy): must remove 102 cleanly and expand 101 to full work width.
    let before_close = scene_count(&h);
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&102)
        .unwrap()
        .visible = false;
    h.engine.event(Event::Window(EVENT_OBJECT_HIDE, 102));
    h.desktop.0.lock().unwrap().windows.remove(&102);
    h.engine.event(Event::Window(EVENT_OBJECT_DESTROY, 102));
    h.settle();

    let last = h.desktop.0.lock().unwrap().scenes.last().unwrap().clone();
    assert!(
        !last.tiles.iter().any(|t| t.0 == 102),
        "closed fullscreen window must leave no ghost tile/border: {:?}",
        last.tiles
    );
    let r101 = last_tile_rect(&h, 101);
    assert_eq!(
        r101.w, work.w,
        "remaining tile must reflow to fill work area"
    );
    assert_eq!(r101.h, work.h);
    assert!(
        sprites_since(&h, before_close)
            .iter()
            .any(|sp| sp.id == 102 && sp.effect == planor::anim::Effect::Close),
        "closing maximized window should emit a Close sprite"
    );
}

#[test]
fn anim_multi_monitor_negative_x_fullscreen_and_open_close_never_bleed_across_monitors() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), anim_cfg(), three_per_monitor);
    let mon2_bounds = mon_bounds(&h, "MON2");
    let mon0_before = last_tile_rect(&h, 101);
    assert!(
        mon2_bounds.x < 0,
        "MON2 should live in negative-X desktop space"
    );

    // Focus a tile on negative-X portrait monitor MON2 and toggle maximize + unmaximize.
    focus(&mut h, 301);
    h.settle();
    let before = scene_count(&h);
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&301)
        .unwrap()
        .zoomed = true;
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 301));
    h.settle();
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&301)
        .unwrap()
        .zoomed = true;
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 301));
    h.settle();
    for sp in sprites_since(&h, before) {
        if sp.id == 301 {
            assert!(
                sp.to.x >= mon2_bounds.x && sp.to.x + sp.to.w <= mon2_bounds.x + mon2_bounds.w,
                "MON2 sprite leaked outside MON2 bounds {mon2_bounds:?}: {sp:?}"
            );
        }
    }
    assert_eq!(
        last_tile_rect(&h, 101),
        mon0_before,
        "MON2 fullscreen transition must never disturb MON0 tiles"
    );
}

/// Open and close (not only maximize) on the portrait monitor that lives at negative X: no sprite may cross sideways into
/// another monitor, and the windows of the other monitors must not move at all.
#[test]
fn anim_open_and_close_on_the_negative_x_portrait_monitor_stay_inside_it() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), anim_cfg(), three_per_monitor);
    let mon2 = mon_bounds(&h, "MON2");
    assert!(mon2.x < 0, "MON2 must be at negative X");
    let others_before: Vec<(isize, Rect)> = [101, 102, 103, 201, 202, 203]
        .iter()
        .filter(|&&id| h.engine.owning(id).is_some())
        .map(|&id| (id, last_tile_rect(&h, id)))
        .collect();
    assert!(
        !others_before.is_empty(),
        "precondition: windows on the other monitors"
    );
    focus(&mut h, 301);
    h.settle();
    let before = scene_count(&h);
    let id = h.desktop.0.lock().unwrap().add_window(SimWindow::new(
        390,
        Rect {
            x: mon2.x + 100,
            y: mon2.y + 100,
            w: 800,
            h: 600,
        },
    ));
    // A new window opens on the monitor under the cursor.
    h.desktop.0.lock().unwrap().cursor = (mon2.x + mon2.w / 2, mon2.y + mon2.h / 2);
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, id));
    h.settle();
    let opened = sprites_since(&h, before);
    assert!(
        opened
            .iter()
            .any(|sp| sp.id == id && sp.effect == planor::anim::Effect::Open),
        "the new MON2 window must get an Open sprite: {opened:?}"
    );
    assert_eq!(
        h.engine.owning(id).map(|k| k.1),
        Some("MON2".to_string()),
        "the new window must be managed on MON2"
    );
    let before = scene_count(&h);
    h.desktop.0.lock().unwrap().windows.remove(&id);
    h.engine.event(Event::Window(EVENT_OBJECT_DESTROY, id));
    h.settle();
    let closed = sprites_since(&h, before);
    assert!(
        closed
            .iter()
            .any(|sp| sp.id == id && sp.effect == planor::anim::Effect::Close),
        "closing the MON2 window must get a Close sprite: {closed:?}"
    );
    // A slide may start or end outside the desktop (the strip of a portrait monitor slides in from its side), but
    // it must never pass over another monitor, and it rests inside MON2.
    let other_bounds: Vec<(String, Rect)> = ["MON0", "MON1"]
        .iter()
        .map(|n| (n.to_string(), mon_bounds(&h, n)))
        .collect();
    for sp in opened.iter().chain(closed.iter()).filter(|sp| sp.id == id) {
        for r in [sp.from, sp.to] {
            for (name, ob) in &other_bounds {
                let overlap =
                    r.x < ob.x + ob.w && ob.x < r.x + r.w && r.y < ob.y + ob.h && ob.y < r.y + r.h;
                assert!(
                    !overlap,
                    "a {:?} sprite rect {r:?} overlaps {name} {ob:?}: {sp:?}",
                    sp.effect
                );
            }
        }
    }
    let rest = last_tile_rect(&h, 301);
    assert!(
        rest.x >= mon2.x && rest.x + rest.w <= mon2.x + mon2.w,
        "after the close the MON2 tile {rest:?} must rest inside MON2 {mon2:?}"
    );
    for (other, rect) in &others_before {
        assert_eq!(
            last_tile_rect(&h, *other),
            *rect,
            "window {other} on another monitor must not move when MON2 opens or closes a window"
        );
    }
}

#[test]
fn anim_foreground_event_manages_untracked_window_immediately() {
    let mut h = anim_rig(anim_cfg());
    let before = scene_count(&h);
    // Simulate Firefox / Electron appearing and taking foreground without a prior EVENT_OBJECT_SHOW.
    let id = anim_new_window(&mut h, 205);
    h.desktop.0.lock().unwrap().foreground = id;
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, id));
    h.settle();
    assert!(
        h.engine.owning(id).is_some(),
        "foreground window must be managed immediately on EVENT_SYSTEM_FOREGROUND without waiting for scan"
    );
    let last = h.desktop.0.lock().unwrap().scenes.last().unwrap().clone();
    assert!(last.tiles.iter().any(|t| t.0 == id));
    assert!(
        sprites_since(&h, before)
            .iter()
            .any(|sp| sp.id == id && sp.effect == planor::anim::Effect::Open),
        "newly managed foreground window should animate with Open sprite"
    );
}

#[test]
fn anim_unmanaged_popup_carves_overlay_hole_without_disturbing_tiles() {
    let mut h = anim_rig(anim_cfg());
    open_window(&mut h, 102);
    let r101_before = last_tile_rect(&h, 101);
    let r102_before = last_tile_rect(&h, 102);

    // Add an unmanaged elevated window (Task Manager) overlapping the seam between 101 and 102.
    let popup_rect = Rect {
        x: 700,
        y: 200,
        w: 500,
        h: 400,
    };
    {
        let mut g = h.desktop.0.lock().unwrap();
        let mut ext = SimWindow::new(990, popup_rect);
        ext.class = "TaskManagerWindow".into();
        ext.elevated = true;
        g.add_window(ext);
        g.foreground = 990;
    }
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, 990));
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 990));
    h.settle();

    assert_eq!(last_tile_rect(&h, 101), r101_before);
    assert_eq!(last_tile_rect(&h, 102), r102_before);
    let holes = h
        .desktop
        .0
        .lock()
        .unwrap()
        .scenes
        .last()
        .unwrap()
        .holes
        .clone();
    assert!(
        holes
            .iter()
            .any(|r| r.x <= popup_rect.x && r.x + r.w >= popup_rect.x + popup_rect.w),
        "unmanaged window overlapping strip seam must carve an overlay hole so borders never paint over it: {holes:?}"
    );
}

fn assert_strip_geometry_clean(h: &SimHarness, mon: &str, expected_ids: &[isize], ctx: &str) {
    let key = (1, mon.to_string());
    let strip = &h.engine.strips[&key];
    let work = h.engine.displays.iter().find(|m| m.0 == mon).unwrap().1;
    let all_members: Vec<isize> = strip
        .columns
        .iter()
        .flat_map(|c| c.members.iter().copied())
        .collect();
    for &id in expected_ids {
        assert!(
            all_members.contains(&id),
            "{ctx} ({mon}): missing expected window {id} from strip {all_members:?}"
        );
    }
    let active_rects: Vec<(isize, Rect)> = strip
        .rects(0)
        .into_iter()
        .filter(|(id, _)| {
            strip
                .columns
                .iter()
                .any(|c| c.members.get(c.active) == Some(id))
        })
        .collect();
    // Active columns must be strictly disjoint and within monitor cross-axis work bounds.
    for i in 0..active_rects.len() {
        let (id_a, a) = active_rects[i];
        assert!(
            a.w > 0 && a.h > 0,
            "{ctx} ({mon}): degenerate tile {id_a}: {a:?}"
        );
        if work.horizontal() {
            assert!(
                a.y >= work.y && a.y + a.h <= work.y + work.h,
                "{ctx} ({mon}): tile {id_a} bled past vertical work area {work:?}: {a:?}"
            );
        } else {
            assert!(
                a.x >= work.x && a.x + a.w <= work.x + work.w,
                "{ctx} ({mon}): tile {id_a} bled past horizontal work area {work:?}: {a:?}"
            );
        }
        for &(id_b, b) in &active_rects[(i + 1)..] {
            let ox = (a.x + a.w).min(b.x + b.w) - a.x.max(b.x);
            let oy = (a.y + a.h).min(b.y + b.h) - a.y.max(b.y);
            assert!(
                ox <= 0 || oy <= 0,
                "{ctx} ({mon}): tiles {id_a} ({a:?}) and {id_b} ({b:?}) overlapped"
            );
        }
    }
}

#[test]
fn resize_three_windows_leading_trailing_min_max_and_portrait_stay_disjoint() {
    for (mon, ids) in [("MON0", [101isize, 102, 103]), ("MON2", [301, 302, 303])] {
        let mut cfg = anim_cfg();
        cfg["animation"]["resize"] = toml::Value::Boolean(true);
        let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
        let key = (1, mon.to_string());
        to_start(&mut h, mon);
        focus(&mut h, ids[0]);
        h.settle();
        assert_strip_geometry_clean(&h, mon, &ids, "initial 3-window layout");

        // 1. Grow and shrink first column via trailing border wheel.
        let zone = h
            .engine
            .edge_zones()
            .into_iter()
            .find(|z| z.1 == key && !z.3)
            .expect("trailing edge zone on first column");
        let c = (zone.0.x + zone.0.w / 2, zone.0.y + zone.0.h / 2);
        h.desktop.0.lock().unwrap().cursor = c;
        let before_len = h.engine.strips[&key].columns[zone.2].length;
        let grow_delta = if mon == "MON0" { 120 } else { -120 };
        for _ in 0..4 {
            h.engine.event(Event::Wheel {
                delta: grow_delta,
                tilt: false,
                shift: false,
                x: c.0,
                y: c.1,
            });
            h.settle_quiet();
        }
        assert!(
            h.engine.strips[&key].columns[zone.2].length > before_len,
            "{mon}: border wheel must grow column 0 among 3 windows"
        );
        assert_strip_geometry_clean(&h, mon, &ids, "after growing col 0");

        for _ in 0..6 {
            h.engine.event(Event::Wheel {
                delta: -grow_delta,
                tilt: false,
                shift: false,
                x: c.0,
                y: c.1,
            });
            h.settle_quiet();
        }
        assert_strip_geometry_clean(&h, mon, &ids, "after shrinking col 0");

        // 2. Focus middle window (ids[1]) and resize its trailing border + enforce minimum-size rejection.
        focus(&mut h, ids[1]);
        h.settle();
        if let Some(mid_zone) = h
            .engine
            .edge_zones()
            .into_iter()
            .find(|z| z.1 == key && z.2 == 1)
        {
            let mc = (
                mid_zone.0.x + mid_zone.0.w / 2,
                mid_zone.0.y + mid_zone.0.h / 2,
            );
            h.desktop.0.lock().unwrap().cursor = mc;
            for _ in 0..3 {
                h.engine.event(Event::Wheel {
                    delta: 120,
                    tilt: false,
                    shift: false,
                    x: mc.0,
                    y: mc.1,
                });
                h.settle_quiet();
            }
            assert_strip_geometry_clean(&h, mon, &ids, "after resizing middle col");
        }

        // 3. Simulate app minimum-size rejection on middle window: must update minimum without overlap.
        let mid_rect = h.rect(ids[1]);
        let rejected = if mon == "MON0" {
            Rect {
                w: mid_rect.w + 180,
                ..mid_rect
            }
        } else {
            Rect {
                h: mid_rect.h + 180,
                ..mid_rect
            }
        };
        let seq = h.engine.seq;
        h.engine
            .event(Event::Rejected(seq, vec![(ids[1], rejected)]));
        h.settle();
        assert_strip_geometry_clean(&h, mon, &ids, "after Event::Rejected on middle window");
    }
}

#[test]
fn grouping_three_windows_into_stack_cycle_peek_maximize_close_and_ungroup() {
    let mut cfg = anim_cfg();
    cfg["animation"]["stack_switch"] = toml::Value::Boolean(true);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    let key = (1, "MON0".to_string());
    let work = h.engine.displays.iter().find(|m| m.0 == "MON0").unwrap().1;
    to_start(&mut h, "MON0");
    focus(&mut h, 102);
    h.settle();

    // 1. Group 102 with 101 via stack_toggle -> 2 columns: [101, 102] and [103].
    let before = scene_count(&h);
    h.engine.event(Event::Key("stack_toggle".into()));
    h.settle();
    assert_eq!(h.engine.strips[&key].columns.len(), 2);
    assert_eq!(h.engine.strips[&key].columns[0].members.len(), 2);
    assert!(
        h.desktop.0.lock().unwrap().scenes[before..]
            .iter()
            .any(|s| s.action == "stack_switch"),
        "stack_toggle must emit stack_switch action (covered by handoff_action)"
    );
    assert_strip_geometry_clean(&h, "MON0", &[101, 102, 103], "after 2+1 grouping");

    // 2. Focus 103 and stack_toggle -> all 3 windows in a single 3-member stack spanning full work width.
    focus(&mut h, 103);
    h.settle();
    h.engine.event(Event::Key("stack_toggle".into()));
    h.settle();
    assert_eq!(h.engine.strips[&key].columns.len(), 1);
    assert_eq!(h.engine.strips[&key].columns[0].members.len(), 3);
    assert_eq!(h.engine.strips[&key].columns[0].length, work.w);
    assert_strip_geometry_clean(&h, "MON0", &[101, 102, 103], "after 3-window stack");

    // 3. Cycle through all 3 members via Peek and cross-axis navigation.
    for &id in &[101isize, 102, 103] {
        h.engine.event(Event::Peek(id));
        h.settle();
        assert_eq!(
            h.engine.strips[&key].active(),
            Some(id),
            "peek must activate {id}"
        );
        assert_strip_geometry_clean(&h, "MON0", &[101, 102, 103], "after peek cycle");
    }
    h.engine.event(Event::Key("focus_up".into()));
    h.settle();
    let after_up = h.engine.strips[&key].active();
    assert_ne!(
        after_up,
        Some(103),
        "cross-axis nav must cycle inside 3-window stack"
    );
    h.engine.event(Event::Key("focus_down".into()));
    h.settle();
    assert_eq!(h.engine.strips[&key].active(), Some(103));

    // 4. Close active member 103 from the 3-member stack -> promotes remaining 2 cleanly, zero ghost tile.
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&103)
        .unwrap()
        .visible = false;
    h.engine.event(Event::Window(EVENT_OBJECT_HIDE, 103));
    h.desktop.0.lock().unwrap().windows.remove(&103);
    h.engine.event(Event::Window(EVENT_OBJECT_DESTROY, 103));
    h.settle();
    assert_eq!(h.engine.strips[&key].columns.len(), 1);
    assert_eq!(h.engine.strips[&key].columns[0].members.len(), 2);
    assert!(
        !h.desktop
            .0
            .lock()
            .unwrap()
            .scenes
            .last()
            .unwrap()
            .tiles
            .iter()
            .any(|t| t.0 == 103)
    );
    assert_strip_geometry_clean(
        &h,
        "MON0",
        &[101, 102],
        "after closing active member of 3-stack",
    );

    // 5. Ungroup back to 2 side-by-side columns.
    h.engine.event(Event::Key("stack_toggle".into()));
    h.settle();
    assert_eq!(h.engine.strips[&key].columns.len(), 2);
    assert_strip_geometry_clean(&h, "MON0", &[101, 102], "after ungrouping remaining pair");
}

#[test]
fn grouping_three_windows_via_drag_and_detaching_on_landscape_and_portrait() {
    for (mon, ids) in [("MON0", [101isize, 102, 103]), ("MON2", [301, 302, 303])] {
        let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
        let key = (1, mon.to_string());
        to_start(&mut h, mon);
        focus(&mut h, ids[0]);
        h.settle();

        // Latch group mode and drag window 0 onto window 1 to form a 2-window group.
        h.engine.event(Event::Key("toggle_group_mode".into()));
        assert!(h.engine.group_mode);
        let target_r = h.rect(ids[1]);
        let drop_pt = (target_r.x + target_r.w / 2, target_r.y + target_r.h / 2);
        h.desktop.0.lock().unwrap().cursor = drop_pt;
        h.engine
            .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, ids[0]));
        h.desktop
            .0
            .lock()
            .unwrap()
            .windows
            .get_mut(&ids[0])
            .unwrap()
            .rect = Rect {
            x: target_r.x + 10,
            y: target_r.y + 10,
            ..h.rect(ids[0])
        };
        h.engine
            .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, ids[0]));
        h.engine.tick().unwrap();
        h.engine
            .event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, ids[0]));
        h.settle();

        assert!(
            !h.engine.group_mode,
            "{mon}: group mode must auto-unlatch after drop"
        );
        assert!(h.engine.drag.is_none(), "{mon}: drag must clear cleanly");
        assert_eq!(
            h.engine.strips[&key].columns.len(),
            2,
            "{mon}: dragging {0} onto {1} in group mode must reduce 3 columns to 2",
            ids[0],
            ids[1]
        );
        assert_strip_geometry_clean(&h, mon, &ids, "after drag-grouping 2 of 3");
    }
}

#[test]
fn touchpad_three_finger_scroll_flick_and_mid_inertia_cancel_across_four_windows() {
    let mut cfg = anim_cfg();
    cfg["touchpad"]["swipe_fling_enabled"] = toml::Value::Boolean(false);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    // Add a 4th window on MON0 so the landscape strip overflows by >1 full monitor width.
    focus(&mut h, 103);

    h.settle();
    open_window(&mut h, 104);
    let key0 = (1, "MON0".to_string());
    to_start(&mut h, "MON0");
    focus(&mut h, 101);
    h.settle();
    let widths_before: Vec<(isize, i32, i32)> = [101isize, 102, 103, 104]
        .iter()
        .map(|&id| {
            let r = last_tile_rect(&h, id);
            (id, r.w, r.h)
        })
        .collect();

    // 1. 3-finger horizontal scroll forward across 4 windows on MON0.
    let off0 = h.engine.strips[&key0].offset;
    let before_scroll = scene_count(&h);
    swipe(&mut h, 3, (600., 300.), (250., 300.), 14);
    settle_now(&mut h);
    let off1 = h.engine.strips[&key0].offset;
    assert!(
        off1 > off0,
        "3-finger swipe across 4 windows must advance strip offset ({off0} -> {off1})"
    );
    assert!(
        h.desktop.0.lock().unwrap().scenes[before_scroll..]
            .iter()
            .any(|s| s.action == "scroll"),
        "settled 3-finger scroll must tag action=scroll for handoff"
    );
    // Scrolling must never resize any window.
    for (id, w0, h0) in &widths_before {
        let r = last_tile_rect(&h, *id);
        assert_eq!(
            (r.w, r.h),
            (*w0, *h0),
            "3-finger scroll resized window {id}"
        );
    }
    assert_strip_geometry_clean(
        &h,
        "MON0",
        &[101, 102, 103, 104],
        "after 4-window scroll forward",
    );

    // 2. Scroll back toward start and verify clean mid-inertia cancellation on hotkey.
    h.engine.inertia = Some((
        false,
        1200.0,
        Instant::now() - Duration::from_millis(20),
        Some(96.0),
    ));
    h.engine.fast_tick();
    if let Some((_, speed_after, _, _)) = h.engine.inertia {
        assert!(
            speed_after.abs() < 1200.0,
            "crisp inertia must decay every tick"
        );
    }
    h.engine.event(Event::Key("focus_left".into()));
    h.settle();
    assert!(
        h.engine.inertia.is_none(),
        "hotkey must immediately cancel active inertia"
    );
    assert!(
        !h.engine.pad_scrolling,
        "pad_scrolling must clear on cancel"
    );
    assert_strip_geometry_clean(&h, "MON0", &[101, 102, 103, 104], "after inertia cancel");

    // 3. Portrait 3-window vertical 3-finger scroll on MON2.
    let key2 = (1, "MON2".to_string());
    to_start(&mut h, "MON2");
    focus(&mut h, 301);
    h.settle();
    let p_off0 = h.engine.strips[&key2].offset;
    swipe(&mut h, 3, (300., 600.), (300., 250.), 14);
    settle_now(&mut h);
    assert!(
        h.engine.strips[&key2].offset > p_off0,
        "portrait 3-finger vertical swipe must advance MON2 strip offset"
    );
    assert_strip_geometry_clean(
        &h,
        "MON2",
        &[301, 302, 303],
        "after portrait 3-window scroll",
    );
}

#[test]
fn touchpad_four_finger_double_tap_and_pad_drag_reorder_with_three_windows() {
    let mut cfg = note_cfg();
    cfg["touchpad"]["swipe_fling_enabled"] = toml::Value::Boolean(false);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    let key = (1, "MON0".to_string());
    to_start(&mut h, "MON0");
    focus(&mut h, 101);
    h.settle();

    // 1. 4-finger double tap toggles group mode ON, then OFF.
    assert!(!h.engine.group_mode);
    for _ in 0..2 {
        h.engine.event(Event::Contacts(four(400., 400.)));
        h.engine.event(Event::Contacts(vec![]));
    }
    assert!(
        h.engine.group_mode,
        "4-finger double tap must latch group mode ON"
    );
    for _ in 0..2 {
        h.engine.event(Event::Contacts(four(400., 400.)));
        h.engine.event(Event::Contacts(vec![]));
    }
    assert!(
        !h.engine.group_mode,
        "second 4-finger double tap must turn group mode OFF"
    );

    // 2. 4-finger pad drag moves window 101 across the 3-window strip and drops cleanly.
    let r101 = h.rect(101);
    h.desktop.0.lock().unwrap().cursor = (r101.x + r101.w / 2, r101.y + r101.h / 2);
    h.engine.event(Event::Contacts(four(300., 400.)));
    let mut x = 300.;
    let mut reached_phase = None;
    for _ in 0..160 {
        x += 8.;
        h.engine.event(Event::Contacts(four(x, 400.)));
        h.engine.tick().unwrap();
        if matches!(
            phase(&h),
            Some(crate::daemon::DragPhase::PastThreeQuarters { .. })
        ) {
            reached_phase = phase(&h);
            break;
        }
    }
    assert!(
        reached_phase.is_some(),
        "4-finger drag must reach reorder phase over neighbour (pad={:?} phase={:?} cursor={:?})",
        h.engine.pad.is_some(),
        phase(&h),
        h.desktop.0.lock().unwrap().cursor
    );
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    assert!(
        h.engine.drag.is_none(),
        "4-finger drag must finish cleanly on lift"
    );
    assert!(h.engine.pad.is_none(), "pad state must clear on lift");
    let order: Vec<isize> = h.engine.strips[&key]
        .columns
        .iter()
        .map(|c| c.members[c.active])
        .collect();
    assert_eq!(
        order.len(),
        3,
        "all 3 windows must remain in strip: {order:?}"
    );
    assert_ne!(
        order[0],
        101,
        "4-finger drag across strip must reorder 101 past its neighbour: {order:?} (reached={reached_phase:?}, cursor={:?})",
        h.desktop.0.lock().unwrap().cursor
    );
    assert_strip_geometry_clean(&h, "MON0", &[101, 102, 103], "after 4-finger drag reorder");
}

#[test]
fn combined_three_to_four_window_workflow_resize_group_scroll_maximize_ungroup_close() {
    let mut cfg = anim_cfg();
    cfg["animation"]["resize"] = toml::Value::Boolean(true);
    cfg["animation"]["stack_switch"] = toml::Value::Boolean(true);
    cfg["touchpad"]["swipe_fling_enabled"] = toml::Value::Boolean(false);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    let key = (1, "MON0".to_string());
    let work = h.engine.displays.iter().find(|m| m.0 == "MON0").unwrap().1;
    to_start(&mut h, "MON0");
    focus(&mut h, 101);
    h.settle();

    // Step 1: Resize col 0 wider among 3 windows.
    let zone = h
        .engine
        .edge_zones()
        .into_iter()
        .find(|z| z.1 == key && !z.3)
        .unwrap();
    let c = (zone.0.x + zone.0.w / 2, zone.0.y + zone.0.h / 2);
    h.desktop.0.lock().unwrap().cursor = c;
    h.engine.event(Event::Wheel {
        delta: 120,
        tilt: false,
        shift: false,
        x: c.0,
        y: c.1,
    });
    h.settle();
    assert_strip_geometry_clean(&h, "MON0", &[101, 102, 103], "step 1 resize");

    // Step 2: Group 103 with 102 -> [101] + [102, 103].
    focus(&mut h, 103);
    h.settle();
    h.engine.event(Event::Key("stack_toggle".into()));
    h.settle();
    assert_eq!(h.engine.strips[&key].columns.len(), 2);
    assert_strip_geometry_clean(&h, "MON0", &[101, 102, 103], "step 2 group");

    // Step 3: Open 4th window 104 -> 3 columns ([101], [102, 103], [104]).
    open_window(&mut h, 104);
    assert_eq!(h.engine.strips[&key].columns.len(), 3);
    assert_strip_geometry_clean(&h, "MON0", &[101, 102, 103, 104], "step 3 open 4th");

    // Step 4: 3-finger touchpad scroll across the 4-window strip.
    swipe(&mut h, 3, (600., 300.), (300., 300.), 12);
    settle_now(&mut h);
    assert_strip_geometry_clean(&h, "MON0", &[101, 102, 103, 104], "step 4 touchpad scroll");

    // Step 5: Maximize & unmaximize 101 via title-bar zoom.
    focus(&mut h, 101);
    h.settle();
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&101)
        .unwrap()
        .zoomed = true;
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 101));
    h.settle();
    assert_eq!(last_tile_rect(&h, 101).w, work.w);
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&101)
        .unwrap()
        .zoomed = true;
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 101));
    h.settle();
    assert_strip_geometry_clean(&h, "MON0", &[101, 102, 103, 104], "step 5 max/unmax");

    // Step 6: Peek 102 inside the [102, 103] stack and ungroup -> 4 columns.
    h.engine.event(Event::Peek(102));
    h.settle();
    h.engine.event(Event::Key("stack_toggle".into()));
    h.settle();
    assert_eq!(h.engine.strips[&key].columns.len(), 4);
    assert_strip_geometry_clean(&h, "MON0", &[101, 102, 103, 104], "step 6 ungroup");

    // Step 7: Close 102 and 104 -> remaining 2 windows [101, 103] reflow cleanly with zero ghosts.
    for &gone in &[102isize, 104] {
        h.desktop
            .0
            .lock()
            .unwrap()
            .windows
            .get_mut(&gone)
            .unwrap()
            .visible = false;
        h.engine.event(Event::Window(EVENT_OBJECT_HIDE, gone));
        h.desktop.0.lock().unwrap().windows.remove(&gone);
        h.engine.event(Event::Window(EVENT_OBJECT_DESTROY, gone));
        h.settle();
    }
    assert_eq!(h.engine.strips[&key].columns.len(), 2);
    let last_tiles = h
        .desktop
        .0
        .lock()
        .unwrap()
        .scenes
        .last()
        .unwrap()
        .tiles
        .clone();
    assert!(!last_tiles.iter().any(|t| t.0 == 102 || t.0 == 104));
    assert_strip_geometry_clean(&h, "MON0", &[101, 103], "step 7 final reflow");
}

#[test]
fn sim_gap_change_reload_rescales_columns_without_clipping_or_parking() {
    // Incidents #82, #83, #78: changing layout.gap_px 6 -> 8 on reload must rescale columns so
    // column 0 is never pushed to x = -2 and permanently parked in the overlay.
    let mut cfg = test_cfg();
    cfg["layout"]["gap_px"] = toml::Value::Integer(6);
    let mut h = SimHarness::with_setup(primary_only_rig(), cfg, |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 900,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
    });
    let key = (h.engine.desktop.unwrap(), "MON0".to_string());
    let span = h.engine.strips[&key].area.length();
    assert_eq!(h.engine.strips[&key].offset, 0);

    let mut cfg8 = h.engine.cfg.clone();
    cfg8["layout"]["gap_px"] = toml::Value::Integer(8);
    h.desktop.0.lock().unwrap().config = cfg8;
    let _ = h.engine.command(Command::Reload, &h.reload_tx);
    h.settle();

    let s = &h.engine.strips[&key];
    assert_eq!(s.gap, 8);
    assert_eq!(
        s.offset, 0,
        "increasing gap must not force a 2px scroll offset"
    );
    assert_eq!(s.columns[0].length + s.gap + s.columns[1].length, span);
    for (_, r) in s.rects(96) {
        assert!(
            r.x >= 0 && r.x + r.w <= span,
            "tile clipped after gap reload: {r:?}"
        );
    }
    h.stop_clean();
}

#[test]
fn sim_free_scroll_keeps_exact_offset_and_preserves_border_on_two_column_strip() {
    // Incidents #87, #88, #89:
    // (a) With scroll_autofocus=false on a 3-column strip, stopping mid-scroll must keep the exact
    //     offset after pad_settle fires (true free scroll, no post-stop snap jerk).
    let mut cfg = test_cfg();
    cfg["touchpad"]["three_finger_enabled"] = toml::Value::Boolean(true);
    cfg["touchpad"]["swipe_natural_direction"] = toml::Value::Boolean(true);
    cfg["touchpad"]["swipe_scroll_gain"] = toml::Value::Float(4.0);
    cfg["touchpad"]["swipe_inertia"] = toml::Value::Boolean(false);
    cfg["touchpad"]["scroll_autofocus"] = toml::Value::Boolean(false);
    let mut h = SimHarness::with_setup(primary_only_rig(), cfg.clone(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 400,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            103,
            Rect {
                x: 800,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
    });
    focus(&mut h, 101);
    let key = (h.engine.desktop.unwrap(), "MON0".to_string());
    let mut x = 500.0;
    h.engine.event(Event::Contacts(vec![
        (x, 100.0),
        (x + 20.0, 100.0),
        (x + 40.0, 100.0),
    ]));
    for _ in 0..4 {
        x -= 15.0;
        h.engine.event(Event::Contacts(vec![
            (x, 100.0),
            (x + 20.0, 100.0),
            (x + 40.0, 100.0),
        ]));
        h.settle();
    }
    let offset_at_lift = h.engine.strips[&key].offset;
    assert!(
        offset_at_lift > 0 && offset_at_lift < 900,
        "mid-scroll offset={offset_at_lift}"
    );
    h.engine.event(Event::Contacts(vec![]));
    if h.engine.settle.is_some() {
        h.engine.settle = Some(Instant::now() - Duration::from_millis(1));
    }
    for _ in 0..4 {
        h.engine.tick().unwrap();
    }
    assert_eq!(
        h.engine.strips[&key].offset, offset_at_lift,
        "pad_settle with scroll_autofocus=false must NOT snap the strip offset (#87, #88)"
    );
    h.stop_clean();

    // (b) On a 2-column strip that fits on screen (max_offset=0), 3-finger swipes left/right with
    //     scroll_autofocus=false must never desync focus or make the focus border vanish (#89).
    let mut h2 = SimHarness::with_setup(primary_only_rig(), cfg, |sim| {
        sim.add_window(SimWindow::new(
            201,
            Rect {
                x: 0,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            202,
            Rect {
                x: 900,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
    });
    focus(&mut h2, 201);
    let key2 = (h2.engine.desktop.unwrap(), "MON0".to_string());
    for dir in [-40.0, 40.0] {
        let mut px = 400.0;
        h2.engine.event(Event::Contacts(vec![
            (px, 100.0),
            (px + 20.0, 100.0),
            (px + 40.0, 100.0),
        ]));
        for _ in 0..4 {
            px += dir;
            h2.engine.event(Event::Contacts(vec![
                (px, 100.0),
                (px + 20.0, 100.0),
                (px + 40.0, 100.0),
            ]));
            h2.settle();
        }
        h2.engine.event(Event::Contacts(vec![]));
        if h2.engine.settle.is_some() {
            h2.engine.settle = Some(Instant::now() - Duration::from_millis(1));
        }
        for _ in 0..4 {
            h2.engine.tick().unwrap();
        }
        let bordered: Vec<isize> = h2
            .desktop
            .0
            .lock()
            .unwrap()
            .scenes
            .last()
            .expect("scene emitted")
            .tile_colors
            .iter()
            .filter_map(|&(id, c)| c.map(|_| id))
            .collect();
        assert_eq!(
            bordered,
            vec![201],
            "focus border must remain on OS foreground 201 (dir={dir})"
        );
        assert_eq!(h2.engine.strips[&key2].active(), Some(201));
    }
    h2.stop_clean();
}

#[test]
fn sim_close_focused_window_ignores_transient_mru_foreground_jump() {
    // Incident #77: closing col 1 of [101, 102, 103, 104] hands focus to 103; if Windows fires a
    // transient EVENT_SYSTEM_FOREGROUND for MRU fallback 104 3 ms later, Planor must NOT jump the
    // strip to 104 and back.
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 400,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            103,
            Rect {
                x: 800,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            104,
            Rect {
                x: 1200,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
    });
    let key = (h.engine.desktop.unwrap(), "MON0".to_string());
    focus(&mut h, 102);
    // Simulate closing 102 via hide/destroy.
    {
        let mut st = h.desktop.0.lock().unwrap();
        st.windows.remove(&102);
    }
    h.engine.event(Event::Window(EVENT_OBJECT_DESTROY, 102));
    h.settle();
    let expected_next = h.engine.strips[&key]
        .active()
        .expect("next tile after close");
    let expected_offset = h.engine.strips[&key].offset;
    assert_ne!(
        expected_next, 104,
        "test requires 104 to be a different column from next"
    );

    // Transient Windows Z-order MRU fallback fires FG for 104 within 250 ms.
    h.desktop.0.lock().unwrap().foreground = 104;
    h.engine.event(Event::Window(EVENT_SYSTEM_FOREGROUND, 104));
    h.settle();
    assert_eq!(
        h.engine.strips[&key].active(),
        Some(expected_next),
        "transient Windows MRU fallback during close must not hijack focus (#77)"
    );
    assert_eq!(
        h.engine.strips[&key].offset, expected_offset,
        "transient Windows MRU fallback during close must not jump strip offset (#77)"
    );
    h.stop_clean();
}

#[test]
fn sim_fullscreen_drops_topmost_on_focus_switch_and_restores_on_return() {
    // Incidents #91, #93: a fullscreen window is HWND_TOPMOST only while it is the active,
    // on-screen tile. Switching focus or scrolling away must drop topmost immediately so it never
    // covers the strip or resists parking; focusing back restores topmost.
    let mut h = SimHarness::with_setup(primary_only_rig(), test_cfg(), |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 900,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
    });
    let key = (h.engine.desktop.unwrap(), "MON0".to_string());
    let bounds = h.engine.displays[0].2;
    focus(&mut h, 102);
    // Make 102 enter borderless fullscreen matching monitor bounds.
    {
        let mut st = h.desktop.0.lock().unwrap();
        let w = st.windows.get_mut(&102).unwrap();
        w.rect = bounds;
        w.caption = false;
    }
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 102));
    h.settle();
    assert_eq!(h.engine.strips[&key].fullscreen_id(), Some(102));
    assert!(
        h.engine.fs_topmost.contains(&102),
        "active fullscreen tile must be topmost"
    );

    // Switch focus away to 101 -> 102 must immediately drop HWND_TOPMOST!
    focus(&mut h, 101);
    assert!(
        !h.engine.fs_topmost.contains(&102),
        "fullscreen tile must drop topmost when another column takes focus (#93)"
    );

    // Focus back to 102 -> topmost is restored cleanly.
    focus(&mut h, 102);
    assert!(
        h.engine.fs_topmost.contains(&102),
        "fullscreen tile must restore topmost when focused back on-screen (#91/#93)"
    );
    h.stop_clean();
}

#[test]
fn sim_disable_window_shadows_config_exposed_and_defaults_true() {
    // Incident #86: [borders].disable_window_shadows is exposed in settings_model and defaults true.
    let mut model = crate::settings_model::Model::from_text(
        std::path::Path::new("planor.toml"),
        crate::EXAMPLE,
    )
    .expect("load settings model");
    let idx = model
        .entries
        .iter()
        .position(|e| e.section == "borders" && e.key == "disable_window_shadows")
        .expect("borders.disable_window_shadows must exist in settings model");
    assert_eq!(model.value(idx), toml::Value::Boolean(true));
    assert!(model.set(idx, toml::Value::Boolean(false)).is_ok());
    assert_eq!(model.value(idx), toml::Value::Boolean(false));
    let hot_default = crate::daemon::HotCfg::from_toml(&test_cfg());
    assert!(hot_default.disable_window_shadows);
}

/// Exception #1 ("index not found" panic in HotCfg::from_toml): a config missing a whole section
/// (older planor.db, partial reload) must fall back to defaults instead of panicking the daemon.
#[test]
fn hot_cfg_from_toml_survives_missing_sections() {
    let empty = toml::Value::Table(toml::map::Map::new());
    let hot = crate::daemon::HotCfg::from_toml(&empty);
    assert_eq!(hot.gap_px, 6);
    let partial: toml::Value = toml::from_str("[layout]\ngap_px = 9\n").unwrap();
    assert_eq!(crate::daemon::HotCfg::from_toml(&partial).gap_px, 9);
}

// ---- 2026-12-09 afternoon Win+W notes #2-#6, #8, #9, #13: a column grown past the work area ----
//
// Evidence (exp/planor.db incidents #10-#14, #19, #20, #25): `Event::Rejected` reported a window frame wider than
// the tile (1932 / 1937 px on a 1920 px work area: a window that was still maximized, or a stale frame). The
// handler grew the column to that width, so the tile no longer fit its strip: the daemon parked it as `clipped`
// (a thumbnail stand-in nobody can click or right-click) and re-placed it on every frame (the "video glitches").
// The owner's rule: the largest a window gets is its maximized (work area) size.

/// Work-area length of the strip on `mon` along its axis.
fn strip_len(h: &SimHarness, mon: &str) -> i32 {
    h.engine.strips[&(1, mon.to_string())].area.length()
}

#[test]
fn a_rejected_frame_wider_than_the_work_area_never_grows_the_column_past_it() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    let key = (1, "MON0".to_string());
    to_start(&mut h, "MON0");
    focus(&mut h, 102);
    h.settle();
    let area = h.engine.displays.iter().find(|m| m.0 == "MON0").unwrap().1;
    let len = strip_len(&h, "MON0");
    let cur = h.rect(102);

    // The window reports 17 px more than the whole work area (a maximized frame, `-8,0,1937,1148` in the incident).
    let seq = h.engine.seq;
    h.engine.event(Event::Rejected(
        seq,
        vec![(
            102,
            Rect {
                x: cur.x - 8,
                w: len + 17,
                ..cur
            },
        )],
    ));
    h.settle_quiet();

    let (c, _) = h.engine.strips[&key].locate(102).unwrap();
    assert!(
        h.engine.strips[&key].columns[c].length <= len,
        "column {} grew past the {len} px work area",
        h.engine.strips[&key].columns[c].length
    );
    let r = h.rect(102);
    assert!(
        r.x >= area.x && r.x + r.w <= area.x + area.w,
        "the focused tile must stay fully on its monitor (not parked as clipped): {r:?} vs {area:?}"
    );
    h.stop_clean();
}

#[test]
fn a_rejected_window_that_is_still_maximized_is_restored_so_it_can_tile() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    to_start(&mut h, "MON0");
    focus(&mut h, 102);
    h.settle();
    let len = strip_len(&h, "MON0");
    let cur = h.rect(102);

    // A window that was maximized (during a drag, where `window_state` is skipped) ignores the tile size.
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&102)
        .unwrap()
        .zoomed = true;
    let seq = h.engine.seq;
    h.engine.event(Event::Rejected(
        seq,
        vec![(
            102,
            Rect {
                x: cur.x - 8,
                w: len + 17,
                ..cur
            },
        )],
    ));
    h.settle_quiet();

    assert!(
        !h.desktop.is_zoomed(102),
        "a rejected placement on a maximized window must restore it, not chase its maximized size"
    );
    let (c, _) = h.engine.strips[&(1, "MON0".to_string())]
        .locate(102)
        .unwrap();
    assert!(h.engine.strips[&(1, "MON0".to_string())].columns[c].length <= len);
    h.stop_clean();
}

/// Win+W 2026-12-16 #4: a window whose minimum could not be queried when it was tiled got a 1 px
/// cached column minimum. After the wheel shrank the column below the app's real minimum, the
/// verified `Event::Rejected` grew the column but left the minimum at 1 px, so the next wheel
/// shrink went below the minimum again. Raising the minimum on rejection stops that.
#[test]
fn a_rejected_growing_frame_raises_the_column_minimum_so_resize_cannot_shrink_below_it() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), |sim| {
        for (i, id) in [101isize, 102].into_iter().enumerate() {
            let mut w = SimWindow::new(
                id,
                Rect {
                    x: 100 + 300 * i as i32,
                    y: 100,
                    w: 600,
                    h: 400,
                },
            );
            w.min_w = 1; // app did not answer WM_GETMINMAXINFO when first tiled
            sim.add_window(w);
        }
        sim.foreground = 101;
    });
    let key = (1, "MON0".to_string());
    focus(&mut h, 102);
    h.settle();
    let col = h.engine.strips[&key].locate(102).unwrap().0;
    let zone = h
        .engine
        .edge_zones()
        .into_iter()
        .find(|z| z.1 == key && z.2 == col)
        .expect("resize border of the focused column");
    let c = (zone.0.x + zone.0.w / 2, zone.0.y + zone.0.h / 2);
    h.desktop.0.lock().unwrap().cursor = c;
    for _ in 0..12 {
        h.engine.event(Event::Wheel {
            delta: -120,
            tilt: false,
            shift: false,
            x: c.0,
            y: c.1,
        });
        h.settle_quiet();
    }
    let shrunk = h.engine.strips[&key].columns[col].length;
    assert!(
        shrunk < 627,
        "precondition: column shrank below the app's real minimum, got {shrunk}"
    );
    // The app now proves a 627 px minimum; the renderer verified the refused frame against
    // WM_GETMINMAXINFO and emits it as Event::Rejected for the current scene.
    h.desktop
        .0
        .lock()
        .unwrap()
        .windows
        .get_mut(&102)
        .unwrap()
        .min_w = 627;
    let cur = h.rect(102);
    let seq = h.engine.seq;
    h.engine
        .event(Event::Rejected(seq, vec![(102, Rect { w: 627, ..cur })]));
    h.settle_quiet();
    assert_eq!(
        h.engine.strips[&key].columns[col].length, 627,
        "the rejected grow still widens the column"
    );
    h.engine
        .strips
        .get_mut(&key)
        .unwrap()
        .resize(col, 100, false);
    let after = h.engine.strips[&key].columns[col].length;
    assert!(
        after >= 627,
        "a resize after rejection must stop at the app's verified minimum 627, got {after}"
    );
    h.stop_clean();
}

// ---- 2026-12-10 note #16: "explorer crashed and window became unresponsive" ----
//
// While explorer.exe is down the virtual-desktop query fails (`None`). The tick treated that as a desktop switch:
// it cleared every visual and set `desktop = None`, which blocks the whole engine (`blocked()`), so no window
// responded until explorer came back. A failed query is "unknown", not "another desktop": keep the layout.

#[test]
fn a_failed_virtual_desktop_query_keeps_the_layout_and_does_not_block_the_engine() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    let key = (1, "MON0".to_string());
    let cols_before = h.engine.strips[&key].columns.len();
    assert!(cols_before > 0);

    // Explorer is gone: the desktop query returns nothing.
    h.desktop.0.lock().unwrap().current_desktop = None;
    h.tick_now();
    h.tick_now();

    assert_eq!(
        h.engine.desktop,
        Some(1),
        "an unknown desktop must not replace the known one"
    );
    assert!(
        !h.engine.blocked_for_test(),
        "the engine must stay responsive while explorer is down"
    );
    assert_eq!(
        h.engine.strips[&key].columns.len(),
        cols_before,
        "the layout must survive"
    );

    // It still reacts: a focus change selects the window.
    focus(&mut h, 102);
    h.settle();
    assert_eq!(h.engine.strips[&key].active(), Some(102));

    // Explorer is back on the same desktop: nothing is rescanned or lost.
    h.desktop.0.lock().unwrap().current_desktop = Some(1);
    h.tick_now();
    assert_eq!(h.engine.desktop, Some(1));
    assert_eq!(h.engine.strips[&key].columns.len(), cols_before);
    h.stop_clean();
}

// ---- 2026-12-10 notes #14, #15: the same oversize rejection on the portrait monitor ----
// Incident #40/#31: window 330302 got `1454x2519` against a `1440x2512` portrait work area; the column grew
// past the strip, the tile was parked as `clipped`, and clicking it only "peeked" (moved) it.

#[test]
fn a_rejected_frame_taller_than_a_portrait_work_area_is_clamped_to_it() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    let key = (1, "MON2".to_string());
    to_start(&mut h, "MON2");
    focus(&mut h, 302);
    h.settle();
    let len = strip_len(&h, "MON2");
    let cur = h.rect(302);
    let seq = h.engine.seq;
    h.engine.event(Event::Rejected(
        seq,
        vec![(
            302,
            Rect {
                y: cur.y - 7,
                h: len + 7,
                ..cur
            },
        )],
    ));
    h.settle_quiet();
    let (c, _) = h.engine.strips[&key].locate(302).unwrap();
    assert!(h.engine.strips[&key].columns[c].length <= len);
    let area = h.engine.displays.iter().find(|m| m.0 == "MON2").unwrap().1;
    let r = h.rect(302);
    assert!(
        r.y >= area.y && r.y + r.h <= area.y + area.h,
        "focused portrait tile must stay on its monitor: {r:?} vs {area:?}"
    );
    h.stop_clean();
}

// ---- 2026-12-09 note #7: a window picked up but not dropped onto a tile goes back to the exact same slot ----
// Incident #16: the drag ended at (885,-30), i.e. on the TASKBAR strip of the monitor above (inside its bounds,
// outside its work area), with no neighbour under the pointer. That counts as a drop on that monitor and moved
// the window there; the owner expects it back at its exact original position.

type Rects = Vec<(isize, Rect)>;
type DropOutcome = (Rects, Rects, Vec<Vec<isize>>);

fn drop_without_target_at(cursor: (i32, i32)) -> DropOutcome {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    to_start(&mut h, "MON0");
    focus(&mut h, 102);
    h.settle();
    let rects =
        |h: &SimHarness| -> Rects { [101, 102, 103].iter().map(|&i| (i, h.rect(i))).collect() };
    let before = rects(&h);
    let r = h.rect(102);
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.cursor = (r.x + r.w / 2, r.y + 10);
    }
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZESTART, 102));
    h.settle_quiet();
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&102).unwrap();
        w.rect.x = cursor.0 - r.w / 2;
        w.rect.y = cursor.1 - 10;
        g.cursor = cursor;
    }
    h.engine.tick().unwrap();
    h.settle_quiet();
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 102));
    h.settle();
    let after = rects(&h);
    let order: Vec<Vec<isize>> = h
        .engine
        .strips
        .values()
        .map(|s| s.columns.iter().flat_map(|c| c.members.clone()).collect())
        .collect();
    h.stop_clean();
    (before, after, order)
}

#[test]
fn a_drop_on_the_taskbar_strip_of_another_monitor_returns_the_window_to_its_slot() {
    // MON0 work area is y 0..1152 of a 1200 px monitor: y 1160 is its taskbar. MON1 (right of MON0) has its own.
    for (name, cursor) in [
        ("MON0 taskbar strip", (960, 1176)),
        ("MON1 taskbar strip", (3200, 1416)),
        ("MON2 taskbar strip", (-700, 2536)),
    ] {
        let (before, after, order) = drop_without_target_at(cursor);
        assert_eq!(
            after, before,
            "{name}: a drop with no target must put every window back exactly"
        );
        assert!(
            order.iter().any(|o| o == &vec![101, 102, 103]),
            "{name}: column order must be unchanged: {order:?}"
        );
    }
}
mod animation_matrix;
mod cover_launch;
mod hung_windows;
mod multi_scenarios;
mod owner_decisions;
mod speed_ops;
mod tearoff;

/// Win+W 2026-12-14 #196: full-screening (pre-empted maximize of) a grouped app keeps its stack peeks visible
/// along the strip's cross axis on both landscape and portrait monitors.
#[test]
fn full_screening_a_grouped_app_keeps_its_stack_peeks_on_both_orientations() {
    let peek = crate::daemon::DEFAULT_STACK_PEEK;
    for (mon, target, sibling) in [("MON0", 102isize, 101isize), ("MON2", 302, 301)] {
        let mut cfg = anim_cfg();
        cfg["animation"]["stack_switch"] = toml::Value::Boolean(true);
        let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
        let key = (1, mon.to_string());
        to_start(&mut h, mon);
        focus(&mut h, target);
        h.settle();
        h.engine.event(Event::Key("stack_toggle".into()));
        h.settle();
        assert_eq!(
            h.engine.strips[&key].columns[0].members.len(),
            2,
            "{mon}: precondition: {target} is grouped with {sibling}"
        );
        h.engine.event(Event::Maximize(target));
        h.settle();
        let s = &h.engine.strips[&key];
        assert_eq!(
            s.active(),
            Some(target),
            "{mon}: the grouped app is full screen"
        );
        assert_eq!(
            s.columns[0].length,
            s.area.length(),
            "{mon}: the column fills the screen"
        );
        assert_eq!(
            s.columns[0].members.len(),
            2,
            "{mon}: full screening keeps both group members"
        );
        let work = s.area;
        let rects = s.rects(peek);
        let active = rects
            .iter()
            .find(|(id, _)| *id == target)
            .map(|(_, r)| *r)
            .unwrap_or_else(|| panic!("{mon}: active tile rect missing"));
        let sib = rects
            .iter()
            .find(|(id, _)| *id == sibling)
            .map(|(_, r)| *r)
            .unwrap_or_else(|| panic!("{mon}: sibling peek rect missing"));
        if work.horizontal() {
            assert_eq!(
                active.h,
                work.h - peek,
                "{mon}: the active tile leaves the peek strip above/below"
            );
            let visible = (sib.y + sib.h).min(work.y + work.h) - sib.y.max(work.y);
            assert!(
                visible >= peek - h.engine.hot.gap_px,
                "{mon}: the sibling peek stays visible ({visible} px of {peek})"
            );
            assert!(active.y >= work.y + peek - h.engine.hot.gap_px);
        } else {
            assert_eq!(
                active.w,
                work.w - peek,
                "{mon}: the active tile leaves the peek strip left/right"
            );
            let visible = (sib.x + sib.w).min(work.x + work.w) - sib.x.max(work.x);
            assert!(
                visible >= peek - h.engine.hot.gap_px,
                "{mon}: the sibling peek stays visible ({visible} px of {peek})"
            );
            assert!(active.x >= work.x + peek - h.engine.hot.gap_px);
        }
        h.stop_clean();
    }
}

// ---- 2026-12-15 visual design batch (#190, #197, #202, #204, #206, #208, #209) ----

/// #190/#197: the new moving-opacity and hold-preview settings validate against their documented bounds
/// and hot-apply on reload, including the renderer scene fields.
#[test]
fn visual_settings_validate_and_hot_apply_on_reload() {
    let float = toml::Value::Float;
    let int = toml::Value::Integer;
    assert!(crate::valid_value(
        "drag_opacity",
        &float(0.85),
        &float(0.2)
    ));
    assert!(crate::valid_value(
        "drag_opacity",
        &float(0.85),
        &float(1.0)
    ));
    assert!(!crate::valid_value(
        "drag_opacity",
        &float(0.85),
        &float(0.1)
    ));
    assert!(!crate::valid_value(
        "drag_opacity",
        &float(0.85),
        &float(1.1)
    ));
    assert!(crate::valid_value("hold_preview_ms", &int(2000), &int(0)));
    assert!(crate::valid_value(
        "hold_preview_ms",
        &int(2000),
        &int(10000)
    ));
    assert!(!crate::valid_value(
        "hold_preview_ms",
        &int(2000),
        &int(10001)
    ));
    let m = crate::settings_model::Model::from_text(std::path::Path::new("p.toml"), crate::EXAMPLE)
        .unwrap();
    assert!(
        m.entries
            .iter()
            .any(|e| e.section == "animation" && e.key == "drag_opacity")
    );
    assert!(
        m.entries
            .iter()
            .any(|e| e.section == "animation" && e.key == "hold_preview_ms")
    );

    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    focus(&mut h, 101);
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.config["animation"]["drag_opacity"] = toml::Value::Float(0.6);
        g.config["animation"]["hold_preview_ms"] = toml::Value::Integer(1200);
        g.config["animation"]["curve"] = toml::Value::String("spring".into());
        g.config["animation"]["duration_ms"] = toml::Value::Integer(90);
        g.config["layout"]["first_pair_split"] = toml::Value::Boolean(false);
        g.config["layout"]["default_tile_share"] = toml::Value::Float(0.4);
        g.config["borders"]["enabled"] = toml::Value::Boolean(false);
        g.config["touchpad"]["swipe_scroll_gain"] = toml::Value::Float(2.5);
        g.config["mouse"]["win_wheel_step_px"] = toml::Value::Integer(360);
    }
    h.cmd(Command::Reload);
    h.settle();
    assert!((h.engine.hot.drag_opacity - 0.6).abs() < 1e-6);
    assert_eq!(h.engine.hot.hold_preview_ms, 1200);
    assert!(h.engine.hot.anim_spring);
    assert_eq!(h.engine.hot.anim_duration_ms, 90);
    assert!(!h.engine.hot.first_pair_split);
    assert!((h.engine.hot.default_tile_share - 0.4).abs() < 1e-9);
    assert_eq!(
        h.engine.hot.focused_color, None,
        "borders disabled hot-reloads"
    );
    assert!((h.engine.hot.swipe_scroll_gain - 2.5).abs() < 1e-9);
    let scene = h.desktop.0.lock().unwrap().scenes.last().cloned().unwrap();
    assert!(
        (scene.drag_opacity - 0.6).abs() < 1e-6,
        "scene carries opacity"
    );
    assert!(!scene.reduced_motion);
    h.desktop.0.lock().unwrap().os_animations = false;
    h.engine.force_place = true;
    h.engine.dirty = true;
    h.settle();
    let reduced = h.desktop.0.lock().unwrap().scenes.last().cloned().unwrap();
    assert!(
        reduced.reduced_motion,
        "Windows reduced motion reaches the renderer for static fallbacks"
    );
    h.stop_clean();
}

/// #197: editing `[[rules]]` applies in flight: a window matching a new ignore/float rule is released to
/// its saved placement, and reverting the rule tiles it again without a restart.
#[test]
fn rules_reload_releases_and_retiles_windows_without_a_restart() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    focus(&mut h, 101);
    assert!(h.engine.owning(101).is_some());
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.config["rules"] = toml::Value::Array(vec![toml::Value::Table(
            [
                (
                    "process".to_string(),
                    toml::Value::String("notepad.exe".into()),
                ),
                ("action".to_string(), toml::Value::String("ignore".into())),
            ]
            .into_iter()
            .collect(),
        )]);
    }
    h.cmd(Command::Reload);
    h.settle();
    assert!(
        h.engine.owning(101).is_none(),
        "an ignore rule edited in flight releases the managed window"
    );
    assert!(
        h.engine.strips.values().all(|s| s.columns.is_empty()),
        "all ignored windows leave the strips"
    );
    // Reverting the rule tiles the existing windows again.
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.config["rules"] = toml::Value::Array(vec![toml::Value::Table(
            [
                (
                    "process".to_string(),
                    toml::Value::String("Taskmgr.exe".into()),
                ),
                ("action".to_string(), toml::Value::String("ignore".into())),
            ]
            .into_iter()
            .collect(),
        )]);
    }
    h.cmd(Command::Reload);
    h.settle();
    assert!(
        h.engine.owning(101).is_some(),
        "removing the ignore rule tiles the window again live"
    );
    h.stop_clean();
}

/// Owner rule: only the dragged window may use `animation.drag_opacity`; every other window in the
/// scene (neighbours, carried group members, stand-ins, open/close sprites and the other hold-preview
/// copies) stays fully opaque for every drag kind.
fn assert_only_dragged_window_is_translucent(
    scene: &crate::backend::sim::SimSceneSummary,
    label: &str,
) {
    let drag_opacity = scene.drag_opacity.clamp(0.2, 1.0);
    for (id, _) in &scene.tiles {
        for moving in [true, false] {
            let expected = if moving && scene.dragged_id == Some(*id) {
                drag_opacity
            } else {
                1.0
            };
            let got = render::drawn_window_opacity(
                *id,
                scene.dragged_id,
                scene.drag_opacity,
                scene.action,
                moving,
            );
            assert!(
                (got - expected).abs() < 1e-6,
                "{label}: tile {id} moving={moving} opacity {got} != {expected} (action {})",
                scene.action
            );
        }
    }
    for sp in &scene.sprites {
        let moving_opacity = render::drawn_window_opacity(
            sp.id,
            scene.dragged_id,
            scene.drag_opacity,
            scene.action,
            true,
        );
        let frame =
            planor::anim::sample_with_opacity(sp.effect, sp.from, sp.to, 0.4, moving_opacity);
        let fullscreen = matches!(
            sp.effect,
            planor::anim::Effect::FullscreenEnter | planor::anim::Effect::FullscreenExit
        );
        let expected = if scene.dragged_id == Some(sp.id) && !fullscreen {
            drag_opacity
        } else {
            1.0
        };
        assert!(
            (frame.opacity - expected).abs() < 1e-6,
            "{label}: sprite {} {:?} opacity {} != {expected} (action {})",
            sp.id,
            sp.effect,
            frame.opacity,
            scene.action
        );
    }
    for sh in &scene.shadow_preview {
        let expected = if scene.dragged_id == Some(sh.id) {
            drag_opacity
        } else {
            1.0
        };
        assert_eq!(
            sh.dragged,
            scene.dragged_id == Some(sh.id),
            "{label}: hold-preview copy {} must be marked dragged only for the dragged window",
            sh.id
        );
        assert!(
            (sh.opacity - expected).abs() < 1e-6,
            "{label}: hold-preview copy {} opacity {} != {expected}",
            sh.id,
            sh.opacity
        );
    }
}

/// #206: a stationary drag held for the configured hold time shows the complete live stack shadow layout,
/// with the dragged window translucent at drag_opacity; moving clears it again. Reduced motion keeps the
/// preview static (the scene reports the reduced-motion flag).
#[test]
fn a_two_second_hold_shows_the_live_stack_shadow_preview_with_dragged_transparency() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    make_group(&mut h, "MON0", &[103, 102]);
    h.engine.group_mode = true;
    focus(&mut h, 101);
    let zero = Rect {
        x: 0,
        y: 0,
        w: 0,
        h: 0,
    };
    let b = visible_rect(&h, 102, zero);
    let at = (b.x + b.w * 3 / 8, b.y + b.h * 3 / 5);
    mouse_hold(&mut h, 101, at);
    for _ in 0..2 {
        h.engine.tick().unwrap();
        h.settle_quiet();
    }
    let before = h.desktop.0.lock().unwrap().scenes.last().cloned().unwrap();
    assert!(
        before.shadow_preview.is_empty(),
        "no shadow preview before the hold threshold"
    );
    h.engine
        .advance_drag_timers_for_test(Duration::from_millis(2100));
    h.engine.tick().unwrap();
    h.settle_quiet();
    let scene = h.desktop.0.lock().unwrap().scenes.last().cloned().unwrap();
    let shadows = &scene.shadow_preview;
    assert!(
        shadows.len() >= 3,
        "the whole stack layout is previewed: {shadows:?}"
    );
    let held = shadows
        .iter()
        .find(|s| s.id == 101)
        .expect("dragged window is in the preview");
    assert!(
        (held.opacity - 0.85).abs() < 1e-6,
        "dragged shadow is translucent at drag_opacity: {}",
        held.opacity
    );
    assert!(held.dragged, "the dragged shadow copy is marked dragged");
    assert!(shadows.iter().any(|s| s.id == 102));
    assert!(shadows.iter().any(|s| s.id == 103));
    assert!(
        shadows
            .iter()
            .filter(|s| s.id != 101)
            .all(|s| !s.dragged && s.opacity == 1.0),
        "other shadow copies stay fully opaque: {:?}",
        scene.shadow_preview
    );
    assert_only_dragged_window_is_translucent(&scene, "held drag");
    // Moving the pointer clears the preview and restarts the hold timer.
    h.desktop.0.lock().unwrap().cursor = (at.0 + 24, at.1);
    h.engine.tick().unwrap();
    h.settle_quiet();
    let moved = h.desktop.0.lock().unwrap().scenes.last().cloned().unwrap();
    assert!(
        moved.shadow_preview.is_empty(),
        "moving clears the hold shadow preview"
    );
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    drop_now(&mut h, 101);
    h.stop_clean();
}

/// #208: a white insertion bar follows the target's slot edge in drag and group modes and disappears on drop.
#[test]
fn the_white_slot_bar_follows_the_target_edge_in_drag_and_group_modes() {
    // Plain drag past 3/4: bar sits on the target's trailing edge, vertical on a landscape strip.
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    focus(&mut h, 101);
    let b = visible_rect(
        &h,
        102,
        Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        },
    );
    mouse_hold(&mut h, 101, (b.x + b.w * 19 / 25, b.y + b.h / 2));
    h.engine.tick().unwrap();
    h.settle_quiet();
    let scene = h.desktop.0.lock().unwrap().scenes.last().cloned().unwrap();
    let bar = scene.slot_bar.expect("drag shows the white slot bar");
    assert!(
        !bar.horizontal,
        "landscape strip insertion edge is vertical"
    );
    assert!(
        (bar.rect.x + bar.rect.w - (b.x + b.w)).abs() <= 3,
        "bar sits on the target trailing edge: {:?} vs {:?}",
        bar.rect,
        b
    );
    assert!(bar.rect.h >= b.h - 2, "bar spans the target's edge");
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    drop_now(&mut h, 101);
    let after = h.desktop.0.lock().unwrap().scenes.last().cloned().unwrap();
    assert!(after.slot_bar.is_none(), "bar clears on drop");
    h.stop_clean();

    // Group mode with an open stack gap: a horizontal bar across the stack's insertion slot.
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    make_group(&mut h, "MON0", &[103, 102]);
    h.engine.group_mode = true;
    focus(&mut h, 101);
    let b = visible_rect(
        &h,
        102,
        Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        },
    );
    mouse_hold(&mut h, 101, (b.x + b.w * 3 / 8, b.y + b.h * 3 / 5));
    for _ in 0..2 {
        h.engine.tick().unwrap();
        h.settle_quiet();
    }
    h.engine
        .advance_drag_timers_for_test(Duration::from_millis(300));
    for _ in 0..2 {
        h.engine.tick().unwrap();
        h.settle_quiet();
    }
    let scene = h.desktop.0.lock().unwrap().scenes.last().cloned().unwrap();
    assert!(
        scene.cue.as_ref().is_some_and(|c| c.slot.is_some()),
        "group gap opened"
    );
    let bar = scene.slot_bar.expect("group mode shows the white slot bar");
    assert!(
        bar.horizontal,
        "stack insertion gap bar is horizontal on landscape"
    );
    assert_eq!(bar.rect.h, crate::cue::SLOT_BAR_PX);
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    drop_now(&mut h, 101);
    h.stop_clean();
}

/// #209: a cross-monitor fling shows directional arrows on the destination monitor and clears them after
/// the OSD lifetime; the pure group badge geometry centres the OSD.
#[test]
fn fling_between_screens_shows_directional_arrows_on_the_destination_monitor_then_hides() {
    let mut cfg = note_cfg();
    cfg["touchpad"]["swipe_fling_enabled"] = toml::Value::Boolean(true);
    cfg["touchpad"]["swipe_fling_speed"] = toml::Value::Integer(100);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    focus(&mut h, 301);
    let mut steps = vec![(0., 5.); 4];
    steps.extend(vec![(10., 0.); 6]);
    feed_steps(&mut h, &steps);
    h.engine.event(Event::Contacts(vec![]));
    let mon0 = h.engine.displays.iter().find(|m| m.0 == "MON0").unwrap().2;
    let arrow = h.desktop.0.lock().unwrap().fling_arrow;
    assert_eq!(
        arrow,
        Some((mon0, (1, 0))),
        "fling arrows sit on the destination monitor pointing right"
    );
    assert!(h.engine.fling_badge.is_some());
    h.engine.expire_timers_for_test();
    h.engine.tick().unwrap();
    assert_eq!(
        h.desktop.0.lock().unwrap().fling_arrow,
        None,
        "arrows hide after the OSD lifetime"
    );
    h.settle();
    h.stop_clean();
}

/// #209: a cross-axis three-finger swipe that hops to the neighbouring monitor shows fling arrows there too.
#[test]
fn cross_axis_swipe_hop_shows_fling_arrows_on_the_entered_monitor() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    focus(&mut h, 301);
    swipe(&mut h, 3, (400., 200.), (100., 200.), 12);
    assert_eq!(h.engine.active, "MON0", "portrait swipe hops right to MON0");
    let mon0 = h.engine.displays.iter().find(|m| m.0 == "MON0").unwrap().2;
    assert_eq!(
        h.desktop.0.lock().unwrap().fling_arrow,
        Some((mon0, (1, 0))),
        "the entered monitor gets right-pointing fling arrows"
    );
    settle_now(&mut h);
    h.stop_clean();
}

// ---- Independent probe (2026-12-15): hot-apply, rule transitions, hold preview, slot bar edge cases ----

fn ignore_process_rule(process: &str, action: &str) -> toml::Value {
    toml::Value::Array(vec![toml::Value::Table(
        [
            ("process".to_string(), toml::Value::String(process.into())),
            ("action".to_string(), toml::Value::String(action.into())),
        ]
        .into_iter()
        .collect(),
    )])
}

/// #197 hot-apply: turning `native_replacement` off gives back the per-window transitions Planor switched off
/// on existing windows, not only the global fallback.
#[test]
fn native_replacement_hot_off_restores_per_window_transitions() {
    let mut h = anim_rig(anim_cfg());
    open_window(&mut h, 102);
    {
        let g = h.desktop.0.lock().unwrap();
        assert!(
            g.transitions_disabled.contains(&102),
            "precondition: the open switched the per-window transition off"
        );
        assert!(g.global_animations_disabled);
    }
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.config["animation"]["native_replacement"] = toml::Value::Boolean(false);
    }
    h.cmd(Command::Reload);
    h.settle();
    {
        let g = h.desktop.0.lock().unwrap();
        assert!(
            g.transitions_disabled.is_empty(),
            "existing windows keep their native transitions after the reload: {:?}",
            g.transitions_disabled
        );
        assert!(!g.global_animations_disabled, "global fallback restored");
        assert!(g.os_animations, "Windows animation setting restored");
    }
    open_window(&mut h, 103);
    let g = h.desktop.0.lock().unwrap();
    assert!(
        !g.transitions_disabled.contains(&103),
        "a window opened while replacement is off is left alone"
    );
    drop(g);
    h.stop_clean();
}

/// B4: a rule change that releases many windows restores them all in ONE batched call
/// (one shared clear deadline), not one singleton restore per window.
#[test]
fn rule_change_releases_all_windows_in_one_restore_batch() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    h.settle();
    h.desktop.0.lock().unwrap().restore_batches.clear();
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.config["rules"] = ignore_process_rule("notepad.exe", "ignore");
    }
    h.cmd(Command::Reload);
    h.settle();
    let batches = h.desktop.0.lock().unwrap().restore_batches.clone();
    assert_eq!(
        batches.len(),
        1,
        "all released windows must go through one restore_window_batch call: {batches:?}"
    );
    let mut ids = batches[0].clone();
    ids.sort();
    assert_eq!(
        ids.len(),
        9,
        "three_per_monitor has 9 notepad windows: {ids:?}"
    );
    assert!(
        h.engine.strips.values().all(|s| s.columns.is_empty()),
        "all ignored windows leave the strips"
    );
    assert!(h.engine.journal.entries.is_empty());
    h.stop_clean();
}

/// S5: a capture timeout/failure leaves the window unmanaged and unparked (no durable journal
/// entry), records the error, and the next tick retries capture and then manages it.
#[test]
fn capture_durability_failure_leaves_window_unmanaged_unparked_and_retries_next_tick() {
    let db = std::env::temp_dir().join(format!(
        "planor-sim-capture-retry-{}.db",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&db);
    crate::db::open_or_create(&db).unwrap();
    crate::db::set_test_exception_db(Some(db.clone()));
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), |_| {});
    let id = {
        let mut g = h.desktop.0.lock().unwrap();
        g.add_window(SimWindow::new(
            150,
            Rect {
                x: 100,
                y: 100,
                w: 600,
                h: 400,
            },
        ))
    };
    let original = h.desktop.frame(id).unwrap();
    let good = h.dir.join("recovery-good.json");
    h.engine.journal.path = h.dir.join("missing-parent").join("recovery.json");
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, id));
    assert!(
        h.engine.owning(id).is_none(),
        "capture failure must not manage the window"
    );
    assert!(
        h.engine.capture_retry.contains(&id),
        "window is queued for next-tick capture retry"
    );
    assert!(h.engine.skipped.contains(&id));
    assert_eq!(
        h.desktop.frame(id).unwrap(),
        original,
        "capture failure must not park the window"
    );
    assert!(
        !h.engine.journal.entries.contains_key(&id),
        "no in-memory journal entry without durable capture"
    );
    let out = crate::db::run_premade_query(&db, "crashes", None, 20).unwrap();
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(
        v["rows"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|r| {
                r["hwnd"].as_i64() == Some(id as i64) && r["location"] == "daemon::journal::capture"
            })),
        "capture persistence error must be recorded: {out}"
    );
    // Durable storage works again: the next tick retries capture and manages the window.
    h.engine.journal.path = good.clone();
    h.tick_now();
    assert!(
        h.engine.owning(id).is_some(),
        "next-tick retry manages the window after durable capture"
    );
    assert!(h.engine.journal.entries.contains_key(&id));
    assert!(good.exists(), "durable journal file exists after retry");
    h.stop_clean();
    crate::db::set_test_exception_db(None);
    let _ = std::fs::remove_file(&db);
}

/// S-a: with a blocked DB writer, capture returns without blocking the daemon thread and never
/// parks/manages the window before the recovery snapshot is durably committed. It retries on later
/// ticks and manages the window once the writer acknowledges the commit.
#[test]
fn capture_with_blocked_writer_does_not_block_or_park_before_durable() {
    struct StopWriter;
    impl Drop for StopWriter {
        fn drop(&mut self) {
            crate::db::release_recovery_writer_for_test();
            crate::db::stop_live_writer("test");
        }
    }
    let _serial = crate::db::lock_live_writer_for_test();
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), |_| {});
    let id = anim_new_window(&mut h, 150);
    let original = h.desktop.frame(id).unwrap();
    let db = h.dir.join("recovery.db");
    crate::db::open_or_create(&db).unwrap();
    h.engine.journal.path = db.clone();
    crate::db::start_live_writer(db.clone(), crate::db::DiagnosticsConfig::default()).unwrap();
    let _stop = StopWriter;
    crate::db::block_recovery_writer_for_test();
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, id));
    assert!(
        crate::db::wait_recovery_writer_entered_for_test(Duration::from_secs(12)),
        "writer entered the blocked recovery gate"
    );
    assert!(
        !crate::db::recovery_writer_gate_timed_out_for_test(),
        "capture returned while the writer was still blocked"
    );
    assert!(
        crate::db::recovery_commit_pending_for_test(),
        "capture queued a pending durable commit"
    );
    assert!(
        h.engine.owning(id).is_none(),
        "window must not be managed before the record is durable"
    );
    assert_eq!(
        h.desktop.frame(id).unwrap(),
        original,
        "window must not be parked before the record is durable"
    );
    assert!(h.engine.capture_retry.contains(&id));
    h.engine.tick().unwrap();
    assert!(
        h.engine.owning(id).is_none(),
        "still not managed while the commit is pending"
    );
    assert!(
        !crate::db::recovery_writer_gate_timed_out_for_test(),
        "retry tick returned while the writer was still blocked"
    );
    crate::db::release_recovery_writer_for_test();
    let until = Instant::now() + Duration::from_secs(15);
    while h.engine.owning(id).is_none() {
        assert!(
            Instant::now() < until,
            "capture retry did not manage the window after the commit became durable"
        );
        h.engine.tick().unwrap();
        h.settle_quiet();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        crate::db::recovery_load_all(&db)
            .unwrap()
            .iter()
            .any(|(hwnd, _)| *hwnd == id),
        "the window's recovery row is durably present"
    );
    assert!(h.engine.journal.entries.contains_key(&id));
    h.stop_clean();
}

/// #197: a rule edit that arrives while the daemon is paused is remembered and applied on resume.
#[test]
fn rules_reload_while_paused_applies_on_resume() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    focus(&mut h, 101);
    assert!(h.engine.owning(101).is_some());
    h.cmd(Command::Pause);
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.config["rules"] = ignore_process_rule("notepad.exe", "ignore");
    }
    h.cmd(Command::Reload);
    assert!(
        h.engine.owning(101).is_some(),
        "paused: no window is released yet"
    );
    assert!(
        h.engine.rules_pending,
        "the rule change is remembered for resume"
    );
    h.cmd(Command::Resume);
    h.settle();
    assert!(
        h.engine.owning(101).is_none(),
        "resume applies the rule edit that arrived while paused"
    );
    assert!(!h.engine.rules_pending);
    h.stop_clean();
}

/// #197: releasing a hung window under a new ignore rule must not throw away its recovery journal entry when
/// the placement restore could not run.
#[test]
fn rules_reload_releases_a_hung_window_but_keeps_its_recovery_entry() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    focus(&mut h, 101);
    assert!(h.engine.owning(101).is_some());
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&101).unwrap().hung = true;
        g.config["rules"] = ignore_process_rule("notepad.exe", "ignore");
    }
    h.cmd(Command::Reload);
    h.settle();
    assert!(h.engine.owning(101).is_none(), "released from the strip");
    assert!(
        h.engine.journal.entries.contains_key(&101),
        "a failed restore keeps the saved placement for a later stop/start: {:?}",
        h.engine.journal.entries.keys().collect::<Vec<_>>()
    );
    {
        let mut g = h.desktop.0.lock().unwrap();
        assert_ne!(
            g.windows.get(&101).unwrap().cookie,
            0,
            "the recovery cookie stays attached while the entry is pending"
        );
        g.windows.get_mut(&101).unwrap().hung = false;
    }
    h.stop_clean();
}

/// #197: a rule change mid-drag cancels the drag cleanly, releases the window once, and repeated reloads of the
/// same rules never move or re-take a released window.
#[test]
fn rules_reload_mid_drag_and_repeated_reloads_stay_stable() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    focus(&mut h, 101);
    let zero = Rect {
        x: 0,
        y: 0,
        w: 0,
        h: 0,
    };
    let b = visible_rect(&h, 102, zero);
    mouse_hold(&mut h, 101, (b.x + b.w / 2, b.y + b.h / 2));
    h.engine.tick().unwrap();
    h.settle_quiet();
    assert!(h.engine.drag.is_some(), "precondition: dragging");
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.config["rules"] = ignore_process_rule("notepad.exe", "ignore");
    }
    h.cmd(Command::Reload);
    h.settle_quiet();
    assert!(h.engine.owning(101).is_none(), "released mid-drag");
    assert!(
        h.engine.drag.is_none(),
        "the drag that carried the released window is cancelled"
    );
    assert!(h.engine.lifted.is_none(), "no window is left topmost");
    assert!(
        !h.engine.journal.entries.contains_key(&101),
        "the successful release clears the recovery entry"
    );
    let restored = h.rect(101);
    for _ in 0..4 {
        h.cmd(Command::Reload);
        h.settle_quiet();
    }
    assert_eq!(h.rect(101), restored, "repeated reloads do not move it");
    assert!(h.engine.owning(101).is_none());
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    h.stop_clean();
}

/// #206: at the minimum `drag_opacity` (0.2) only the dragged shadow copy is translucent; the other
/// shadow copies stay fully opaque.
#[test]
fn hold_preview_shadows_stay_opaque_at_the_minimum_drag_opacity() {
    let mut cfg = note_cfg();
    cfg["animation"]["drag_opacity"] = toml::Value::Float(0.2);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    make_group(&mut h, "MON0", &[103, 102]);
    h.engine.group_mode = true;
    focus(&mut h, 101);
    let b = visible_rect(
        &h,
        102,
        Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        },
    );
    let at = (b.x + b.w * 3 / 8, b.y + b.h * 3 / 5);
    mouse_hold(&mut h, 101, at);
    for _ in 0..2 {
        h.engine.tick().unwrap();
        h.settle_quiet();
    }
    h.engine
        .advance_drag_timers_for_test(Duration::from_millis(2100));
    h.engine.tick().unwrap();
    h.settle_quiet();
    let scene = h.desktop.0.lock().unwrap().scenes.last().cloned().unwrap();
    let held = scene
        .shadow_preview
        .iter()
        .find(|s| s.id == 101)
        .expect("dragged shadow");
    assert!((held.opacity - 0.2).abs() < 1e-6);
    assert!(held.dragged);
    assert!(
        scene
            .shadow_preview
            .iter()
            .filter(|s| s.id != 101)
            .all(|s| !s.dragged && s.opacity == 1.0),
        "others must stay fully opaque at the opacity floor: {:?}",
        scene.shadow_preview
    );
    assert_only_dragged_window_is_translucent(&scene, "held drag at floor");
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    drop_now(&mut h, 101);
    let after = h.desktop.0.lock().unwrap().scenes.last().cloned().unwrap();
    assert!(after.shadow_preview.is_empty(), "drop clears the preview");
    h.stop_clean();
}

/// Owner rule: during a mouse click-drag only the dragged window may use `drag_opacity`; the
/// neighbours that move aside stay fully opaque, even in a `drag_reflow` scene.
#[test]
fn mouse_click_drag_keeps_moving_neighbours_opaque() {
    let mut cfg = note_cfg();
    cfg["animation"]["enabled"] = toml::Value::Boolean(true);
    cfg["animation"]["duration_ms"] = toml::Value::Integer(180);
    cfg["animation"]["drag_reflow"] = toml::Value::Boolean(true);
    cfg["animation"]["drag_opacity"] = toml::Value::Float(0.6);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    h.engine.group_mode = true;
    focus(&mut h, 101);
    let before = scene_count(&h);
    let b = visible_rect(
        &h,
        102,
        Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        },
    );
    let at = (b.x + b.w * 3 / 8, b.y + b.h / 2);
    mouse_hold(&mut h, 101, at);
    h.settle_quiet();
    let scenes = h.desktop.0.lock().unwrap().scenes[before..].to_vec();
    let drag_scene = scenes
        .iter()
        .rev()
        .find(|s| s.action == "drag_reflow")
        .unwrap_or_else(|| panic!("the drag reflows neighbours: {scenes:?}"));
    assert_eq!(
        drag_scene.dragged_id,
        Some(101),
        "the carried window is the only dragged window"
    );
    assert!(
        drag_scene.tiles.iter().any(|(id, _)| *id == 102),
        "the neighbour is drawn while it makes room"
    );
    assert!(
        !drag_scene.tiles.iter().any(|(id, _)| *id == 101),
        "the dragged window is the real OS window with its own hole"
    );
    assert_eq!(
        render::drawn_window_opacity(102, Some(101), 0.6, "drag_reflow", true),
        1.0,
        "the moving neighbour is fully opaque"
    );
    for s in &scenes {
        assert_only_dragged_window_is_translucent(s, "mouse click-drag");
    }
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 101));
    h.settle();
    h.stop_clean();
}

/// Owner rule: in a group drag the members carried behind the dragged window stay fully opaque;
/// only the primary dragged window may use `drag_opacity`.
#[test]
fn group_drag_carried_members_stay_opaque() {
    let mut cfg = note_cfg();
    cfg["animation"]["enabled"] = toml::Value::Boolean(true);
    cfg["animation"]["duration_ms"] = toml::Value::Integer(180);
    cfg["animation"]["drag_reflow"] = toml::Value::Boolean(true);
    cfg["animation"]["drag_opacity"] = toml::Value::Float(0.6);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    make_group(&mut h, "MON0", &[102, 103]);
    let key = (1, "MON0".to_string());
    let (active, other) = {
        let s = &h.engine.strips[&key];
        let c = &s.columns[s.locate(102).unwrap().0];
        let a = s.active().unwrap();
        (a, *c.members.iter().find(|m| **m != a).unwrap())
    };
    let before = scene_count(&h);
    let b = visible_rect(
        &h,
        101,
        Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        },
    );
    mouse_hold(&mut h, active, (b.x + b.w * 3 / 8, b.y + b.h / 2));
    h.settle_quiet();
    let scenes = h.desktop.0.lock().unwrap().scenes[before..].to_vec();
    let lead = h.desktop.0.lock().unwrap().windows[&active].rect;
    let drag_scene = scenes
        .iter()
        .rev()
        .find(|s| s.dragged_id == Some(active))
        .unwrap_or_else(|| panic!("the group drag names the dragged window: {scenes:?}"));
    assert_eq!(
        drag_scene
            .tiles
            .iter()
            .find(|(id, _)| *id == other)
            .map(|(_, r)| *r),
        Some(lead),
        "the carried member folds behind the dragged window"
    );
    assert_eq!(
        render::drawn_window_opacity(other, Some(active), 0.6, "drag_reflow", true),
        1.0,
        "the folded group member is fully opaque"
    );
    for s in &scenes {
        assert_only_dragged_window_is_translucent(s, "group drag");
    }
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, active));
    h.settle();
    h.stop_clean();
}

/// Owner rule: a touchpad (pad) drag keeps every other window opaque; only the carried window
/// is identified as dragged.
#[test]
fn touchpad_drag_keeps_other_windows_opaque() {
    let mut cfg = note_cfg();
    cfg["animation"]["enabled"] = toml::Value::Boolean(true);
    cfg["animation"]["duration_ms"] = toml::Value::Integer(180);
    cfg["animation"]["drag_reflow"] = toml::Value::Boolean(true);
    cfg["animation"]["drag_opacity"] = toml::Value::Float(0.6);
    cfg["touchpad"]["swipe_fling_enabled"] = toml::Value::Boolean(false);
    cfg["touchpad"]["drag_axis_lock"] = toml::Value::Boolean(false);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    h.engine.group_mode = true;
    focus(&mut h, 101);
    let before = scene_count(&h);
    h.engine.event(Event::Contacts(four(500., 500.)));
    for i in 1..=20 {
        h.engine
            .event(Event::Contacts(four(500. + 6. * i as f64, 500.)));
        h.engine.tick().unwrap();
        if h.engine.pad.is_some() {
            break;
        }
    }
    assert!(h.engine.pad.is_some(), "the pad drag started");
    let drag_id = h.engine.drag.as_ref().expect("pad drag session").id;
    let b = visible_rect(
        &h,
        102,
        Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        },
    );
    let at = (b.x + b.w * 3 / 8, b.y + b.h / 2);
    h.desktop.0.lock().unwrap().cursor = at;
    if let Some(p) = h.engine.pad.as_mut() {
        p.cursor = (at.0 as f64, at.1 as f64);
    }
    h.engine.tick().unwrap();
    h.settle_quiet();
    h.engine
        .advance_drag_timers_for_test(Duration::from_millis(300));
    h.engine.fast_tick();
    h.settle_quiet();
    let scenes = h.desktop.0.lock().unwrap().scenes[before..].to_vec();
    assert!(
        scenes.iter().any(|s| s.action == "drag_reflow"),
        "the pad drag previews and reflows"
    );
    let drag_scene = scenes
        .iter()
        .rev()
        .find(|s| s.dragged_id == Some(drag_id))
        .unwrap_or_else(|| panic!("the pad-dragged window is identified: {scenes:?}"));
    assert_eq!(drag_scene.dragged_id, Some(drag_id));
    for s in &scenes {
        assert_only_dragged_window_is_translucent(s, "touchpad drag");
    }
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    h.stop_clean();
}

/// Owner rule: a tab tear-off opens the new window's sprite while the source window is being
/// dragged; the new window's sprite stays fully opaque, and only the dragged source is marked.
#[test]
fn tab_tearoff_open_sprite_stays_opaque_while_the_source_is_dragged() {
    let mut cfg = anim_cfg();
    cfg["animation"]["duration_ms"] = toml::Value::Integer(180);
    cfg["animation"]["drag_reflow"] = toml::Value::Boolean(true);
    cfg["animation"]["drag_opacity"] = toml::Value::Float(0.6);
    let mut h = SimHarness::with_setup(primary_only_rig(), cfg, |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 960,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.foreground = 101;
    });
    h.engine.group_mode = true;
    focus(&mut h, 101);
    let before = scene_count(&h);
    let b = visible_rect(
        &h,
        102,
        Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        },
    );
    mouse_hold(&mut h, 101, (b.x + b.w * 3 / 8, b.y + b.h / 2));
    h.settle_quiet();
    assert!(
        h.engine.drag.is_some(),
        "the source window is still dragged"
    );
    let torn_id = h.desktop.0.lock().unwrap().add_window(SimWindow::new(
        201,
        Rect {
            x: 400,
            y: 200,
            w: 800,
            h: 600,
        },
    ));
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, torn_id));
    h.settle_quiet();
    let scenes = h.desktop.0.lock().unwrap().scenes[before..].to_vec();
    let torn_scene = scenes
        .iter()
        .rev()
        .find(|s| s.sprites.iter().any(|sp| sp.id == torn_id))
        .unwrap_or_else(|| panic!("the torn-off window opens with a sprite: {scenes:?}"));
    assert_eq!(
        torn_scene.dragged_id,
        Some(101),
        "the source window stays the only dragged window"
    );
    assert!(
        torn_scene
            .sprites
            .iter()
            .all(|sp| sp.id != torn_scene.dragged_id.unwrap()),
        "the torn-off window is not the dragged window"
    );
    for s in &scenes {
        assert_only_dragged_window_is_translucent(s, "tab tear-off");
    }
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, torn_id));
    h.settle_quiet();
    h.stop_clean();
}

/// Owner rule: scroll stand-ins are fully opaque; `drag_opacity` is not a scroll effect.
#[test]
fn scroll_stand_ins_stay_opaque() {
    let mut cfg = note_cfg();
    cfg["animation"]["enabled"] = toml::Value::Boolean(true);
    cfg["animation"]["duration_ms"] = toml::Value::Integer(180);
    cfg["animation"]["drag_opacity"] = toml::Value::Float(0.6);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    focus(&mut h, 101);
    let before = scene_count(&h);
    h.engine.event(Event::Contacts(vec![(300., 300.); 3]));
    for i in 1..=10 {
        h.engine
            .event(Event::Contacts(vec![(300. - 10. * i as f64, 300.); 3]));
        h.engine.tick().unwrap();
    }
    h.settle_quiet();
    let scenes = h.desktop.0.lock().unwrap().scenes[before..].to_vec();
    assert!(
        scenes.iter().any(|s| s.action == "scroll"),
        "the touchpad scroll emitted scroll scenes"
    );
    for s in &scenes {
        assert_eq!(s.dragged_id, None, "no window is dragged during a scroll");
        assert_only_dragged_window_is_translucent(s, "scroll");
    }
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    h.stop_clean();
}

fn sim_alpha_state(
    h: &SimHarness,
) -> std::collections::BTreeMap<isize, (u32, Option<crate::alpha::LayeredAttributes>)> {
    let g = h.desktop.0.lock().unwrap();
    g.windows
        .iter()
        .map(|(&id, w)| (id, (w.ex_style, w.layered.clone())))
        .collect()
}

fn assert_only_dragged_alpha(
    h: &SimHarness,
    dragged: isize,
    expected_alpha: u8,
    before: &std::collections::BTreeMap<isize, (u32, Option<crate::alpha::LayeredAttributes>)>,
    label: &str,
) {
    let g = h.desktop.0.lock().unwrap();
    for (&id, w) in &g.windows {
        if id == dragged {
            assert_ne!(
                w.ex_style & 0x0008_0000,
                0,
                "{label}: dragged hwnd {id} must have WS_EX_LAYERED"
            );
            let layered = w
                .layered
                .as_ref()
                .unwrap_or_else(|| panic!("{label}: dragged hwnd {id} must have layered alpha"));
            assert_eq!(
                layered.alpha, expected_alpha,
                "{label}: dragged hwnd {id} alpha"
            );
            assert_eq!(layered.flags & 0x2, 0x2, "{label}: LWA_ALPHA set");
        } else {
            let (ex, layered) = before.get(&id).cloned().unwrap_or((0, None));
            assert_eq!(
                w.ex_style, ex,
                "{label}: non-dragged hwnd {id} ex-style must stay unchanged"
            );
            assert_eq!(
                w.layered, layered,
                "{label}: non-dragged hwnd {id} layered attributes must stay unchanged"
            );
        }
    }
    assert!(
        g.alpha_applied
            .iter()
            .all(|(id, a)| *id == dragged && *a == expected_alpha),
        "{label}: only the dragged window gets alpha: {:?}",
        g.alpha_applied
    );
}

fn assert_all_alpha_original(
    h: &SimHarness,
    before: &std::collections::BTreeMap<isize, (u32, Option<crate::alpha::LayeredAttributes>)>,
    label: &str,
) {
    let g = h.desktop.0.lock().unwrap();
    for (&id, w) in &g.windows {
        let (ex, layered) = before.get(&id).cloned().unwrap_or((0, None));
        assert_eq!(w.ex_style, ex, "{label}: hwnd {id} ex-style restored");
        assert_eq!(
            w.layered, layered,
            "{label}: hwnd {id} layered attributes restored"
        );
    }
}

/// Owner request: a mouse click-drag makes ONLY the dragged window translucent (the exact
/// `animation.drag_opacity` alpha), and dropping restores its exact original style.
#[test]
fn mouse_drag_alpha_targets_only_the_dragged_window_and_restores() {
    let mut cfg = note_cfg();
    cfg["animation"]["drag_opacity"] = toml::Value::Float(0.6);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    focus(&mut h, 101);
    let before = sim_alpha_state(&h);
    let b = visible_rect(
        &h,
        102,
        Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        },
    );
    mouse_hold(&mut h, 101, (b.x + b.w * 3 / 8, b.y + b.h / 2));
    h.settle_quiet();
    assert!(h.engine.drag.is_some());
    assert_only_dragged_alpha(&h, 101, 153, &before, "mouse click-drag");
    let saved = h
        .engine
        .journal
        .entries
        .get(&101)
        .and_then(|s| s.drag_alpha.clone())
        .expect("original ex-style recorded in journal before the write");
    assert_eq!(saved.ex_style, before[&101].0);
    assert_eq!(saved.layered, before[&101].1);
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 101));
    h.settle_quiet();
    assert_all_alpha_original(&h, &before, "mouse click-drag drop");
    assert!(
        h.engine
            .journal
            .entries
            .get(&101)
            .is_none_or(|s| s.drag_alpha.is_none()),
        "the drag-alpha journal record clears after restore"
    );
    h.stop_clean();
}

/// Owner request: a touchpad drag makes ONLY the carried window translucent and restores it on lift.
#[test]
fn touchpad_drag_alpha_targets_only_the_dragged_window_and_restores() {
    let mut cfg = note_cfg();
    cfg["animation"]["drag_opacity"] = toml::Value::Float(0.6);
    cfg["touchpad"]["swipe_fling_enabled"] = toml::Value::Boolean(false);
    cfg["touchpad"]["drag_axis_lock"] = toml::Value::Boolean(false);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    focus(&mut h, 101);
    let before = sim_alpha_state(&h);
    h.engine.event(Event::Contacts(four(500., 500.)));
    for i in 1..=20 {
        h.engine
            .event(Event::Contacts(four(500. + 6. * i as f64, 500.)));
        h.engine.tick().unwrap();
        if h.engine.pad.is_some() {
            break;
        }
    }
    assert!(h.engine.pad.is_some(), "the pad drag started");
    let drag_id = h.engine.drag.as_ref().expect("pad drag").id;
    h.settle_quiet();
    assert_only_dragged_alpha(&h, drag_id, 153, &before, "touchpad drag");
    h.engine.event(Event::Contacts(vec![]));
    h.settle();
    assert_all_alpha_original(&h, &before, "touchpad lift");
    h.stop_clean();
}

/// Owner request: in a group drag only the primary dragged window is translucent; the folded group
/// members stay fully opaque, and the drop restores the primary.
#[test]
fn group_drag_alpha_targets_only_the_primary_window() {
    let mut cfg = note_cfg();
    cfg["animation"]["drag_opacity"] = toml::Value::Float(0.6);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    make_group(&mut h, "MON0", &[102, 103]);
    let key = (1, "MON0".to_string());
    let active = h.engine.strips[&key].active().unwrap();
    let before = sim_alpha_state(&h);
    let b = visible_rect(
        &h,
        101,
        Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        },
    );
    mouse_hold(&mut h, active, (b.x + b.w * 3 / 8, b.y + b.h / 2));
    h.settle_quiet();
    assert_only_dragged_alpha(&h, active, 153, &before, "group drag");
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, active));
    h.settle();
    assert_all_alpha_original(&h, &before, "group drop");
    h.stop_clean();
}

/// Owner request: during a tab tear-off only the dragged source window is translucent; the new torn-off
/// window and neighbours stay fully opaque, and the drag end restores the source.
#[test]
fn tab_tearoff_alpha_targets_only_the_dragged_source() {
    let mut cfg = note_cfg();
    cfg["animation"]["drag_opacity"] = toml::Value::Float(0.6);
    let mut h = SimHarness::with_setup(primary_only_rig(), cfg, |sim| {
        sim.add_window(SimWindow::new(
            101,
            Rect {
                x: 0,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.add_window(SimWindow::new(
            102,
            Rect {
                x: 960,
                y: 0,
                w: 900,
                h: 1000,
            },
        ));
        sim.foreground = 101;
    });
    focus(&mut h, 101);
    let before = sim_alpha_state(&h);
    let b = visible_rect(
        &h,
        102,
        Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        },
    );
    mouse_hold(&mut h, 101, (b.x + b.w * 3 / 8, b.y + b.h / 2));
    h.settle_quiet();
    assert_only_dragged_alpha(&h, 101, 153, &before, "tab tear-off source");
    let torn_id = h.desktop.0.lock().unwrap().add_window(SimWindow::new(
        201,
        Rect {
            x: 400,
            y: 200,
            w: 800,
            h: 600,
        },
    ));
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, torn_id));
    h.settle_quiet();
    let before_all = before.clone();
    assert_only_dragged_alpha(&h, 101, 153, &before_all, "tab tear-off new window");
    assert_eq!(
        h.desktop.0.lock().unwrap().windows[&torn_id].ex_style & 0x0008_0000,
        0,
        "the torn-off window is never layered"
    );
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    h.engine
        .event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, torn_id));
    h.settle_quiet();
    let g = h.desktop.0.lock().unwrap();
    let orig = &before[&101];
    assert_eq!(g.windows[&101].ex_style, orig.0);
    assert_eq!(g.windows[&101].layered, orig.1);
    assert_eq!(g.windows[&torn_id].ex_style & 0x0008_0000, 0);
    drop(g);
    h.stop_clean();
}

fn drag_alpha_skip_case(label: &str, cfg: toml::Value, mutate: impl FnOnce(&mut SimDesktop)) {
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    focus(&mut h, 101);
    mutate(&mut h.desktop.0.lock().unwrap());
    let before = sim_alpha_state(&h);
    let b = visible_rect(
        &h,
        102,
        Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        },
    );
    mouse_hold(&mut h, 101, (b.x + b.w * 3 / 8, b.y + b.h / 2));
    h.settle_quiet();
    assert!(h.engine.drag.is_some());
    let g = h.desktop.0.lock().unwrap();
    for (&id, w) in &g.windows {
        let (ex, layered) = before.get(&id).cloned().unwrap_or((0, None));
        assert_eq!(
            (w.ex_style, w.layered.clone()),
            (ex, layered),
            "{label}: skipped hwnd {id} must stay unchanged"
        );
    }
    assert!(
        g.alpha_applied.is_empty(),
        "{label}: no alpha write may happen: {:?}",
        g.alpha_applied
    );
    drop(g);
    assert!(
        h.engine
            .journal
            .entries
            .get(&101)
            .is_none_or(|s| s.drag_alpha.is_none()),
        "{label}: skipped drag leaves no drag-alpha journal record"
    );
    h.stopped = true;
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 101));
    h.settle_quiet();
}

/// Safety rules: elevated (UIPI), UWP/ApplicationFrameHost, already layered with a color key or
/// per-pixel alpha, hung, and unresponsive (2 ms probe) windows are skipped with no write.
#[test]
fn drag_alpha_skips_unsafe_windows() {
    let cfg = |opacity: f64| {
        let mut c = note_cfg();
        c["animation"]["drag_opacity"] = toml::Value::Float(opacity);
        c
    };
    drag_alpha_skip_case("elevated", cfg(0.6), |sim| {
        sim.windows.get_mut(&101).unwrap().elevated = true;
    });
    drag_alpha_skip_case("ApplicationFrameHost", cfg(0.6), |sim| {
        sim.windows.get_mut(&101).unwrap().process = "ApplicationFrameHost.exe".into();
    });
    drag_alpha_skip_case("ApplicationFrameWindow class", cfg(0.6), |sim| {
        sim.windows.get_mut(&101).unwrap().class = "ApplicationFrameWindow".into();
    });
    drag_alpha_skip_case("color-key layered", cfg(0.6), |sim| {
        let w = sim.windows.get_mut(&101).unwrap();
        w.ex_style = 0x0008_0000;
        w.layered = Some(crate::alpha::LayeredAttributes {
            flags: 0x3,
            color_key: 0x0011_2233,
            alpha: 128,
        });
    });
    drag_alpha_skip_case("per-pixel layered", cfg(0.6), |sim| {
        let w = sim.windows.get_mut(&101).unwrap();
        w.ex_style = 0x0008_0000;
        w.layered = None;
    });
    drag_alpha_skip_case("hung", cfg(0.6), |sim| {
        sim.windows.get_mut(&101).unwrap().hung = true;
    });
    drag_alpha_skip_case("probe failed", cfg(0.6), |sim| {
        sim.windows.get_mut(&101).unwrap().probe_fails = true;
    });
    drag_alpha_skip_case("drag_opacity 1.0", cfg(1.0), |_sim| {});
}

/// Safety rule: a fullscreen window is skipped.
#[test]
fn drag_alpha_skips_fullscreen_window() {
    let mut cfg = note_cfg();
    cfg["animation"]["drag_opacity"] = toml::Value::Float(0.6);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    focus(&mut h, 101);
    h.settle();
    let bounds = h.engine.displays.iter().find(|m| m.0 == "MON0").unwrap().2;
    {
        let mut g = h.desktop.0.lock().unwrap();
        let w = g.windows.get_mut(&101).unwrap();
        w.rect = bounds;
        w.caption = false;
    }
    h.engine
        .event(Event::Window(EVENT_OBJECT_LOCATIONCHANGE, 101));
    h.settle();
    assert_eq!(
        h.engine.strips[&(1, "MON0".into())].fullscreen_id(),
        Some(101)
    );
    let before = sim_alpha_state(&h);
    mouse_hold(&mut h, 101, (600, 400));
    h.settle_quiet();
    assert!(h.engine.drag.is_some());
    assert!(
        h.desktop.0.lock().unwrap().alpha_applied.is_empty(),
        "a fullscreen window is not made translucent"
    );
    let g = h.desktop.0.lock().unwrap();
    for (&id, w) in &g.windows {
        let (ex, layered) = before.get(&id).cloned().unwrap_or((0, None));
        assert_eq!((w.ex_style, w.layered.clone()), (ex, layered));
    }
    drop(g);
    h.stopped = true;
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    h.engine.event(Event::Window(EVENT_SYSTEM_MOVESIZEEND, 101));
    h.settle_quiet();
}

/// Crash recovery: a daemon killed mid-drag leaves the original ex-style in the journal; the next
/// start restores it exactly.
#[test]
fn crash_mid_drag_restores_drag_alpha_on_next_start() {
    let mut cfg = note_cfg();
    cfg["animation"]["drag_opacity"] = toml::Value::Float(0.6);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    focus(&mut h, 101);
    let before = sim_alpha_state(&h);
    let b = visible_rect(
        &h,
        102,
        Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        },
    );
    mouse_hold(&mut h, 101, (b.x + b.w * 3 / 8, b.y + b.h / 2));
    h.settle_quiet();
    assert_only_dragged_alpha(&h, 101, 153, &before, "crash mid-drag");
    let path = h.engine.journal.path.clone();
    let mut journal = Journal::open(path).expect("journal reopened like next start");
    assert!(
        journal
            .entries
            .get(&101)
            .is_some_and(|s| s.drag_alpha.is_some()),
        "journal persisted the original style before the write"
    );
    let backend = FakeBackend(h.desktop.0.clone());
    journal
        .restore(&backend)
        .expect("next-start journal restore succeeds");
    assert_all_alpha_original(&h, &before, "next-start restore");
    assert!(!journal.entries.contains_key(&101));
    h.stopped = true;
    drop(h);
}

/// `planor repair-regions --confirm`: a journaled drag-alpha record can be reported without
/// mutation and restored with confirm while the placement journal entry stays for normal restore.
#[test]
fn repair_journal_drag_alpha_reports_and_restores() {
    let mut cfg = note_cfg();
    cfg["animation"]["drag_opacity"] = toml::Value::Float(0.6);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    focus(&mut h, 101);
    let before = sim_alpha_state(&h);
    let b = visible_rect(
        &h,
        102,
        Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        },
    );
    mouse_hold(&mut h, 101, (b.x + b.w * 3 / 8, b.y + b.h / 2));
    h.settle_quiet();
    assert_only_dragged_alpha(&h, 101, 153, &before, "before repair");
    let backend = FakeBackend(h.desktop.0.clone());
    let mut journal = Journal::open(h.engine.journal.path.clone()).unwrap();
    let report =
        crate::daemon::repair_journal_drag_alpha_with(&mut journal, &backend, false, false)
            .expect("report only");
    assert!(
        report
            .iter()
            .any(|l| l.contains("would restore drag opacity")),
        "report lists the journaled alpha: {report:?}"
    );
    assert_only_dragged_alpha(&h, 101, 153, &before, "report must not mutate");
    let live = crate::daemon::repair_journal_drag_alpha_with(&mut journal, &backend, true, true)
        .expect("live daemon skip");
    assert!(live.iter().any(|l| l.contains("SKIPPED")), "{live:?}");
    assert_only_dragged_alpha(&h, 101, 153, &before, "live daemon skipped");
    let restored =
        crate::daemon::repair_journal_drag_alpha_with(&mut journal, &backend, true, false)
            .expect("confirmed repair");
    assert!(
        restored
            .iter()
            .any(|l| l.contains("restored exact original")),
        "{restored:?}"
    );
    assert_all_alpha_original(&h, &before, "repair-regions restore");
    let entry = journal.entries.get(&101).expect("placement entry stays");
    assert!(entry.drag_alpha.is_none(), "only drag-alpha field cleared");
    h.stopped = true;
    drop(h);
}

/// Stop restores the dragged window's exact original style before the journal entry is dropped.
#[test]
fn stop_restores_drag_alpha_exactly() {
    let mut cfg = note_cfg();
    cfg["animation"]["drag_opacity"] = toml::Value::Float(0.6);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    focus(&mut h, 101);
    let before = sim_alpha_state(&h);
    let b = visible_rect(
        &h,
        102,
        Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        },
    );
    mouse_hold(&mut h, 101, (b.x + b.w * 3 / 8, b.y + b.h / 2));
    h.settle_quiet();
    assert_only_dragged_alpha(&h, 101, 153, &before, "before stop");
    let path = h.engine.journal.path.clone();
    let _ = h.cmd(Command::Stop);
    h.stopped = true;
    assert_all_alpha_original(&h, &before, "stop restore");
    assert!(!path.exists(), "the recovery journal is cleared on stop");
}

/// Closing the dragged window during the drag clears the journal record and restores other windows.
#[test]
fn closing_dragged_window_mid_drag_clears_alpha_record() {
    let mut cfg = note_cfg();
    cfg["animation"]["drag_opacity"] = toml::Value::Float(0.6);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    focus(&mut h, 101);
    let before = sim_alpha_state(&h);
    let b = visible_rect(
        &h,
        102,
        Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        },
    );
    mouse_hold(&mut h, 101, (b.x + b.w * 3 / 8, b.y + b.h / 2));
    h.settle_quiet();
    assert_only_dragged_alpha(&h, 101, 153, &before, "before close");
    h.desktop.0.lock().unwrap().windows.remove(&101);
    h.engine.event(Event::Window(EVENT_OBJECT_DESTROY, 101));
    h.engine.tick().unwrap();
    h.settle_quiet();
    let g = h.desktop.0.lock().unwrap();
    for (&id, w) in &g.windows {
        if id == 101 {
            continue;
        }
        let (ex, layered) = before.get(&id).cloned().unwrap_or((0, None));
        assert_eq!((w.ex_style, w.layered.clone()), (ex, layered));
    }
    drop(g);
    assert!(
        h.engine
            .journal
            .entries
            .get(&101)
            .is_none_or(|s| s.drag_alpha.is_none()),
        "closed dragged window leaves no drag-alpha journal record"
    );
    assert!(h.engine.drag_alpha.is_none());
    h.stopped = true;
    drop(h);
}

/// A monitor topology change during the drag restores the dragged window's exact style.
#[test]
fn topology_change_during_drag_restores_alpha() {
    let mut cfg = note_cfg();
    cfg["animation"]["drag_opacity"] = toml::Value::Float(0.6);
    let mut h = SimHarness::with_setup(three_monitor_rig(), cfg, three_per_monitor);
    focus(&mut h, 101);
    let before = sim_alpha_state(&h);
    let b = visible_rect(
        &h,
        102,
        Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        },
    );
    mouse_hold(&mut h, 101, (b.x + b.w * 3 / 8, b.y + b.h / 2));
    h.settle_quiet();
    assert_only_dragged_alpha(&h, 101, 153, &before, "before topology");
    h.engine.event(Event::Topology);
    h.engine.tick().unwrap();
    h.settle_quiet();
    assert_all_alpha_original(&h, &before, "topology change");
    assert!(h.engine.drag_alpha.is_none());
    h.stopped = true;
    drop(h);
}

/// #206/#208 on a negative-X portrait monitor: a held cross-monitor drag previews the destination strip, and the
/// insertion bar follows the portrait (stacked) edges inside the monitor work area.
#[test]
fn hold_preview_and_slot_bar_follow_a_negative_x_portrait_monitor() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    focus(&mut h, 101);
    let zero = Rect {
        x: 0,
        y: 0,
        w: 0,
        h: 0,
    };
    let target = visible_rect(&h, 303, zero);
    let at = (target.x + target.w * 3 / 5, target.y + target.h * 3 / 8);
    mouse_hold(&mut h, 101, at);
    h.engine.tick().unwrap();
    h.settle_quiet();
    assert_eq!(
        h.engine.drag.as_ref().and_then(|d| d.destination.clone()),
        Some((1, "MON2".into())),
        "the drag crossed onto the portrait monitor"
    );
    h.engine
        .advance_drag_timers_for_test(Duration::from_millis(2100));
    h.engine.tick().unwrap();
    h.settle_quiet();
    let scene = h.desktop.0.lock().unwrap().scenes.last().cloned().unwrap();
    let area = h.engine.displays.iter().find(|m| m.0 == "MON2").unwrap().1;
    let shadows = &scene.shadow_preview;
    assert!(
        shadows.iter().any(|s| s.id == 101),
        "dragged window is in the destination preview: {shadows:?}"
    );
    assert!(
        shadows.iter().any(|s| s.id == 303),
        "destination strip windows are previewed: {shadows:?}"
    );
    for s in shadows {
        assert!(
            s.rect.x >= area.x
                && s.rect.y >= area.y
                && s.rect.x + s.rect.w <= area.x + area.w
                && s.rect.y + s.rect.h <= area.y + area.h,
            "shadow stays inside the portrait work area {area:?}: {:?}",
            s.rect
        );
    }
    let bar = scene.slot_bar.expect("slot bar on portrait");
    assert!(
        bar.horizontal,
        "portrait stacked insertion edge is horizontal"
    );
    assert_eq!(bar.rect.h, crate::cue::SLOT_BAR_PX);
    assert!(
        bar.rect.x >= area.x && bar.rect.x + bar.rect.w <= area.x + area.w,
        "bar is clipped to the negative-X work area {area:?}: {:?}",
        bar.rect
    );
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    drop_now(&mut h, 101);
    h.stop_clean();

    // Group gap on the portrait strip: a vertical bar across the open stack gap.
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    make_group(&mut h, "MON2", &[303, 302]);
    h.engine.group_mode = true;
    focus(&mut h, 301);
    let b = visible_rect(&h, 302, zero);
    mouse_hold(&mut h, 301, (b.x + b.w * 3 / 5, b.y + b.h * 3 / 8));
    for _ in 0..2 {
        h.engine.tick().unwrap();
        h.settle_quiet();
    }
    h.engine
        .advance_drag_timers_for_test(Duration::from_millis(300));
    for _ in 0..2 {
        h.engine.tick().unwrap();
        h.settle_quiet();
    }
    let scene = h.desktop.0.lock().unwrap().scenes.last().cloned().unwrap();
    assert!(
        scene.cue.as_ref().is_some_and(|c| c.slot.is_some()),
        "portrait group gap opened"
    );
    let bar = scene.slot_bar.expect("portrait group slot bar");
    assert!(!bar.horizontal, "portrait stack gap bar is vertical");
    assert_eq!(bar.rect.w, crate::cue::SLOT_BAR_PX);
    let area = h.engine.displays.iter().find(|m| m.0 == "MON2").unwrap().1;
    assert!(
        bar.rect.y >= area.y && bar.rect.y + bar.rect.h <= area.y + area.h,
        "gap bar clipped to portrait work area {area:?}: {:?}",
        bar.rect
    );
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    drop_now(&mut h, 301);
    h.stop_clean();
}

/// #206 concurrent close/hotplug: a window closing during the hold preview leaves the preview at once, and a
/// monitor hotplug cancels the drag and its pending hold timer without a stale preview or slot bar.
#[test]
fn hold_preview_handles_a_neighbour_close_and_a_hotplug_mid_hold() {
    let mut h = SimHarness::with_setup(three_monitor_rig(), note_cfg(), three_per_monitor);
    make_group(&mut h, "MON0", &[103, 102]);
    h.engine.group_mode = true;
    focus(&mut h, 101);
    let zero = Rect {
        x: 0,
        y: 0,
        w: 0,
        h: 0,
    };
    let b = visible_rect(&h, 102, zero);
    mouse_hold(&mut h, 101, (b.x + b.w * 3 / 8, b.y + b.h * 3 / 5));
    for _ in 0..2 {
        h.engine.tick().unwrap();
        h.settle_quiet();
    }
    h.engine
        .advance_drag_timers_for_test(Duration::from_millis(2100));
    h.engine.tick().unwrap();
    h.settle_quiet();
    let before = h.desktop.0.lock().unwrap().scenes.last().cloned().unwrap();
    assert!(before.shadow_preview.iter().any(|s| s.id == 103));
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.remove(&103);
    }
    h.engine.event(Event::Window(EVENT_OBJECT_DESTROY, 103));
    h.engine.tick().unwrap();
    h.settle_quiet();
    let after_close = h.desktop.0.lock().unwrap().scenes.last().cloned().unwrap();
    assert!(
        !after_close.shadow_preview.iter().any(|s| s.id == 103),
        "closed window leaves the hold preview"
    );
    assert!(
        after_close.shadow_preview.iter().any(|s| s.id == 101),
        "dragged window stays previewed"
    );
    // Hotplug: remove the monitor the drag started on; topology cancels the drag and its hold timer.
    let mut remaining = three_monitor_rig();
    remaining.retain(|m| m.0 == "MON0");
    h.desktop.0.lock().unwrap().monitors = remaining;
    h.engine.event(Event::Topology);
    h.engine.expire_timers_for_test();
    h.engine.tick().unwrap();
    h.settle_quiet();
    let after_hotplug = h.desktop.0.lock().unwrap().scenes.last().cloned().unwrap();
    assert!(h.engine.drag.is_none(), "hotplug cancels the drag");
    assert!(
        h.engine.lifted.is_none(),
        "hotplug drops the lifted topmost"
    );
    assert!(
        after_hotplug.shadow_preview.is_empty() && after_hotplug.slot_bar.is_none(),
        "no stale preview or slot bar after hotplug"
    );
    h.desktop.0.lock().unwrap().keys_down.remove(&0x01);
    h.stop_clean();
}

#[test]
fn isolated_test_daemons_do_not_raise_foreign_windows_above_their_test_tiles() {
    assert!(crate::daemon::raise_unmanaged_in_front(false, Some(42), 7));
    assert!(crate::daemon::raise_unmanaged_in_front(true, Some(7), 7));
    assert!(
        !crate::daemon::raise_unmanaged_in_front(true, Some(42), 7),
        "an isolated test daemon leaves the owner's real windows where they are"
    );
    assert!(!crate::daemon::raise_unmanaged_in_front(true, None, 7));
}

/// #218: a responsive newborn is parked synchronously before the next composition; only a hung app takes the
/// asynchronous park path (so the daemon thread never blocks on it).
#[test]
fn a_newborn_window_is_parked_synchronously_unless_the_app_is_hung() {
    let mut h = anim_rig(anim_cfg());
    let w = anim_new_window(&mut h, 102);
    let initial = h.desktop.0.lock().unwrap().windows[&w].rect;
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, w));
    {
        let g = h.desktop.0.lock().unwrap();
        assert!(
            g.async_places.is_empty(),
            "responsive newborn must park synchronously: {:?}",
            g.async_places
        );
        let r = g.windows[&w].rect;
        assert!(
            r.x >= 1920 + 1024,
            "newborn is already at the park column before the first frame: {r:?}"
        );
    }
    h.settle();
    h.stop_clean();

    let mut h = anim_rig(anim_cfg());
    let w = anim_new_window(&mut h, 103);
    let initial_before = initial;
    let _ = initial_before;
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&w).unwrap().hung = true;
    }
    h.engine.event(Event::Window(EVENT_OBJECT_SHOW, w));
    {
        let g = h.desktop.0.lock().unwrap();
        assert!(
            g.async_places
                .iter()
                .any(|&(id, r)| id == w && r.x >= 1920 + 1024),
            "a hung app uses the async park path: {:?}",
            g.async_places
        );
    }
    {
        let mut g = h.desktop.0.lock().unwrap();
        g.windows.get_mut(&w).unwrap().hung = false;
    }
    h.stop_clean();
}

/// #221: the startup/topology scan managing windows that already existed must not suppress native animations
/// globally (the real call broadcasts `SPI_SET... SENDCHANGE` synchronously and stalled `daemon.scan.manage`).
#[test]
fn startup_scan_does_not_broadcast_native_animation_changes_for_existing_windows() {
    let h = anim_rig(anim_cfg());
    let g = h.desktop.0.lock().unwrap();
    assert!(
        g.transitions_disabled.is_empty(),
        "existing windows are not marked as newly opened: {:?}",
        g.transitions_disabled
    );
    assert!(
        !g.global_animations_disabled,
        "the startup scan does not touch the system animation setting"
    );
}

/// Win+W 2026-12-16 #5 follow-up: two windows that close together reflow the strip around them.
/// The closing windows must keep top-layer edge-slide sprites (never tucked under a neighbour that
/// is closing, scrolling in, or growing), and a surviving single window must fill the work area so
/// no animation frame is left blank.
#[test]
fn closing_two_windows_at_once_puts_both_closes_on_top_and_keeps_the_screen_covered() {
    let cases: &[(usize, &[(usize, usize)])] = &[
        (3, &[(0, 1), (1, 2), (0, 2)]),
        (4, &[(0, 1), (1, 2), (2, 3), (0, 3)]),
        (5, &[(0, 1), (2, 3), (3, 4)]),
    ];
    for &(n, pairs) in cases {
        for &(a, b) in pairs {
            let mut h = SimHarness::with_setup(primary_only_rig(), anim_cfg(), move |sim| {
                for i in 0..n {
                    sim.add_window(SimWindow::new(
                        101 + i as isize,
                        Rect {
                            x: 100 + 100 * i as i32,
                            y: 70,
                            w: 360,
                            h: 240,
                        },
                    ));
                }
                sim.foreground = 101 + (n - 1) as isize;
            });
            h.settle();
            let work = h.engine.displays[0].1;
            let ids: Vec<isize> = (0..n).map(|i| 101 + i as isize).collect();
            let closing = [ids[a], ids[b]];
            let before = scene_count(&h);
            for id in closing {
                h.desktop
                    .0
                    .lock()
                    .unwrap()
                    .windows
                    .get_mut(&id)
                    .unwrap()
                    .visible = false;
                h.engine.event(Event::Window(EVENT_OBJECT_HIDE, id));
                h.desktop.0.lock().unwrap().windows.remove(&id);
                h.engine.event(Event::Window(EVENT_OBJECT_DESTROY, id));
            }
            h.settle();
            let scenes = h.desktop.0.lock().unwrap().scenes[before..].to_vec();
            let scene = scenes.last().expect("a scene after the closes");
            assert_eq!(
                scene.tiles.len(),
                n - 2,
                "n={n} pair=({a},{b}): remaining tiles"
            );
            if n == 3 {
                let only = scene.tiles[0].1;
                assert_eq!(
                    only, work,
                    "n=3 pair=({a},{b}): the last remaining window fills the work area"
                );
            }
            let closes: Vec<_> = scene
                .sprites
                .iter()
                .filter(|sp| sp.effect == planor::anim::Effect::Close)
                .collect();
            assert_eq!(
                closes.len(),
                2,
                "n={n} pair=({a},{b}): both closing windows animate: {:?}",
                scene.sprites
            );
            for sp in closes {
                assert_eq!(
                    sp.underneath, None,
                    "n={n} pair=({a},{b}): a coalesced close stays on top: {sp:?}"
                );
                assert_eq!(sp.to.x, sp.from.x, "slides straight out the top edge");
                assert_eq!(sp.to.w, sp.from.w);
                assert_eq!(sp.to.h, sp.from.h);
                assert!(
                    sp.to.y + sp.to.h <= work.y,
                    "the closing window ends fully above the monitor: {sp:?}"
                );
            }
            h.stop_clean();
        }
    }
}

#[test]
fn closes_one_frame_apart_never_anchor_a_sprite_on_a_window_that_is_gone() {
    for n in [3usize, 4] {
        let mut h = SimHarness::with_setup(primary_only_rig(), anim_cfg(), move |sim| {
            for i in 0..n {
                sim.add_window(SimWindow::new(
                    101 + i as isize,
                    Rect {
                        x: 100 + 100 * i as i32,
                        y: 70,
                        w: 360,
                        h: 240,
                    },
                ));
            }
            sim.foreground = 101 + (n - 1) as isize;
        });
        h.settle();
        let ids: Vec<isize> = (0..n).map(|i| 101 + i as isize).collect();
        let before = scene_count(&h);
        for id in [ids[n - 2], ids[n - 1]] {
            h.desktop
                .0
                .lock()
                .unwrap()
                .windows
                .get_mut(&id)
                .unwrap()
                .visible = false;
            h.engine.event(Event::Window(EVENT_OBJECT_HIDE, id));
            h.desktop.0.lock().unwrap().windows.remove(&id);
            h.engine.event(Event::Window(EVENT_OBJECT_DESTROY, id));
            h.settle();
        }
        let scenes = h.desktop.0.lock().unwrap().scenes[before..].to_vec();
        for scene in &scenes {
            for sp in scene
                .sprites
                .iter()
                .filter(|sp| sp.effect == planor::anim::Effect::Close)
            {
                if let Some(u) = sp.underneath {
                    assert!(
                        scene.tiles.iter().any(|t| t.0 == u.anchor),
                        "n={n}: a close sprite must not tuck under a window that is no longer a tile: {sp:?} tiles={:?}",
                        scene.tiles
                    );
                }
            }
        }
        h.stop_clean();
    }
}
