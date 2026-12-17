use super::*;
use crate::backend::{Win32Backend, WindowBackend};
use std::collections::BTreeMap;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE, EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_SHOW,
    EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND,
    EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZESTART,
};
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub(crate) struct Saved {
    pub pid: u32,
    pub cookie: usize,
    pub flags: u32,
    pub show: u32,
    pub min: [i32; 2],
    pub max: [i32; 2],
    pub normal: [i32; 4],
    pub rect: [i32; 4],
    pub topmost: bool,
    /// Original ex-style/layered attributes recorded before the drag-window alpha write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drag_alpha: Option<crate::alpha::DragAlphaSaved>,
}
/// Longest the daemon thread waits for the renderer to acknowledge a clear or stop. The renderer can be blocked in a
/// placement call on a hung window; past this the daemon carries on (and `planor stop` still exits, #133).
pub(crate) const RENDERER_ACK_TIMEOUT: Duration = Duration::from_secs(3);

/// Outcome of capturing one window's recovery placement. `Pending` means the durable snapshot is
/// queued on the DB writer (or an earlier snapshot is still outstanding); the window must not be
/// managed or parked yet and the capture is retried on the next tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CaptureOutcome {
    Captured,
    Pending,
}

/// Hint in the `planor stop` reply when journal entries stay after a failed restore. A retained
/// window that still has a Planor hiding-region marker also names `planor repair-regions`.
fn retained_restore_hint(entries: &BTreeMap<isize, Saved>) -> String {
    let marked = entries
        .keys()
        .filter(|id| crate::region::has_parked_region(**id))
        .count();
    if marked > 0 {
        format!(
            "run `planor stop` again to retry; for {marked} marked window(s) run `planor repair-regions --confirm`"
        )
    } else {
        "run `planor stop` again to retry".to_string()
    }
}
pub(crate) struct Journal {
    pub path: PathBuf,
    pub entries: BTreeMap<isize, Saved>,
    defer_save: bool,
    dirty_save: bool,
}
impl Journal {
    pub(crate) fn open(path: PathBuf) -> Result<Self> {
        let entries = if path.extension().and_then(|e| e.to_str()) == Some("db") {
            let mut map = BTreeMap::new();
            for (hwnd, raw) in crate::db::recovery_load_all(&path)? {
                if let Ok(saved) = serde_json::from_str::<Saved>(&raw) {
                    map.insert(hwnd, saved);
                }
            }
            map
        } else {
            match fs::read(&path) {
                Ok(data) => serde_json::from_slice(&data)?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
                Err(e) => return Err(e.into()),
            }
        };
        Ok(Self {
            path,
            entries,
            defer_save: false,
            dirty_save: false,
        })
    }
    pub(crate) fn begin_batch(&mut self) {
        self.defer_save = true;
    }
    pub(crate) fn end_batch(&mut self) -> Result<()> {
        self.defer_save = false;
        if std::mem::take(&mut self.dirty_save) {
            self.save()?;
        }
        Ok(())
    }
    /// Force a durable save even inside a scan batch.
    pub(crate) fn save_durable(&mut self) -> Result<crate::db::RecoveryWrite> {
        let was_deferred = self.defer_save;
        self.defer_save = false;
        let saved = self.save();
        self.defer_save = was_deferred;
        saved
    }
    /// Record or clear a window's drag-window alpha original state and persist it durably BEFORE
    /// the first foreign style write. Rolls the in-memory field back on a persistence error.
    pub(crate) fn set_drag_alpha_record(
        &mut self,
        id: isize,
        drag_alpha: Option<crate::alpha::DragAlphaSaved>,
    ) -> Result<crate::db::RecoveryWrite> {
        let Some(entry) = self.entries.get_mut(&id) else {
            return Err("window has no recovery journal entry".into());
        };
        let previous = std::mem::replace(&mut entry.drag_alpha, drag_alpha);
        match self.save_durable() {
            Ok(write) => Ok(write),
            Err(e) => {
                if let Some(entry) = self.entries.get_mut(&id) {
                    entry.drag_alpha = previous;
                }
                Err(e)
            }
        }
    }
    pub(crate) fn save(&mut self) -> Result<crate::db::RecoveryWrite> {
        if self.defer_save {
            self.dirty_save = true;
            return Ok(crate::db::RecoveryWrite::Committed);
        }
        let _span = perf::SpanGuard::new(perf::SpanKind::DaemonJournal);
        if self.path.extension().and_then(|e| e.to_str()) == Some("db") {
            let rows: Vec<_> = self
                .entries
                .iter()
                .filter_map(|(&hwnd, s)| {
                    let raw = serde_json::to_string(s).ok()?;
                    let was_max = s.show == 3; // SW_SHOWMAXIMIZED
                    Some((
                        hwnd,
                        s.normal[0],
                        s.normal[1],
                        s.normal[2],
                        s.normal[3],
                        s.show as i32,
                        was_max,
                        None::<String>,
                        raw,
                    ))
                })
                .collect();
            match crate::db::recovery_replace_all_async(&self.path, rows) {
                Ok(write) => return Ok(write),
                Err(e) => {
                    crate::db::record_error(
                        "db_error",
                        "daemon::journal::save",
                        None,
                        None,
                        None,
                        format!("recovery journal persistence failed: {e}"),
                    );
                    return Err(e);
                }
            }
        }
        if self.entries.is_empty() {
            if self.path.exists() {
                fs::remove_file(&self.path)?
            }
            return Ok(crate::db::RecoveryWrite::Committed);
        }
        let tmp = self.path.with_extension("tmp");
        let f = File::create(&tmp)?;
        serde_json::to_writer(&f, &self.entries)?;
        // Atomic write+rename protects against daemon crash/kill; window HWNDs do not survive OS
        // reboot, so per-save FlushFileBuffers (10-21 ms) only stalls window-open events.
        drop(f);
        fs::rename(tmp, &self.path)?;
        Ok(crate::db::RecoveryWrite::Committed)
    }
    pub(crate) fn capture(
        &mut self,
        id: isize,
        backend: &impl WindowBackend,
    ) -> Result<CaptureOutcome> {
        if self
            .entries
            .get(&id)
            .is_some_and(|s| s.cookie == backend.get_recovery_cookie(id))
        {
            return Ok(CaptureOutcome::Captured);
        }
        let Some(info) = backend.get_window_placement(id) else {
            return Err("GetWindowPlacement / GetWindowRect failed".into());
        };
        // Reuse the cookie/entry of an unacknowledged pending capture for the same placement so
        // repeated ticks submit/confirm the SAME snapshot instead of generating a new cookie each
        // time and never converging.
        let existing_cookie = self
            .entries
            .get(&id)
            .filter(|s| {
                s.pid == info.pid
                    && s.flags == info.flags
                    && s.show == info.show
                    && s.min == info.min
                    && s.max == info.max
                    && s.normal == info.normal
                    && s.rect == info.rect
                    && s.topmost == info.topmost
            })
            .map(|s| s.cookie);
        let cookie = existing_cookie.unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as usize)
                .unwrap_or(0)
                | 1
        });
        let previous = self.entries.insert(
            id,
            Saved {
                pid: info.pid,
                cookie,
                flags: info.flags,
                show: info.show,
                min: info.min,
                max: info.max,
                normal: info.normal,
                rect: info.rect,
                topmost: info.topmost,
                drag_alpha: None,
            },
        );
        // Capture must be durable before the first park of this window: force the write even
        // inside a scan batch. Pending is not an error: keep the entry in memory without setting
        // the backend cookie, and retry on the next tick. On persistence error roll back.
        let was_deferred = self.defer_save;
        self.defer_save = false;
        let saved = self.save();
        self.defer_save = was_deferred;
        let write = match saved {
            Ok(write) => write,
            Err(e) => {
                match previous {
                    Some(prev) => {
                        self.entries.insert(id, prev);
                    }
                    None => {
                        self.entries.remove(&id);
                    }
                }
                return Err(e);
            }
        };
        if write == crate::db::RecoveryWrite::Pending {
            return Ok(CaptureOutcome::Pending);
        }
        if crate::db::writer_is_active() && crate::db::current_diag().eff_traces() {
            let (exe_path, is_elevated) = crate::db::query_process_debug_info(info.pid);
            let proc_name = backend.process_name(id);
            let (dpi, style, ex_style) = unsafe {
                use windows_sys::Win32::UI::{
                    HiDpi::GetDpiForWindow,
                    WindowsAndMessaging::{GWL_EXSTYLE, GWL_STYLE, GetWindowLongW},
                };
                let d = GetDpiForWindow(id as _);
                (
                    if d > 0 { Some(d) } else { None },
                    Some(GetWindowLongW(id as _, GWL_STYLE) as u32),
                    Some(GetWindowLongW(id as _, GWL_EXSTYLE) as u32),
                )
            };
            crate::db::emit(crate::db::DbEvent::WindowSeen(crate::db::WindowSeenRow {
                hwnd: id,
                pid: info.pid,
                process_name: proc_name,
                exe_path,
                window_class: String::new(),
                title: String::new(),
                is_elevated,
                is_cloaked: false,
                dpi,
                style,
                ex_style,
                min_w: Some(info.min[0]),
                min_h: Some(info.min[1]),
                max_w: Some(info.max[0]),
                max_h: Some(info.max[1]),
                rule_action: Some("tile".into()),
                qpc_us: crate::perf::qpc_us(),
            }));
        }
        backend.set_recovery_cookie(id, cookie)?;
        Ok(CaptureOutcome::Captured)
    }
    pub(crate) fn restore(&mut self, backend: &impl WindowBackend) -> Result<()> {
        self.defer_save = false;
        self.dirty_save = false;
        // Drop entries whose window is gone or whose identity changed.
        let valid: Vec<(isize, Saved)> = self
            .entries
            .iter()
            .filter(|&(&id, s)| {
                backend.get_window_pid(id) == Some(s.pid)
                    && backend.get_recovery_cookie(id) == s.cookie
            })
            .map(|(&id, s)| (id, s.clone()))
            .collect();
        let valid_ids: HashSet<isize> = valid.iter().map(|(id, _)| *id).collect();
        self.entries.retain(|id, _| valid_ids.contains(id));
        let refs: Vec<(isize, &Saved)> = valid.iter().map(|(id, s)| (*id, s)).collect();
        // One batched restore: fence all windows, request all clears at once, wait once with a
        // shared deadline, and restore placement only for confirmed windows.
        let results = backend.restore_window_batch(&refs);
        for ((id, _), ok) in valid.iter().zip(results) {
            if ok {
                backend.remove_recovery_cookie(*id);
                self.entries.remove(id);
            }
        }
        self.save()?;
        if self.entries.is_empty() {
            Ok(())
        } else {
            Err("window restoration incomplete; retained recovery journal".into())
        }
    }
}
use planor::{Gesture, Rect, Strip, Swipe};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug)]
pub(crate) struct HotCfg {
    pub gap_px: i32,
    pub first_pair_split: bool,
    pub default_tile_share: f64,
    pub peek_enabled: bool,
    pub peek_width_px: i32,
    pub stack_peek_px: Option<i32>,
    pub drag_edge_scroll_percent: i32,
    pub spawn_on_cursor_monitor: bool,
    pub focus_follows_mouse: bool,
    pub warp_cursor_to_focused: bool,
    pub reveal_on_focus: bool,
    #[allow(dead_code)]
    pub drag_stack_modifier_vk: i32,
    #[allow(dead_code)] // legacy: the cue card that showed the key name was retired
    pub drag_stack_modifier_name: &'static str,
    pub border_width_px: f32,
    pub border_radius_px: f32,
    pub focused_color: Option<u32>,
    pub stacked_color: Option<u32>,
    pub pinned_color: Option<u32>,
    pub disable_window_shadows: bool,
    /// Legacy drop-target highlight colour: no longer drawn (#112); kept so tests can assert it never appears.
    #[allow(dead_code)]
    pub anim_enabled: bool,
    pub anim_duration_ms: u64,
    pub anim_spring: bool,
    pub anim_placeholder: bool,
    pub anim_scroll: bool,
    pub anim_open_close: bool,
    pub anim_resize: bool,
    pub anim_drag_reflow: bool,
    pub anim_stack_switch: bool,
    /// `[animation] native_replacement`: Planor draws open, close, minimize and full-screen animations itself
    /// and switches the native Windows ones off. Needs `anim_enabled` as well.
    pub anim_native_replacement: bool,
    pub anim_minimize: bool,
    pub anim_fullscreen: bool,
    pub anim_follow_reduced_motion: bool,
    /// `animation.reduced_motion_scope`: "all" (the default, also for an unknown value) also stops the slides and the scroll
    /// animation under reduced motion; "effects" stops only the window effects.
    pub anim_reduced_motion_all: bool,
    /// `animation.drag_opacity`: opacity of the dragged window alone (0.2..1); every other window stays opaque.
    pub drag_opacity: f32,
    /// `animation.hold_preview_ms`: stationary drag hold time that opens the live stack shadow preview.
    pub hold_preview_ms: u64,
    pub three_finger_enabled: bool,
    pub axis_lock_deadzone: f64,
    pub swipe_step_px: f64,
    pub swipe_natural_direction: bool,
    pub swipe_scroll_gain: f64,
    pub swipe_inertia: bool,
    pub scroll_autofocus: bool,
    pub swipe_drag_gain: f64,
    pub swipe_drag_accel: f64,
    pub drag_axis_lock: bool,
    pub swipe_fling_enabled: bool,
    pub swipe_fling_speed: f64,
    pub win_wheel_step_px: f64,
}

/// Fill and outline of the drop box: distinct from the focus (blue), stack (mauve) and pin (amber) borders.
pub(crate) const DROP_BOX_RGB: u32 = 0xA855F7;

fn parse_hex_color(v: &toml::Value) -> Option<u32> {
    v.as_str()
        .and_then(|s| u32::from_str_radix(s.trim_start_matches('#'), 16).ok())
}

/// A config table, or an empty one when the section is absent (toml indexing panics on a missing key).
fn cfg_get<'a>(cfg: &'a toml::Value, name: &str) -> &'a toml::Value {
    static EMPTY: std::sync::LazyLock<toml::Value> =
        std::sync::LazyLock::new(|| toml::Value::Table(toml::map::Map::new()));
    cfg.get(name).unwrap_or(&EMPTY)
}

impl HotCfg {
    pub(crate) fn from_toml(cfg: &toml::Value) -> Self {
        let layout = cfg_get(cfg, "layout");
        let borders = cfg_get(cfg, "borders");
        let animation = cfg_get(cfg, "animation");
        let touchpad = cfg_get(cfg, "touchpad");
        let mouse = cfg_get(cfg, "mouse");
        let borders_enabled = cfg_get(borders, "enabled").as_bool() == Some(true);
        let color = |k: &str| {
            if borders_enabled {
                parse_hex_color(cfg_get(borders, k))
            } else {
                None
            }
        };
        Self {
            gap_px: cfg_get(layout, "gap_px").as_integer().unwrap_or(6) as i32,
            first_pair_split: cfg_get(layout, "first_pair_split")
                .as_bool()
                .unwrap_or(true),
            default_tile_share: cfg_get(layout, "default_tile_share")
                .as_float()
                .unwrap_or(0.5),
            peek_enabled: cfg_get(layout, "peek_enabled").as_bool() == Some(true),
            peek_width_px: cfg_get(layout, "peek_width_px").as_integer().unwrap_or(48) as i32,
            stack_peek_px: cfg_get(layout, "stack_peek_px")
                .as_integer()
                .map(|v| v as i32),
            drag_edge_scroll_percent: cfg_get(layout, "drag_edge_scroll_percent")
                .as_integer()
                .unwrap_or(10)
                .clamp(0, 40) as i32,
            spawn_on_cursor_monitor: cfg_get(layout, "spawn_on_cursor_monitor").as_bool()
                == Some(true),
            focus_follows_mouse: cfg_get(layout, "focus_follows_mouse").as_bool() == Some(true),
            warp_cursor_to_focused: cfg_get(layout, "warp_cursor_to_focused").as_bool()
                == Some(true),
            reveal_on_focus: cfg_get(layout, "reveal_on_focus").as_bool() != Some(false),
            drag_stack_modifier_vk: match cfg_get(layout, "drag_stack_modifier").as_str() {
                Some("Ctrl") => 17,
                Some("Alt") => 18,
                _ => 16,
            },
            drag_stack_modifier_name: match cfg_get(layout, "drag_stack_modifier").as_str() {
                Some("Ctrl") => "Ctrl",
                Some("Alt") => "Alt",
                _ => "Shift",
            },
            border_width_px: cfg_get(borders, "width_px").as_integer().unwrap_or(2) as f32,
            border_radius_px: cfg_get(borders, "corner_radius_px")
                .as_integer()
                .unwrap_or(8) as f32,
            focused_color: color("focused_color"),
            stacked_color: color("stacked_color"),
            pinned_color: color("pinned_color"),
            disable_window_shadows: cfg_get(borders, "disable_window_shadows").as_bool()
                != Some(false),
            anim_enabled: cfg_get(animation, "enabled").as_bool() == Some(true),
            anim_duration_ms: cfg_get(animation, "duration_ms")
                .as_integer()
                .unwrap_or(180) as u64,
            anim_spring: cfg_get(animation, "curve").as_str() == Some("spring"),
            anim_placeholder: cfg_get(animation, "placeholder").as_bool() != Some(false),
            anim_scroll: cfg_get(animation, "scroll").as_bool() == Some(true),
            anim_open_close: cfg_get(animation, "open_close").as_bool() == Some(true),
            anim_resize: cfg_get(animation, "resize").as_bool() == Some(true),
            anim_drag_reflow: cfg_get(animation, "drag_reflow").as_bool() == Some(true),
            anim_stack_switch: cfg_get(animation, "stack_switch").as_bool() == Some(true),
            anim_native_replacement: cfg_get(animation, "native_replacement").as_bool()
                != Some(false),
            anim_minimize: cfg_get(animation, "minimize").as_bool() != Some(false),
            anim_fullscreen: cfg_get(animation, "fullscreen").as_bool() != Some(false),
            anim_follow_reduced_motion: cfg_get(animation, "follow_reduced_motion").as_bool()
                != Some(false),
            anim_reduced_motion_all: cfg_get(animation, "reduced_motion_scope").as_str()
                != Some("effects"),
            drag_opacity: cfg_get(animation, "drag_opacity")
                .as_float()
                .unwrap_or(0.85)
                .clamp(0.2, 1.0) as f32,
            hold_preview_ms: cfg_get(animation, "hold_preview_ms")
                .as_integer()
                .unwrap_or(2000)
                .clamp(0, 10000) as u64,
            three_finger_enabled: cfg_get(touchpad, "three_finger_enabled").as_bool() == Some(true),
            axis_lock_deadzone: cfg_get(touchpad, "axis_lock_deadzone")
                .as_integer()
                .unwrap_or(12) as f64,
            swipe_step_px: cfg_get(touchpad, "swipe_step_px")
                .as_integer()
                .unwrap_or(60) as f64,
            swipe_natural_direction: cfg_get(touchpad, "swipe_natural_direction").as_bool()
                == Some(true),
            swipe_scroll_gain: cfg_get(touchpad, "swipe_scroll_gain")
                .as_float()
                .unwrap_or(1.),
            swipe_inertia: cfg_get(touchpad, "swipe_inertia").as_bool() == Some(true),
            scroll_autofocus: cfg_get(touchpad, "scroll_autofocus").as_bool() == Some(true),
            swipe_drag_gain: cfg_get(touchpad, "swipe_drag_gain")
                .as_float()
                .unwrap_or(1.),
            swipe_drag_accel: cfg_get(touchpad, "swipe_drag_accel")
                .as_float()
                .unwrap_or(0.),
            drag_axis_lock: cfg_get(touchpad, "drag_axis_lock").as_bool() != Some(false),
            swipe_fling_enabled: cfg_get(touchpad, "swipe_fling_enabled").as_bool() == Some(true),
            swipe_fling_speed: cfg_get(touchpad, "swipe_fling_speed")
                .as_integer()
                .unwrap_or(900) as f64,
            win_wheel_step_px: cfg_get(mouse, "win_wheel_step_px")
                .as_integer()
                .unwrap_or(240) as f64,
        }
    }

    #[inline]
    pub(crate) fn reveal_peek_px(self) -> i32 {
        if self.peek_enabled {
            self.peek_width_px + self.gap_px
        } else {
            0
        }
    }

    #[inline]
    pub(crate) fn anim_action_enabled(self, action: &str) -> bool {
        match action {
            "scroll" => self.anim_scroll,
            "open_close" => self.anim_open_close,
            "resize" => self.anim_resize,
            "drag_reflow" => self.anim_drag_reflow,
            "stack_switch" => self.anim_stack_switch,
            "minimize" => self.anim_minimize,
            "fullscreen" => self.anim_fullscreen,
            _ => false,
        }
    }
}
use win32::Event;
type Key = (u128, String);
/// The daemon's animation bookkeeping: the pure planner from `anim.rs`.
pub(crate) type AnimState = planor::anim::Planner;
pub(crate) struct GestureRec {
    pub until: Instant,
    pub out: PathBuf,
    pub started_us: i64,
    pub meta: serde_json::Value,
    /// Recorded lines (contacts, buttons, step marks), each with `t` in microseconds from the start.
    pub events: Vec<serde_json::Value>,
    /// Record only: Planor does not act on the gestures (a guided session must not move windows).
    pub passive: bool,
}
impl GestureRec {
    fn push(&mut self, mut v: serde_json::Value) {
        v["t"] = serde_json::json!(perf::qpc_us() - self.started_us);
        self.events.push(v);
    }
}
/// Authoritative gesture-driven drag phase (#113, #115).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DragPhase {
    None,
    /// Entered neighbour overlay < 1/4 from entry edge: neighbours stay fixed; release returns to origin.
    BeforeQuarter {
        target: isize,
    },
    /// Group mode active (mouse modifier pressed or trackpad perpendicular swipe committed).
    MiddleGroup {
        target: isize,
        direction: i8,
    },
    /// Crossed >= 3/4 from entry edge: release animates to destination without premature neighbour reflow.
    PastThreeQuarters {
        target: isize,
        after: bool,
    },
    /// Reordering a stack member with its own sibling inside the same column.
    SiblingSwap {
        target: isize,
    },
    /// Pulling a stack member >= 1/4 along stack axis to leave its stack (#115).
    StackExit {
        trailing: bool,
    },
}

pub(crate) struct DragSession {
    pub id: isize,
    pub key: Key,
    pub original: Rect,
    pub start_point: (i32, i32),
    pub point: (i32, i32),
    pub target: Option<isize>,
    pub entry_edge: Option<planor::EntryEdge>,
    /// Target and its visible rect frozen at entry: bands are measured on it, not on the preview-shifted
    /// overlay, so the preview never moves the thresholds under the pointer.
    pub target_rect: Option<(isize, Rect)>,
    pub dwell_anchor: (i32, i32),
    pub dwell_since: Option<Instant>,
    pub phase: DragPhase,
    pub mode: planor::Drag,
    pub cue_started_at: Option<Instant>,
    pub cue_first_end: bool,
    /// Group mode: the member of the target's group the drop is relative to (the carousel slot). `None` = the target
    /// itself. A pad swipe along the group axis steps it through the members; a drop lands above / below it.
    pub group_slot: Option<usize>,
    /// When the pointer began resting on the drop strip (moving more than a few pixels restarts it).
    pub zone_since: Option<Instant>,
    /// The strip has been rested on for 250 ms: the gap for the incoming window is open.
    pub strip_open: bool,
    /// Middle range: the pointer is on the far (lower / right) half of the target, so a drop lands after it.
    pub drop_after: bool,
    pub cue_sig: Option<(crate::cue::CueInput, crate::cue::CueKind, String)>,
    pub pad_perp_accum: f64,
    pub destination: Option<Key>,
    pub resizing: bool,
    pub moved: bool,
    pub pad_drag: bool,
    pub edge_scroll_at: Option<Instant>,
    pub edge_scroll_since: Option<Instant>,
    /// Signed edge-scroll velocity (px/s): accelerates toward the zone target and decelerates smoothly.
    pub edge_scroll_vel: f64,
    pub edge_scroll_frac: f64,
    pub edge_scroll_dir: i32,
    pub saw_lbutton_down: bool,
    pub lbutton_up_since: Option<Instant>,
    pub visuals_cleared: bool,
    pub movesize_exit_since: Option<Instant>,
    /// #67: `WindowBackend::last_release` sequence when the drag began. A newer release is this drag's button-up,
    /// and its hook point is the drop position (the cursor may have moved on before the next tick sampled it).
    pub release_seq: u64,
    /// #206: stationary-hold tracking for the live stack shadow preview. Moving more than a few pixels
    /// resets the timer and clears the preview.
    pub hold_anchor: (i32, i32),
    pub hold_since: Option<Instant>,
    pub hold_preview: bool,
}
/// A window being carried by a four-finger touchpad swipe. Planor moves it itself (there is no OS move
/// loop without a mouse button) and moves the cursor with it, so the normal drag logic sees an
/// ordinary drag.
pub(crate) struct PadDrag {
    pub id: isize,
    /// Cursor position minus the window's top-left corner, fixed for the whole drag.
    pub grab: (f64, f64),
    pub cursor: (f64, f64),
    /// Union of all monitors (left, top, right, bottom): the cursor, and so the window, never leaves it.
    pub limits: (f64, f64, f64, f64),
    /// Timestamp of the last non-zero `pad_move` sample, used for `dt` in acceleration.
    pub seen: Instant,
    /// Timestamp of the last 3/4-finger contact frame (including stationary holds), used for the
    /// fallback release timeout so stationary holds do not time out without corrupting `seen`'s `dt`.
    pub last_contact: Instant,
    /// Smoothed finger speed (units/s) for the acceleration; a raw per-report speed is noisy, which made
    /// the same swipe move the window by different amounts.
    pub speed: f64,
    /// When the real window was last moved: moves are rate-limited so they cannot queue up behind a busy app.
    pub moved: Instant,
    /// Recent raw finger deltas, newest last, for the lift-off velocity (fling).
    pub samples: std::collections::VecDeque<(Instant, f64, f64)>,
    /// Drag axis lock while carrying: `Some(horizontal)` slides only along that (strip) axis, on the cursor's
    /// pick-up line (`line`). It does not apply over the window's own group column (members are reordered
    /// across the axis there); leaving the column snaps the cursor back to the line. Released (set to `None`)
    /// for good once the fingers push across the axis by 7x the dead zone towards a monitor that lies that
    /// way (cross-monitor drags on), so the window can be carried there.
    pub lock: Option<bool>,
    /// Cursor coordinate across the lock axis at pick-up.
    pub line: f64,
    /// Strip the window was picked up from (its area bounds the lock; its group column is never locked).
    pub home: Option<Key>,
    /// Over the window's own group column the carry follows one track too: the first move past the dead zone picks
    /// the group axis (across the strip) or the strip axis, and the other one is held until the cursor leaves the
    /// column. `col_axis` is `Some(true)` for horizontal motion; `col_accum` collects the raw deltas that decide.
    pub col_axis: Option<bool>,
    pub col_accum: (f64, f64),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DragAlphaPhase {
    /// Journal record queued on the DB writer: no foreign write may happen until it is durable.
    Recording,
    /// Journal record durable; the alpha apply was queued on the bounded worker.
    Applied,
}
/// The active translucent dragged-window session.
pub(crate) struct ActiveDragAlpha {
    pub id: isize,
    pub saved: crate::alpha::DragAlphaSaved,
    pub alpha: u8,
    pub phase: DragAlphaPhase,
}
/// A dragged-window alpha restore waiting for the worker to put the exact original state back.
pub(crate) struct RestoringDragAlpha {
    pub id: isize,
    pub saved: crate::alpha::DragAlphaSaved,
    pub requested: bool,
    pub last_request: Instant,
}
/// One tile's placement as last sent to the renderer: id, rect, monitor, pinned, fullscreen, preview, hidden, bound.
pub(crate) type TileGeom = (isize, Rect, String, bool, bool, bool, bool, Rect);
/// Manhattan pointer jitter allowed inside a wheel-border resize latch before it releases: small hand or
/// touchpad jitter keeps resizing; a deliberate move releases it (Win+W 2026-12-14 #173).
const EDGE_LATCH_JITTER_PX: i32 = 12;

pub(crate) struct Engine<B: WindowBackend> {
    pub backend: B,
    pub pad: Option<PadDrag>,
    pub pad_scrolling: bool,
    /// The last scene sent to the renderer was live (fingers on the pad or momentum). Once neither holds, a
    /// final non-live scene must follow, or the renderer keeps polling live stand-ins every refresh period
    /// (#108 review L1: a swipe that hopped monitors ends without any layout change).
    pub last_scene_live: bool,
    /// When set, a finished touchpad scroll settles (reveal + focus) at this time unless scrolling resumes.
    pub settle: Option<Instant>,
    pub scroll_frac: f64,
    pub renderer: crossbeam_channel::Sender<render::Message>,
    pub action: &'static str,
    pub cfg: toml::Value,
    pub hot: HotCfg,
    pub journal: Journal,
    pub strips: BTreeMap<Key, Strip>,
    pub displays: Vec<(String, Rect, Rect)>,
    pub displays_arc: Arc<[(String, Rect, Rect)]>,
    pub desktop: Option<u128>,
    pub active: String,
    pub pinned: HashSet<isize>,
    pub orphans: HashSet<isize>,
    /// Monitor each orphan lived on before its monitor was detached. `pull-orphans` may move the window onto
    /// another monitor; when its own monitor is attached again it goes back there.
    pub homes: HashMap<isize, String>,
    /// Monitor a window was minimized on. Windows reports an off-screen iconic frame until the restore has
    /// finished, so a window restored from the taskbar would otherwise be matched to no monitor and follow
    /// the active monitor instead of returning to the one it was minimized on.
    pub min_home: HashMap<isize, String>,
    /// Cross-axis size (height on a landscape strip, width on a portrait one) an app really accepted
    /// when it is smaller than the monitor's cross extent (an aspect-ratio-locked phone window on a
    /// portrait monitor): the tile rect is clamped to it so the border frame and the expected rect
    /// match the real window instead of framing empty desktop beside it.
    pub fit_cross: HashMap<isize, i32>,
    /// Real frame length along the strip axis when the column length also reserves space for an
    /// owned tool palette that sticks out past the window (the Android emulator's side toolbar).
    /// The tile rect is clamped to this real length so the app is not asked for the reserved space.
    pub fit_axis: HashMap<isize, i32>,
    pub skipped: HashSet<isize>,
    /// Windows whose durable journal capture timed out/failed: not managed or parked yet; retried
    /// on the next tick once the DB writer can acknowledge a durable commit.
    pub capture_retry: HashSet<isize>,
    pub paused: bool,
    pub locked: bool,
    pub deadline: Option<Instant>,
    pub dirty: bool,
    pub instant: bool,
    pub force_place: bool,
    pub flung: bool,
    pub spawn_hint: Option<String>,
    pub quick: bool,
    pub last_holes: Vec<Rect>,
    pub last_holes_arc: Arc<[Rect]>,
    pub last_tile_geometry: Vec<TileGeom>,
    pub last_cue: Option<crate::cue::GestureCue>,
    last_drag_border: Option<(Rect, u32)>,
    pub drag_gen: u64,
    pub topology_gen: u64,
    pub overlay_seq: u64,
    pub last_foreground: isize,
    pub null_fg_ticks: u8,
    pub last_cursor: Option<(i32, i32)>,
    /// Window animations being planned for the next scene (see `anim.rs`): the mouse tracker for the origin rule,
    /// the last known rectangle of every tile (a closing window is already gone), and the requests queued by
    /// window events.
    pub anim: AnimState,
    /// The global (per-user) native-animation fallback was applied this session.
    pub anim_global_applied: bool,
    /// Windows whose per-window native transitions Planor switched off (`DWMWA_TRANSITIONS_FORCEDISABLED`), so a
    /// hot reload that turns native replacement off can give every one of them back, not only the global fallback.
    pub anim_transitions_disabled: HashSet<isize>,
    /// A `[[rules]]` edit arrived while paused/locked/blocked: apply it as soon as the daemon can act again.
    pub rules_pending: bool,
    /// Whether Windows' animation effects were on before the fallback above switched them off (the fallback turns
    /// the very setting that reads as the user's reduced motion off, so it has to be remembered, not re-read).
    pub anim_user_motion: bool,
    pub self_activated: Option<(isize, Instant)>,
    pub holes_checked: Instant,
    /// Deadline of the current non-live animation (plus small staging grace): suppresses periodic
    /// background `holes()` scans and newborn self-move aborts while the renderer owns window motion.
    pub anim_until: Option<Instant>,
    /// #67: an unmanaged occluder (Task Manager, a rule-ignored app) moved or resized: re-read holes on the next
    /// tick instead of waiting for the 200 ms poll, so the overlay stops painting over it sooner.
    pub holes_stale: bool,
    pub monitors_checked: Instant,
    pub desktop_checked: Instant,
    pub scroll_samples: std::collections::VecDeque<(Instant, f64, bool)>,
    pub scroll_start_focus: Option<(Key, isize)>,
    pub scroll_hold_fg: Option<isize>,
    /// Window we just activated after closing a focused tile: suppresses transient Windows
    /// Z-order fallback foreground spikes to other managed windows for 250 ms (#77).
    pub close_handoff_fg: Option<(isize, Instant)>,
    /// Fullscreen windows currently raised to HWND_TOPMOST by Planor (#91, #93).
    pub fs_topmost: HashSet<isize>,
    pub scroll_dpi: Option<f64>,
    pub wheel_mode: Option<(Key, Instant, bool, bool)>,
    pub inertia: Option<(bool, f64, Instant, Option<f64>)>,
    pub v_travel: f64,
    /// A cross-axis swipe already hopped to another monitor: the rest of that gesture is ignored.
    pub hopped: bool,
    /// Newly managed windows and how many times they were put back after moving themselves (apps restore
    /// their own saved position just after they appear).
    born: HashMap<isize, (Instant, u8)>,
    /// Windows that appeared under a held mouse button (a browser tab torn off into a new window): they are not
    /// managed until the button is released, so the neighbours do not reflow and the window does not park and slide
    /// in while the user still carries it (2026-12-10 note #4).
    pub(crate) held_births: HashMap<isize, Instant>,
    /// Newborn windows whose SHOW arrived while Windows still had them cloaked (Firefox cloaks its
    /// window while starting): retried on every tick for a short grace instead of waiting for the 1 s scan,
    /// so the window is parked as soon as it uncloaks instead of lingering as an unpainted native frame (#185).
    pub(crate) pending_shows: HashMap<isize, (planor::anim::Effect, Instant)>,
    /// When the left mouse button was last released (`Event::Button`), for the release grace in
    /// `birth_held_by_user` (a torn-off tab window can appear a few ms after the button-up).
    pub last_button_up: Option<Instant>,
    /// The primary button as of the last `observe_button` (it is polled every event and every tick).
    button_was_down: bool,
    unmanaged_fg_seen: HashMap<isize, (Instant, String)>,
    /// `planor gestures record`: every touchpad frame until the deadline, written to the file afterwards.
    pub gesture_rec: Option<GestureRec>,
    pub gesture: Gesture,
    pub seq: u64,
    pub input: Option<Instant>,
    pub input_qpc_us: Option<i64>,
    pub started: Instant,
    pub config_version: u64,
    pub zoomed: HashSet<isize>,
    /// The strip's scroll offset when a window was maximized with its title-bar button: put back on unmaximize, so the
    /// window returns to where it was (not to the left edge of the strip).
    pub zoom_offset: HashMap<isize, i32>,
    /// Fullscreen windows whose column this daemon maximized first (undone when they leave fullscreen).
    pub fs_maximized: HashSet<isize>,
    /// Wheel-click mode: 0 off, 3 or 4 = the wheel acts like that many fingers on the trackpad. Entered by 2 / 3
    /// quick wheel clicks; ends when the wheel burst that followed pauses (or nothing was scrolled for a while).
    pub wheel_fingers: u8,
    /// Group mode: groups are locked by default; this latches on a four-finger double tap (or three wheel clicks) so a
    /// drop over a group joins it and a member can be pulled out. Ends after the join or the detach.
    pub group_mode: bool,
    /// Monitor the "Group mode" OSD is currently shown on.
    pub badge_on: Option<Rect>,
    /// #209: active directional fling arrows OSD `(monitor, direction, hide_at)`.
    pub fling_badge: Option<(Rect, (i8, i8), Instant)>,
    /// The window lifted topmost for the running drag (released when the drag ends or is cancelled).
    pub lifted: Option<isize>,
    /// Instant a four-finger tap lifted, to recognise the second tap of a double tap.
    pub last_tap: Option<Instant>,
    /// A four-finger touch in progress: when it landed, where, and whether it moved past the dead zone (then not a tap).
    pub tap_start: Option<(Instant, (f64, f64), bool)>,
    pub wheel_mode_at: Instant,
    pub wheel_mode_scrolled: bool,
    pub wheel_acc: f64,
    /// The border a wheel started resizing: `(strip, column, leading, cursor)`. Every wheel event resizes it until the
    /// mouse moves, wherever the border has gone meanwhile.
    pub edge_latch: Option<(Key, usize, bool, (i32, i32))>,
    pub edge_frac: f64,
    pub drag: Option<DragSession>,
    /// Translucent dragged-window session (only the dragged window uses `animation.drag_opacity`).
    pub drag_alpha: Option<ActiveDragAlpha>,
    /// Restores of the exact original ex-style/layered attributes waiting to be confirmed.
    pub drag_alpha_restores: Vec<RestoringDragAlpha>,
    /// Dragged window id skipped for this drag (unsafe window or failed capture): avoid retrying.
    pub drag_alpha_skip: Option<isize>,
    pub last_scan: Instant,
    pub last_flagger: Instant,
    /// Periodic cheap check for unmarked suspicious hiding regions on managed visible tiles.
    pub last_region_check: Instant,
    pub placed: HashMap<isize, (u64, Rect)>,
    pub covering: HashMap<isize, Instant>,
    pub max_refresh_hz: f64,
    pub diag: diag::Telemetry,
}
impl<B: WindowBackend> Engine<B> {
    #[cfg(test)]
    pub(crate) fn new_for_test(
        backend: B,
        cfg: toml::Value,
        journal: Journal,
        renderer: crossbeam_channel::Sender<render::Message>,
    ) -> Self {
        let diag_enabled = cfg["diagnostics"]["enabled"].as_bool() == Some(true);
        let desktop = backend.current_desktop();
        let max_refresh_hz = backend.max_refresh_hz();
        let hot = HotCfg::from_toml(&cfg);
        Self {
            backend,
            pad: None,
            pad_scrolling: false,
            last_scene_live: false,
            settle: None,
            scroll_frac: 0.,
            renderer,
            action: "open_close",
            cfg,
            hot,
            journal,
            diag: diag::Telemetry::new(diag_enabled),
            strips: Default::default(),
            displays: vec![],
            displays_arc: Arc::from([]),
            desktop,
            active: String::new(),
            pinned: Default::default(),
            orphans: Default::default(),
            homes: Default::default(),
            min_home: Default::default(),
            fit_cross: Default::default(),
            fit_axis: Default::default(),
            skipped: Default::default(),
            capture_retry: Default::default(),
            paused: false,
            locked: false,
            deadline: None,
            dirty: false,
            instant: false,
            force_place: false,
            flung: false,
            spawn_hint: None,
            quick: false,
            last_holes: vec![],
            last_holes_arc: Arc::from([]),
            last_tile_geometry: vec![],
            last_cue: None,
            last_drag_border: None,
            drag_gen: 0,
            topology_gen: 0,
            overlay_seq: 0,
            last_foreground: 0,
            null_fg_ticks: 0,
            last_cursor: None,
            anim: AnimState::default(),
            anim_global_applied: false,
            anim_transitions_disabled: HashSet::new(),
            rules_pending: false,
            anim_user_motion: true,
            self_activated: None,
            holes_checked: Instant::now(),
            anim_until: None,
            holes_stale: false,
            monitors_checked: Instant::now(),
            desktop_checked: Instant::now(),
            scroll_samples: Default::default(),
            scroll_start_focus: None,
            scroll_hold_fg: None,
            close_handoff_fg: None,
            fs_topmost: HashSet::new(),
            scroll_dpi: None,
            wheel_mode: None,
            inertia: None,
            v_travel: 0.,
            hopped: false,
            born: HashMap::new(),
            held_births: HashMap::new(),
            pending_shows: HashMap::new(),
            last_button_up: None,
            button_was_down: false,
            unmanaged_fg_seen: HashMap::new(),
            gesture_rec: None,
            gesture: Default::default(),
            seq: 0,
            input: None,
            input_qpc_us: None,
            started: Instant::now(),
            config_version: 1,
            zoomed: Default::default(),
            zoom_offset: Default::default(),
            fs_maximized: Default::default(),
            wheel_fingers: 0,
            group_mode: false,
            badge_on: None,
            fling_badge: None,
            lifted: None,
            last_tap: None,
            tap_start: None,
            wheel_mode_at: Instant::now(),
            wheel_mode_scrolled: false,
            wheel_acc: 0.,
            edge_latch: None,
            edge_frac: 0.,
            drag: None,
            drag_alpha: None,
            drag_alpha_restores: Vec::new(),
            drag_alpha_skip: None,
            last_scan: Instant::now(),
            last_flagger: Instant::now(),
            last_region_check: Instant::now(),
            placed: Default::default(),
            covering: HashMap::new(),
            max_refresh_hz,
        }
    }
    #[cfg(test)]
    pub(crate) fn blocked_for_test(&self) -> bool {
        self.blocked()
    }
    #[cfg(test)]
    pub(crate) fn expire_timers_for_test(&mut self) {
        let past = Instant::now() - Duration::from_secs(5);
        if self.deadline.is_some() {
            self.deadline = Some(past);
        }
        self.holes_checked = past;
        self.monitors_checked = past;
        self.desktop_checked = past;
        self.last_scan = past;
        if let Some((_, _, until)) = self.fling_badge.as_mut() {
            *until = past;
        }
    }
    #[cfg(test)]
    pub(crate) fn advance_drag_timers_for_test(&mut self, delta: Duration) {
        if let Some(d) = self.drag.as_mut() {
            if let Some(since) = d.dwell_since.as_mut() {
                *since = since.checked_sub(delta).unwrap_or(*since);
            }
            if let Some(at) = d.edge_scroll_at.as_mut() {
                *at = at.checked_sub(delta).unwrap_or(*at);
            }
            if let Some(z) = d.zone_since.as_mut() {
                *z = z.checked_sub(delta).unwrap_or(*z);
            }
            if let Some(h) = d.hold_since.as_mut() {
                *h = h.checked_sub(delta).unwrap_or(*h);
            }
        }
    }
    fn key(&self) -> Option<Key> {
        Some((self.desktop?, self.active.clone()))
    }
    /// #206: the future stack layout while a drag is held still, as translucent live shadow copies.
    fn hold_preview_tiles(&self) -> Vec<render::ShadowTile> {
        let Some(d) = self.drag.as_ref() else {
            return Vec::new();
        };
        if !d.hold_preview || !d.moved || d.resizing || d.visuals_cleared {
            return Vec::new();
        }
        let dest_key = d.destination.clone().unwrap_or_else(|| d.key.clone());
        let Some(strip) = self.strips.get(&dest_key) else {
            return Vec::new();
        };
        let peek = self.hot.stack_peek_px.unwrap_or(DEFAULT_STACK_PEEK);
        let mut preview = strip.clone();
        match d.phase {
            DragPhase::MiddleGroup { target, direction } => {
                if preview.locate(d.id).is_none() {
                    preview.insert(d.id, 1);
                }
                let others: Vec<isize> = preview
                    .locate(target)
                    .map(|(c, _)| {
                        preview.columns[c]
                            .members
                            .iter()
                            .copied()
                            .filter(|m| *m != d.id)
                            .collect()
                    })
                    .unwrap_or_default();
                let slot = d.group_slot_in(&others, target, direction);
                preview.group_insert(d.id, target, slot);
            }
            DragPhase::PastThreeQuarters { target, after } => {
                if preview.locate(d.id).is_none() {
                    preview.insert(d.id, 1);
                }
                let in_group = preview
                    .locate(d.id)
                    .is_some_and(|(c, _)| preview.columns[c].members.len() > 1);
                if in_group {
                    preview.reorder_column(d.id, target, after);
                } else {
                    preview.reorder(d.id, target, after);
                }
            }
            DragPhase::SiblingSwap { target } => preview.swap(d.id, target),
            DragPhase::StackExit { trailing } => preview.ungroup_to_side(d.id, trailing),
            DragPhase::BeforeQuarter { .. } | DragPhase::None => return Vec::new(),
        }
        // Scroll the previewed strip to the dragged window like the drop will: otherwise a slot that
        // lands past the current viewport clips its own shadow copy away and the preview misses it.
        preview.select(d.id);
        preview.reveal(peek);
        preview
            .rects(peek)
            .into_iter()
            .filter_map(|(id, rect)| {
                let rect = clip(rect, preview.area)?;
                // Only the dragged window's own copy is translucent; every other window's copy stays opaque.
                let dragged = id == d.id;
                Some(render::ShadowTile {
                    id,
                    cookie: self
                        .journal
                        .entries
                        .get(&id)
                        .map(|saved| saved.cookie)
                        .unwrap_or(0),
                    rect,
                    dragged,
                    opacity: render::drag_only_opacity(dragged, self.hot.drag_opacity),
                })
            })
            .collect()
    }
    /// #208: the white insertion bar between the target's slot edges (or the monitor edge).
    fn current_slot_bar(
        &self,
        cue: Option<&crate::cue::GestureCue>,
    ) -> Option<crate::cue::SlotBar> {
        let d = self.drag.as_ref()?;
        if !(d.moved && !d.resizing && !d.visuals_cleared) {
            return None;
        }
        let dest_key = d.destination.clone().unwrap_or_else(|| d.key.clone());
        let strip = self.strips.get(&dest_key)?;
        let peek = self.hot.stack_peek_px.unwrap_or(DEFAULT_STACK_PEEK);
        let horizontal = strip.area.horizontal();
        let target_rect = |id: isize| {
            strip
                .rects(peek)
                .into_iter()
                .find(|(w, _)| *w == id)
                .map(|(_, r)| r)
        };
        match d.phase {
            DragPhase::MiddleGroup { target, .. } => {
                if let Some(gap) = cue.and_then(|c| c.slot) {
                    return crate::cue::slot_bar_in_gap(gap, horizontal, strip.area);
                }
                let tr = target_rect(target)?;
                let trailing = d.drop_after || d.entry_edge == Some(planor::EntryEdge::Trailing);
                crate::cue::slot_bar_between(tr, strip.area, horizontal, trailing)
            }
            DragPhase::PastThreeQuarters { target, after } => {
                crate::cue::slot_bar_between(target_rect(target)?, strip.area, horizontal, after)
            }
            DragPhase::BeforeQuarter { target } => crate::cue::slot_bar_between(
                target_rect(target)?,
                strip.area,
                horizontal,
                d.entry_edge == Some(planor::EntryEdge::Trailing),
            ),
            DragPhase::SiblingSwap { target } => crate::cue::slot_bar_between(
                target_rect(target)?,
                strip.area,
                horizontal,
                d.drop_after,
            ),
            DragPhase::StackExit { trailing } => {
                let r = target_rect(d.id).or_else(|| strip.rects(peek).first().map(|x| x.1))?;
                crate::cue::slot_bar_between(r, strip.area, horizontal, trailing)
            }
            DragPhase::None => {
                let z = cue.and_then(|c| c.zones.first().copied())?;
                crate::cue::slot_bar_between(z, strip.area, horizontal, d.drop_after)
            }
        }
    }
    pub(crate) fn owning(&self, id: isize) -> Option<Key> {
        self.strips
            .iter()
            .find(|(_, s)| s.locate(id).is_some())
            .map(|(k, _)| k.clone())
    }
    /// Returns the managed tile HWND corresponding to `fg` (either `fg` itself or its `GA_ROOTOWNER`
    /// when `fg` is a dialog/popup owned by a managed tile), or `None` for unmanaged foregrounds.
    fn managed_foreground_id(&self, fg: isize) -> Option<isize> {
        if fg == 0 {
            return None;
        }
        if self.owning(fg).is_some() {
            return Some(fg);
        }
        let root = self.backend.root_owner(fg);
        if root != 0 && root != fg && self.owning(root).is_some() {
            Some(root)
        } else {
            None
        }
    }
    /// Top-level ids of every window Planor manages as a tile (every strip, every monitor): the input hooks may
    /// pre-empt a user maximize on these only.
    fn managed_tile_ids(&self) -> Vec<isize> {
        self.strips
            .values()
            .flat_map(|s| s.columns.iter().flat_map(|c| c.members.iter().copied()))
            .collect()
    }
    fn activate_window(&mut self, id: isize) {
        self.self_activated = Some((id, Instant::now()));
        self.last_foreground = id;
        self.null_fg_ticks = 0;
        self.backend.activate(id);
    }
    fn has_pending_self_activation(&self) -> bool {
        self.self_activated
            .is_some_and(|(_, at)| at.elapsed() <= Duration::from_millis(250))
    }
    /// #71: the narrow check used by the HIDE guard. Only an orphan or a window sitting at the park position is
    /// Planor's own doing; a window that is merely off-view / on another desktop yet neither visible nor iconic hid
    /// itself (tray-hide) and must not stay behind as a ghost tile.
    fn is_parked_by_planor(&self, id: isize) -> bool {
        if self.orphans.contains(&id) {
            return true;
        }
        let park_x = self
            .displays
            .iter()
            .map(|m| m.2.x + m.2.w)
            .max()
            .unwrap_or(0)
            + 1024;
        self.backend.frame(id).is_some_and(|r| r.x >= park_x - 2)
    }
    /// The dragged window id that should currently be translucent, if any. Only a mouse
    /// click-drag, touchpad drag or tab tear-off (moved, not resizing) qualifies; the hidden
    /// `PLANOR_DRAG_ALPHA=0` opt-out and `drag_opacity = 1.0` keep the old opaque behavior.
    fn drag_window_wants_alpha(&self) -> Option<isize> {
        if !crate::alpha::enabled_for(self.hot.drag_opacity)
            || self.paused
            || self.locked
            || self.blocked()
        {
            return None;
        }
        self.drag
            .as_ref()
            .filter(|d| d.moved && !d.resizing && !d.visuals_cleared)
            .map(|d| d.id)
    }
    fn drag_alpha_fullscreen(&self, id: isize) -> bool {
        if let Some(d) = self.drag.as_ref()
            && self
                .strips
                .get(&d.key)
                .is_some_and(|s| s.fullscreen_id() == Some(id))
        {
            return true;
        }
        self.backend.frame(id).is_some_and(|frame| {
            self.displays
                .iter()
                .any(|(_, _, b)| crate::alpha::rect_fills_monitor(frame, *b))
        })
    }
    fn drag_alpha_capture_for(&self, id: isize) -> Option<crate::alpha::DragAlphaSaved> {
        if !self.journal.entries.contains_key(&id) {
            return None;
        }
        if self.backend.is_hung(id) {
            return None;
        }
        if self.backend.window_is_elevated(id) != Some(false) {
            return None;
        }
        let process = self.backend.process_name(id);
        let class = self.backend.class_of(id);
        if crate::alpha::unsafe_window_kind(&process, &class) {
            return None;
        }
        if self.drag_alpha_fullscreen(id) {
            return None;
        }
        self.backend.drag_alpha_capture(id)
    }
    /// Advance the translucent dragged-window state machine: record the original state durably in
    /// the recovery journal before the first write, queue the alpha apply on the bounded worker,
    /// and restore the exact original state on every drag end/cancel/close/topology/pause path.
    pub(crate) fn sync_drag_alpha(&mut self) {
        let want = self.drag_window_wants_alpha();
        if self.drag_alpha_skip.is_some_and(|id| Some(id) != want) {
            self.drag_alpha_skip = None;
        }
        if self.drag_alpha.as_ref().is_some_and(|a| Some(a.id) != want)
            && let Some(active) = self.drag_alpha.take()
        {
            self.drag_alpha_restores.push(RestoringDragAlpha {
                id: active.id,
                saved: active.saved,
                requested: false,
                last_request: Instant::now() - Duration::from_millis(500),
            });
        }
        if let Some(id) = want
            && self.drag_alpha.is_none()
            && self.drag_alpha_skip != Some(id)
            && !self.drag_alpha_restores.iter().any(|r| r.id == id)
        {
            if let Some(saved) = self.drag_alpha_capture_for(id) {
                let alpha = crate::alpha::target_alpha(self.hot.drag_opacity);
                match self.journal.set_drag_alpha_record(id, Some(saved.clone())) {
                    Ok(crate::db::RecoveryWrite::Committed) => {
                        if self.backend.drag_alpha_apply(id, &saved, alpha) {
                            self.drag_alpha = Some(ActiveDragAlpha {
                                id,
                                saved,
                                alpha,
                                phase: DragAlphaPhase::Applied,
                            });
                        } else {
                            let _ = self.journal.set_drag_alpha_record(id, None);
                            self.drag_alpha_skip = Some(id);
                        }
                    }
                    Ok(crate::db::RecoveryWrite::Pending) => {
                        self.drag_alpha = Some(ActiveDragAlpha {
                            id,
                            saved,
                            alpha,
                            phase: DragAlphaPhase::Recording,
                        });
                    }
                    Err(e) => {
                        diag::trace(format!(
                            "DRAGALPHA journal record failed for hwnd {id}: {e}"
                        ));
                        self.drag_alpha_skip = Some(id);
                    }
                }
            } else {
                self.drag_alpha_skip = Some(id);
            }
        }
        // Never write the foreign style before the journal commit is durable: retry a pending
        // record on every sync until the DB writer acknowledges it.
        let recording = self
            .drag_alpha
            .as_ref()
            .filter(|a| a.phase == DragAlphaPhase::Recording)
            .map(|a| (a.id, a.saved.clone(), a.alpha));
        if let Some((id, saved, alpha)) = recording {
            match self.journal.save_durable() {
                Ok(crate::db::RecoveryWrite::Committed) => {
                    if self.backend.drag_alpha_apply(id, &saved, alpha) {
                        if let Some(a) = self.drag_alpha.as_mut()
                            && a.id == id
                        {
                            a.phase = DragAlphaPhase::Applied;
                        }
                    } else {
                        let _ = self.journal.set_drag_alpha_record(id, None);
                        if self.drag_alpha.as_ref().is_some_and(|a| a.id == id) {
                            self.drag_alpha = None;
                        }
                        self.drag_alpha_skip = Some(id);
                    }
                }
                Ok(crate::db::RecoveryWrite::Pending) => {}
                Err(e) => {
                    diag::trace(format!(
                        "DRAGALPHA journal commit failed for hwnd {id}: {e}"
                    ));
                    let _ = self.journal.set_drag_alpha_record(id, None);
                    if self.drag_alpha.as_ref().is_some_and(|a| a.id == id) {
                        self.drag_alpha = None;
                    }
                    self.drag_alpha_skip = Some(id);
                }
            }
        }
        let mut i = 0;
        while i < self.drag_alpha_restores.len() {
            let (id, saved, restored) = {
                let r = &self.drag_alpha_restores[i];
                (
                    r.id,
                    r.saved.clone(),
                    self.backend.drag_alpha_restored(r.id, &r.saved),
                )
            };
            if restored {
                if self
                    .journal
                    .entries
                    .get(&id)
                    .is_some_and(|s| s.drag_alpha.is_some())
                    && let Err(e) = self.journal.set_drag_alpha_record(id, None)
                {
                    diag::trace(format!("DRAGALPHA journal clear failed for hwnd {id}: {e}"));
                }
                self.drag_alpha_restores.remove(i);
                continue;
            }
            let should_request = {
                let r = &self.drag_alpha_restores[i];
                !r.requested || r.last_request.elapsed() >= Duration::from_millis(120)
            };
            if should_request {
                self.backend.drag_alpha_restore(id, &saved);
                if self.backend.drag_alpha_restored(id, &saved) {
                    if self
                        .journal
                        .entries
                        .get(&id)
                        .is_some_and(|s| s.drag_alpha.is_some())
                        && let Err(e) = self.journal.set_drag_alpha_record(id, None)
                    {
                        diag::trace(format!("DRAGALPHA journal clear failed for hwnd {id}: {e}"));
                    }
                    self.drag_alpha_restores.remove(i);
                    continue;
                }
                let r = &mut self.drag_alpha_restores[i];
                r.requested = true;
                r.last_request = Instant::now();
            }
            i += 1;
        }
    }
    /// Pick the spatially nearest other monitor on the same desktop that still has an active window.
    fn nearest_other_active_monitor(&self, from: &Key) -> Option<(String, isize)> {
        let from_rect = self.displays.iter().find(|m| m.0 == from.1).map(|m| m.1);
        self.displays
            .iter()
            .filter(|m| m.0 != from.1)
            .filter_map(|m| {
                let ok = (from.0, m.0.clone());
                let win = self.strips.get(&ok).and_then(|s| s.active())?;
                let dist_sq = from_rect.map_or(0i128, |fr| {
                    let fx = fr.x as i128 * 2 + fr.w as i128;
                    let fy = fr.y as i128 * 2 + fr.h as i128;
                    let mx = m.1.x as i128 * 2 + m.1.w as i128;
                    let my = m.1.y as i128 * 2 + m.1.h as i128;
                    let dx = mx - fx;
                    let dy = my - fy;
                    dx * dx + dy * dy
                });
                Some((dist_sq, m.0.clone(), win))
            })
            .min_by_key(|&(dist_sq, _, _)| dist_sq)
            .map(|(_, mon, win)| (mon, win))
    }
    fn blocked(&self) -> bool {
        self.paused || self.locked || self.deadline.is_some() || self.desktop.is_none()
    }
    /// The expected tile rect of `id` in column `ci`: clamped on the cross axis to the real extent an
    /// aspect-ratio-locked or maximum-size app accepted (`fit_cross`), so the expected rect, the border
    /// frame and the settled-state check all describe the real window instead of empty desktop beside it.
    fn fitted_rect(&self, strip: &Strip, id: isize, ci: usize, mut rect: Rect) -> Rect {
        let single = strip.columns.get(ci).is_some_and(|c| c.members.len() == 1);
        if single && let Some(&len) = self.fit_axis.get(&id) {
            if strip.area.horizontal() {
                if len > 0 && len < rect.w {
                    rect.w = len;
                }
            } else if len > 0 && len < rect.h {
                rect.h = len;
            }
        }
        if single && let Some(&cross) = self.fit_cross.get(&id) {
            if strip.area.horizontal() {
                if cross > 0 && cross < rect.h {
                    rect.h = cross;
                }
            } else if cross > 0 && cross < rect.w {
                rect.w = cross;
            }
        }
        rect
    }
    fn reveal(&mut self) {
        let width = self.hot.reveal_peek_px();
        if let Some(s) = self.key().and_then(|k| self.strips.get_mut(&k)) {
            s.reveal(width)
        }
        self.dirty = true
    }
    fn mark_cover(&mut self, id: isize) {
        if self.hot.anim_placeholder {
            self.covering.insert(id, Instant::now());
        }
    }
    fn add(&mut self, id: isize) {
        self.add_effect(id, planor::anim::Effect::Open);
    }
    /// Manage a window with the animation its appearance means: `Open` for a new window, `Restore` for a
    /// window coming back from the taskbar (its own per-effect switch is `minimize`).
    fn add_effect(&mut self, id: isize, effect: planor::anim::Effect) {
        if self.birth_held_by_user(id) {
            return;
        }
        self.add_with_frame(id, None, true, false, effect, None);
    }
    /// Longest a new window stays unmanaged because the mouse button is held (a stuck button must not leave it
    /// untiled for good).
    const HELD_BIRTH_MAX: Duration = Duration::from_secs(15);
    /// Grace after a left-button release in which a torn-off tab window is still held: Chrome can show the new
    /// window a few milliseconds after the button-up, and its move loop starts a millisecond later (2026-12-11
    /// export, incident 2: button up, 12 ms, new window, MOVESIZESTART 1 ms after it).
    const HELD_BIRTH_RELEASE_GRACE: Duration = Duration::from_millis(150);
    /// A window that appears while the user holds the primary button inside it (or while its thread is in the
    /// move/size loop) is a torn-off browser tab being carried: managing it now would park it, reflow the neighbours
    /// and slide a sprite in, then undo all of that when the drag starts a few milliseconds later. It is remembered
    /// instead and managed once the button is up (`release_held_births`). Returns true while it is held.
    ///
    /// The button can also go up just before the torn-off window appears, so a window born under the cursor within
    /// `HELD_BIRTH_RELEASE_GRACE` of the release is held as well, and an already held window stays held while its
    /// move loop is still running. A window born with no button activity is unaffected.
    fn birth_held_by_user(&mut self, id: isize) -> bool {
        self.observe_button();
        let button_down = self.backend.primary_button_down();
        let released_recently = self
            .last_button_up
            .is_some_and(|up| up.elapsed() < Self::HELD_BIRTH_RELEASE_GRACE);
        if let Some(since) = self.held_births.get(&id).copied() {
            if since.elapsed() < Self::HELD_BIRTH_MAX
                && self.backend.is_window(id)
                && (button_down || released_recently || self.backend.in_movesize(id) == Some(true))
            {
                return true;
            }
            self.held_births.remove(&id);
            return false;
        }
        if self.owning(id).is_some()
            || self.skipped.contains(&id)
            || self.pad.is_some()
            || !(button_down || released_recently)
        {
            return false;
        }
        let Some(frame) = self.backend.frame(id) else {
            return false;
        };
        if !contains(frame, self.backend.cursor_pos())
            && (!button_down || self.backend.in_movesize(id) != Some(true))
        {
            // A window born in the release grace is recognised by the cursor only: the button is already up.
            return false;
        }
        if !self.backend.eligible(id, &self.cfg) || !self.backend.on_current_desktop(id) {
            return false;
        }
        if self.diag.enabled || crate::obs::active() {
            diag::trace(format!(
                "HELD {id} appeared under the held mouse button, managed on release"
            ));
        }
        self.held_births.insert(id, Instant::now());
        true
    }
    /// Note the primary button going up. The low-level hook only reports buttons while a gesture is recorded, so the
    /// release is seen by polling: the drag that precedes it produces events and ticks all along, the first poll
    /// after the release finds the button up. `birth_held_by_user` uses the time to hold a torn-off tab window that
    /// appears a few milliseconds after the button-up.
    fn observe_button(&mut self) {
        let down = self.backend.primary_button_down();
        if down {
            self.last_button_up = None;
        } else if self.button_was_down {
            self.last_button_up = Some(Instant::now());
        }
        self.button_was_down = down;
    }
    /// Manage the windows `birth_held_by_user` kept back once the mouse button is up (or the window is gone).
    fn release_held_births(&mut self) {
        if self.held_births.is_empty() {
            return;
        }
        let ids: Vec<isize> = self.held_births.keys().copied().collect();
        for id in ids {
            if !self.backend.is_window(id) {
                self.held_births.remove(&id);
            } else if !self.birth_held_by_user(id) {
                let start = self.backend.frame(id);
                self.add_with_frame(id, None, true, false, planor::anim::Effect::Open, start);
                if self.owning(id).is_some() {
                    self.activate_window(id);
                }
            }
        }
    }
    /// Retry SHOW events whose window was not yet eligible (Windows cloaks a starting Firefox window for a
    /// few frames). Runs before the 1 s scan so the window is managed and parked as soon as it uncloaks.
    fn retry_pending_shows(&mut self) {
        if self.pending_shows.is_empty() {
            return;
        }
        let now = Instant::now();
        let items: Vec<(isize, planor::anim::Effect, Instant)> = self
            .pending_shows
            .iter()
            .map(|(&id, &(effect, at))| (id, effect, at))
            .collect();
        for (id, effect, at) in items {
            if self.owning(id).is_some()
                || self.skipped.contains(&id)
                || !self.backend.is_window(id)
                || now.saturating_duration_since(at) >= Duration::from_secs(2)
            {
                self.pending_shows.remove(&id);
                continue;
            }
            self.add_effect(id, effect);
            if self.owning(id).is_some() {
                diag::trace(format!(
                    "NEWBORN {id} managed after {} ms cloaked/starting-app wait",
                    at.elapsed().as_millis()
                ));
            }
            if self.owning(id).is_some() || self.skipped.contains(&id) {
                self.pending_shows.remove(&id);
            }
        }
    }
    /// `prechecked`: the caller (`scan`) already ran the ownership, eligibility and desktop filters this
    /// turn; repeating them costs an OpenProcess + class/rule lookup per window (daemon.scan stalls).
    fn add_with_frame(
        &mut self,
        id: isize,
        precomputed_rect: Option<Rect>,
        cover_newborn: bool,
        prechecked: bool,
        effect: planor::anim::Effect,
        open_start: Option<Rect>,
    ) {
        if self.blocked() || self.owning(id).is_some() || self.skipped.contains(&id) {
            return;
        }
        if !prechecked
            && (!self.backend.eligible(id, &self.cfg) || !self.backend.on_current_desktop(id))
        {
            return;
        }
        let hint = self.spawn_hint.take();
        let Some(rect) = precomputed_rect.or_else(|| self.backend.frame(id)) else {
            return;
        };
        // A new window goes to the monitor under the cursor (setting `spawn_on_cursor_monitor`),
        // otherwise to the monitor it mostly overlaps. A window that overlaps none (a restored minimized window reports
        // an off-screen frame; a parked one sits at the park column) goes next to the focused window, on the active
        // monitor (owner decision 2026-12-14), not on the first monitor.
        let overlap = |b: &Rect| {
            ((rect.x + rect.w).min(b.x + b.w) - rect.x.max(b.x)).max(0) as i64
                * ((rect.y + rect.h).min(b.y + b.h) - rect.y.max(b.y)).max(0) as i64
        };
        let Some((name, area, _)) = hint
            .and_then(|n| self.displays.iter().find(|m| m.0 == n).cloned())
            .or_else(|| {
                // A window restored from minimize (or a restore that arrives before Windows has put the window
                // back) returns to the monitor it was minimized on, not to whichever monitor is active.
                self.min_home
                    .remove(&id)
                    .and_then(|n| self.displays.iter().find(|m| m.0 == n).cloned())
            })
            .or_else(|| {
                let best = self
                    .displays
                    .iter()
                    .rev()
                    .max_by_key(|(_, _, b)| overlap(b))
                    .cloned()?;
                if overlap(&best.2) == 0 {
                    return self
                        .displays
                        .iter()
                        .find(|m| m.0 == self.active)
                        .cloned()
                        .or(Some(best));
                }
                Some(best)
            })
        else {
            return;
        };
        match self.journal.capture(id, &self.backend) {
            Ok(CaptureOutcome::Captured) => {}
            Ok(CaptureOutcome::Pending) => {
                // Durable commit is still outstanding: never manage/park before it is durable.
                self.skipped.insert(id);
                self.capture_retry.insert(id);
                return;
            }
            Err(e) => {
                crate::db::record_error(
                    "db_error",
                    "daemon::journal::capture",
                    None,
                    Some(id),
                    None,
                    format!("journal capture failed before park; window not managed yet: {e}"),
                );
                self.skipped.insert(id);
                self.capture_retry.insert(id);
                return;
            }
        }
        self.capture_retry.remove(&id);
        self.active = name.clone();
        self.action = if effect == planor::anim::Effect::Restore {
            "minimize"
        } else {
            "open_close"
        };
        let mut origin = None;
        if effect == planor::anim::Effect::Open
            && let Some(start) = open_start
        {
            self.anim.keep(id, start);
        }
        let animated = self.anim_wanted(effect, id);
        if animated {
            // Move the new window off screen at once, before the renderer stages it: until then the real window shows at
            // its native size and place for a compositor frame (#162/#218: an Explorer tab torn into a full-size window
            // flashed at 2546x1385). Park synchronously when the app is responsive so the native frame is gone before
            // the next composition; a hung app uses the async path so the daemon thread never waits on it. Same size,
            // so the renderer still sees a newborn.
            let park = self
                .displays
                .iter()
                .map(|m| m.2.x + m.2.w)
                .max()
                .unwrap_or(0)
                + 1024;
            let park_rect = Rect { x: park, ..rect };
            let parked = if self.backend.is_hung(id) {
                self.backend.place_async(&[(id, park_rect)])
            } else {
                self.backend.place(&[(id, park_rect)])
            };
            if let Err(e) = parked {
                crate::win32::record_place_error(
                    Some(id),
                    e.as_ref(),
                    &format!(
                        "parking a newborn window for its open animation ({}) failed",
                        self.backend.process_name(id)
                    ),
                );
            }
            if effect == planor::anim::Effect::Open {
                origin = self.anim_origin(&name);
            }
            self.anim
                .request(planor::anim::Request { id, effect, origin });
        }
        // Only a window that really appeared needs the native animation switches: an existing window found by
        // the startup/topology scan (or a re-pinned one) already finished its native open. Suppressing globally
        // there called SystemParametersInfo(SPI_SET... SENDCHANGE) for the first existing window of the scan,
        // and the synchronous broadcast to every top-level window stalled `daemon.scan.manage` by ~330 ms (#221).
        // Park first: the broadcast (now off-thread) and the per-window transition switch used to run before the
        // park, leaving Firefox's unpainted native window at its default size for ~400 ms on its first open (#185).
        if cover_newborn {
            self.suppress_native_animation(effect, id);
        }
        let s = self
            .strips
            .entry((self.desktop.unwrap(), name))
            .or_insert_with(|| Strip::new(area));
        // The new window opens right of its origin: the tile under the mouse if the mouse moved within 2 s, else the
        // focused one (which is where the strip inserts anyway). A restored window always lands right of the focused
        // window (owner decision 2026-12-14), never after the tile under the mouse.
        if let Some(o) = origin {
            s.select(o);
        }
        s.gap = self.hot.gap_px;
        s.split = self.hot.first_pair_split;
        s.share = self.hot.default_tile_share;
        s.insert(id, self.backend.minimum(id, area.horizontal()));
        if cover_newborn {
            self.born
                .retain(|_, (t, _)| t.elapsed() < Duration::from_secs(3));
            self.born.insert(id, (Instant::now(), 0));
            if let Some((seen_at, cls)) = self.unmanaged_fg_seen.remove(&id) {
                let delay_ms = seen_at.elapsed().as_millis();
                if delay_ms > 100 && delay_ms < 10_000 {
                    crate::flagger::emit_runtime_flag(
                        "late_manage_flash",
                        "warning",
                        "animation",
                        self.seq as i64,
                        Some(id),
                        None,
                        Some(rect),
                        format!(
                            "hwnd {id} ({cls}) took foreground {delay_ms}ms before Planor managed it"
                        ),
                    );
                }
            }
            // When the open sprite owns the window, it parks and slides the window in itself: arming
            // the legacy placeholder cover as well flashed a dark card and unparked the real window on screen.
            // A restored window is never covered (owner decision 2026-12-14).
            if effect == planor::anim::Effect::Open && !animated {
                self.mark_cover(id);
            }
        }
        self.reveal()
    }
    /// Whether Planor draws `effect` for `id`: the replacement switch, the effect's own switch, Windows' reduced-motion
    /// setting and the per-app opt-out all allow it (`anim::effect_enabled`).
    fn anim_wanted(&self, effect: planor::anim::Effect, id: isize) -> bool {
        let hot = self.hot;
        if !hot.anim_native_replacement {
            return false;
        }
        let per = hot.anim_action_enabled(match effect.config_key() {
            "minimize" => "minimize",
            "fullscreen" => "fullscreen",
            _ => "open_close",
        });
        let exclude = self.cfg["animation"]["exclude_apps"].as_str().unwrap_or("");
        planor::anim::effect_enabled(
            hot.anim_enabled,
            per,
            self.windows_motion_on(),
            hot.anim_follow_reduced_motion,
            planor::anim::opted_out(&self.backend.process_name(id), exclude),
        )
    }
    /// Windows' "Animation effects" as the user has it: what it was when Planor switched the native animations off, else
    /// what it is now.
    fn windows_motion_on(&self) -> bool {
        if self.anim_global_applied {
            self.anim_user_motion
        } else {
            self.backend.os_animations_enabled()
        }
    }
    /// Reduced motion with scope "all": nothing Planor moves is animated (the slides of the neighbours and the scroll
    /// included, not only the sprites of the window effects).
    fn reduced_motion_stops_all_movement(&self) -> bool {
        self.hot.anim_follow_reduced_motion
            && self.hot.anim_reduced_motion_all
            && !self.windows_motion_on()
    }
    /// Switch the native Windows animation off for a window Planor now animates itself. Per window first (close,
    /// minimize and restore of this window); a window that refuses (elevated, another user) and every new window's
    /// open (the native open has already started when the show event arrives, so no per-window switch can stop it)
    /// use the global per-user setting, backed up and restored with the other system settings. Once per session.
    fn suppress_native_animation(&mut self, effect: planor::anim::Effect, id: isize) {
        // The same switches as the sprite: a program on the opt-out list, Windows' reduced-motion setting and the
        // per-effect switch all leave the native animation alone (otherwise the window would have none at all).
        if !self.anim_wanted(effect, id) {
            return;
        }
        let per_window = self.backend.set_transitions_disabled(id, true);
        if per_window {
            self.anim_transitions_disabled.insert(id);
        }
        if !self.anim_global_applied && (!per_window || self.hot.anim_open_close) {
            self.anim_user_motion = self.backend.os_animations_enabled();
            self.anim_global_applied = true;
            self.backend.disable_native_animations_globally();
        }
    }
    /// Give the user's native animation settings back (stop, pause, or a reload that turns `native_replacement`
    /// off). The next open applies the switches again. Both the global fallback and every per-window
    /// `TRANSITIONS_FORCEDISABLED` this session set are restored.
    fn restore_native_animations(&mut self) {
        let windows: Vec<isize> = self.anim_transitions_disabled.drain().collect();
        for id in windows {
            self.backend.set_transitions_disabled(id, false);
        }
        if self.anim_global_applied {
            self.backend.restore_native_animations_globally();
            self.anim_global_applied = false;
        }
    }
    /// Re-apply edited `[[rules]]` to the running daemon: windows that now match ignore/float are released
    /// back to their saved placement, and eligible windows matched by a new tile rule are tiled.
    fn apply_rule_changes(&mut self) {
        if self.blocked() || self.paused || self.locked {
            return;
        }
        self.rules_pending = false;
        let managed: Vec<isize> = self
            .strips
            .values()
            .flat_map(|s| s.columns.iter().flat_map(|c| c.members.iter().copied()))
            .collect();
        let mut released = false;
        let mut restores: Vec<(isize, Saved)> = Vec::new();
        for id in managed {
            let proc_name = {
                let p = self.backend.process_name(id);
                if p.is_empty() { None } else { Some(p) }
            };
            if matches!(
                self.matching_rule_action(id, proc_name.as_deref())
                    .as_deref(),
                Some("ignore" | "float")
            ) {
                if self.drag.as_ref().is_some_and(|d| d.id == id) {
                    self.drag = None;
                    self.dirty = true;
                }
                if self.lifted == Some(id) {
                    self.drop_lift();
                }
                if let Some(k) = self.owning(id) {
                    self.strips.get_mut(&k).unwrap().remove(id);
                }
                if let Some(saved) = self.journal.entries.remove(&id) {
                    restores.push((id, saved));
                }
                self.covering.remove(&id);
                released = true;
            }
        }
        if !restores.is_empty() {
            // One batched restore for all released windows: fences all, requests all clears, and
            // waits ONCE with one shared deadline instead of a per-window 750 ms wait.
            let refs: Vec<(isize, &Saved)> = restores.iter().map(|(id, s)| (*id, s)).collect();
            let results = self.backend.restore_window_batch(&refs);
            for ((id, saved), ok) in restores.into_iter().zip(results) {
                if ok {
                    self.backend.remove_recovery_cookie(id);
                } else {
                    // A hung app keeps its saved placement so a later stop or start can restore it.
                    self.journal.entries.insert(id, saved);
                }
            }
        }
        if released {
            for s in self.strips.values_mut() {
                s.fill_gaps();
            }
            if let Err(e) = self.journal.save() {
                crate::db::record_error(
                    "db_error",
                    "daemon::journal::save",
                    None,
                    None,
                    None,
                    format!("journal save after rule change failed: {e}"),
                );
            }
        }
        self.scan();
    }
    /// The tile a new window slides out from on monitor `name`: under the mouse (on this monitor) if
    /// it moved within 2 s, else the focused tile on this monitor; `None` when the monitor is empty.
    fn anim_origin(&mut self, name: &str) -> Option<isize> {
        let now = self.started.elapsed().as_millis() as u64;
        let pos = self.backend.cursor_pos();
        self.anim.observe_mouse(pos, now);
        let strip = self
            .desktop
            .and_then(|d| self.strips.get(&(d, name.to_string())));
        let under = self.last_tile_geometry.iter().find_map(|g| {
            let r = g.1;
            (pos.0 >= r.x
                && pos.0 < r.x + r.w
                && pos.1 >= r.y
                && pos.1 < r.y + r.h
                && strip.is_some_and(|s| s.locate(g.0).is_some()))
            .then_some(g.0)
        });
        let focused = strip.and_then(|s| s.active());
        planor::anim::pick_origin(self.anim.mouse_moved_ago(now), under, focused)
    }
    /// The neighbour tile a closing window slides back underneath on its monitor, or `None` when it is
    /// the last window on that monitor (which keeps the empty-screen edge animation).
    fn close_neighbour(strip: &Strip, id: isize) -> Option<isize> {
        let (col, mem) = strip.locate(id)?;
        if strip.columns.len() >= 2 {
            let neighbour_col = if col > 0 { col - 1 } else { 1 };
            let c = &strip.columns[neighbour_col];
            return c.members.get(c.active).copied();
        }
        let c = &strip.columns[col];
        if c.members.len() > 1 {
            let sibling = if mem > 0 { mem - 1 } else { 1 };
            return c.members.get(sibling).copied();
        }
        None
    }
    /// A window that just appeared and then moved itself (apps restore their saved position after showing,
    /// "new window struggling to keep the position"): put it back in its slot at once. Only for the first
    /// 2.5 s and at most 6 times, so an app that insists cannot start a tug of war.
    fn hold_newborn(&mut self, id: isize, r: Rect) {
        if self.backend.is_iconic(id)
            || !self.backend.is_visible(id)
            || (r.x <= -30000 && r.y <= -30000)
        {
            self.born.remove(&id);
            return;
        }
        if self
            .displays
            .iter()
            .any(|(_, _, mon)| crate::flagger::is_edge_parked_on_monitor(r, *mon))
            || self.is_parked_by_planor(id)
        {
            return;
        }
        let Some((t, n)) = self.born.get_mut(&id) else {
            return;
        };
        if t.elapsed() > Duration::from_millis(2500) || *n >= 6 {
            self.born.remove(&id);
            return;
        }
        if self.drag.is_some()
            || self.pad.is_some()
            || self.pad_scrolling
            || self.anim_until.is_some_and(|u| Instant::now() < u)
        {
            return;
        }
        let Some(&(_, want)) = self.placed.get(&id) else {
            return;
        };
        let park = self
            .displays
            .iter()
            .map(|m| m.2.x + m.2.w)
            .max()
            .unwrap_or(0)
            + 1024;
        let off = |a: i32, b: i32| (a - b).abs() > 2;
        if r.x != park
            && (off(r.x, want.x) || off(r.y, want.y) || off(r.w, want.w) || off(r.h, want.h))
        {
            *n += 1;
            if self.diag.enabled || crate::obs::active() {
                diag::trace(format!(
                    "NEWBORN {id} moved itself to {r:?}, back to {want:?} (#{n})"
                ));
            }
            self.instant = true;
            self.force_place = true;
            self.dirty = true;
        }
    }
    pub(crate) fn command(
        &mut self,
        cmd: Command,
        reload: &crossbeam_channel::Sender<toml::Value>,
    ) -> Result<String> {
        match cmd {
            Command::Gestures {
                action: crate::GestureAction::Mark { text },
            } => {
                return Ok(match self.gesture_rec.as_mut() {
                    Some(r) => {
                        r.push(serde_json::json!({ "kind": "mark", "text": text }));
                        "marked".into()
                    }
                    None => "not recording".into(),
                });
            }
            Command::Gestures {
                action: crate::GestureAction::Replay { file, step, gap_ms },
            } => {
                use planor::replay::{fits, identify, parse_events_jsonl, segments};
                let text = std::fs::read_to_string(&file)?;
                let segs: Vec<_> = segments(&parse_events_jsonl(&text))
                    .into_iter()
                    .filter(|s| {
                        step.as_ref()
                            .is_none_or(|w| s.label.to_lowercase().contains(&w.to_lowercase()))
                    })
                    .filter(|s| {
                        let g = identify(s);
                        s.label.is_empty()
                            || fits(&s.label, &g)
                            || (!s.previous.is_empty() && fits(&s.previous, &g))
                    })
                    .collect();
                let n = segs.len();
                // On its own thread, through the same event bus as the real touchpad, at the recorded pace.
                std::thread::spawn(move || {
                    for s in segs {
                        let t0 = s.frames.first().map(|f| f.0).unwrap_or(0);
                        let start = Instant::now();
                        for (t, p) in s.frames {
                            let due = start + Duration::from_micros((t - t0).max(0) as u64);
                            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                                std::thread::sleep(wait);
                            }
                            crate::win32::emit(Event::Contacts(if p.len() >= 3 {
                                p
                            } else {
                                vec![]
                            }));
                        }
                        crate::win32::emit(Event::Contacts(vec![]));
                        std::thread::sleep(Duration::from_millis(gap_ms));
                    }
                });
                return Ok(format!("replaying {n} gestures"));
            }
            Command::Gestures {
                action: crate::GestureAction::Stop,
            } => {
                let n = self.gesture_rec.as_ref().map(|r| r.events.len());
                self.write_gesture_recording();
                return Ok(match n {
                    Some(n) => format!("stopped, {n} events written"),
                    None => "not recording".into(),
                });
            }
            Command::Gestures {
                action: crate::GestureAction::Guide { .. } | crate::GestureAction::Analyze { .. },
            } => return Ok("runs in the client".into()),
            Command::Gestures {
                action:
                    crate::GestureAction::Record {
                        name,
                        seconds,
                        out,
                        passive,
                    },
            } => {
                let Some(out) = out else {
                    return Ok("no output path".into());
                };
                let cursor = self.backend.cursor_pos();
                let monitor = self
                    .displays
                    .iter()
                    .find(|m| contains(m.2, cursor))
                    .or(self.displays.first());
                let t = &self.cfg["touchpad"];
                self.gesture_rec = Some(GestureRec {
                    until: Instant::now() + Duration::from_secs(seconds.clamp(1, 600)),
                    out: out.clone(),
                    started_us: perf::qpc_us(),
                    meta: serde_json::json!({
                        "kind": "meta",
                        "schema": planor::replay::REPLAY_SCHEMA_VERSION,
                        "name": name,
                        "recorded": diag::stamp(),
                        "monitor": monitor.map(|m| serde_json::json!({
                            "name": m.0, "horizontal": m.2.horizontal(),
                            "bounds": [m.2.x, m.2.y, m.2.w, m.2.h],
                        })),
                        "axis_lock_deadzone": t["axis_lock_deadzone"].as_integer(),
                        "swipe_scroll_gain": t["swipe_scroll_gain"].as_float(),
                        "swipe_drag_gain": t["swipe_drag_gain"].as_float(),
                        "swipe_natural_direction": t["swipe_natural_direction"].as_bool(),
                    }),
                    events: vec![],
                    passive,
                });
                crate::input::RECORD_ALL.store(true, std::sync::atomic::Ordering::Relaxed);
                return Ok(format!("recording touchpad frames to {}", out.display()));
            }
            Command::Stop => {
                perf::SHUTTING_DOWN.store(true, std::sync::atomic::Ordering::Relaxed);
                self.clear_scroll_state();
                self.paused = true;
                // Queued open/close/minimize requests belong to scenes that will never be sent now.
                self.anim.clear_pending();
                // A failed renderer clear must not keep the daemon alive either (#133): restore regardless.
                let _ = self.clear();
                // The OS minimize/restore animations switched off for Planor's own animations go back first, so a
                // stop that leaves a window in the journal still restores the user's settings.
                self.restore_native_animations();
                // A window that cannot be restored (hung app, refused placement) stays in the recovery journal for
                // the next `planor stop` / start. Stop still succeeds: the pipe server only exits on a successful
                // stop, so failing here left the daemon running (#133).
                let restore_result = self.journal.restore(&self.backend);
                let _ = crate::region::clear_persisted_region_ownership_for_shutdown(
                    Duration::from_millis(500),
                );
                if restore_result.is_err() {
                    let kept = self.journal.entries.len();
                    let hint = retained_restore_hint(&self.journal.entries);
                    return Ok(format!(
                        "stopped; {kept} window(s) could not be restored and stay in the recovery journal ({hint})"
                    ));
                }
            }
            Command::Reload => {
                let old_rules = self.cfg.get("rules").cloned();
                self.cfg = self.backend.load_config()?;
                self.hot = HotCfg::from_toml(&self.cfg);
                self.config_version += 1;
                let diag_cfg = crate::db::DiagnosticsConfig::from_toml(&self.cfg);
                self.diag.enabled = diag_cfg.eff_spans();
                perf::set_diag_enabled(diag_cfg.eff_spans());
                crate::db::update_live_diag(diag_cfg.clone());
                crate::recorder::sync_with_config(&diag_cfg, crate::test_mode());
                let _ = reload.send(self.cfg.clone());
                // Hot-apply the settings whose effect lives in long-lived state, not only in HotCfg.
                if !(self.hot.anim_enabled && self.hot.anim_native_replacement) {
                    self.restore_native_animations();
                }
                for s in self.strips.values_mut() {
                    s.set_gap(self.hot.gap_px);
                    s.split = self.hot.first_pair_split;
                    s.share = self.hot.default_tile_share;
                }
                win32::apply_window_shadows(&self.journal.path, self.hot.disable_window_shadows);
                if old_rules.as_ref() != self.cfg.get("rules") {
                    self.rules_pending = true;
                }
                if self.rules_pending {
                    self.apply_rule_changes();
                }
                self.force_place = true;
                self.reveal()
            }
            Command::Pause => {
                self.clear_scroll_state();
                self.paused = true;
                self.sync_drag_alpha();
                // A request queued before the pause would play as a stale sprite on resume.
                self.anim.clear_pending();
                self.clear()?;
                self.restore_native_animations();
            }
            Command::Resume => {
                self.paused = false;
                if self.rules_pending {
                    self.apply_rule_changes();
                }
                self.scan()
            }
            Command::Pin if !self.blocked() => self.pin(),
            Command::PullOrphans if !self.blocked() => {
                let Some(dest) = self.key() else {
                    return Err("unknown desktop".into());
                };
                let Some((_, area, _)) = self.displays.iter().find(|m| m.0 == dest.1).cloned()
                else {
                    return Err("unknown monitor".into());
                };
                let mut ids: Vec<_> = self
                    .orphans
                    .iter()
                    .copied()
                    .filter(|id| self.owning(*id).is_some_and(|k| k.0 == dest.0))
                    .collect();
                ids.sort_unstable();
                if !ids.is_empty() {
                    for id in ids {
                        if let Some(k) = self.owning(id) {
                            self.strips.get_mut(&k).unwrap().remove(id)
                        }
                        self.orphans.remove(&id);
                        self.backend.show_no_activate(id);
                        // Stays in `homes`: it goes back to its own monitor once that one is attached again.
                        let minimum = self.backend.minimum(id, area.horizontal());
                        let s = self.home_strip(dest.clone(), area);
                        if !s.columns.is_empty() {
                            s.focus = s.columns.len() - 1;
                        }
                        s.insert(id, minimum);
                    }
                    self.reveal();
                    if let Some(active) = self.strips.get(&dest).and_then(|s| s.active()) {
                        self.activate_window(active);
                    }
                }
            }
            Command::Key { name } if name == "panic_exit" => {
                self.paused = true;
                self.clear()?;
                let restore_result = self.journal.restore(&self.backend);
                let _ = crate::region::clear_persisted_region_ownership_for_shutdown(
                    Duration::from_millis(500),
                );
                if restore_result.is_err() {
                    let kept = self.journal.entries.len();
                    return Ok(format!(
                        "exit; {kept} window(s) could not be restored and stay in the recovery journal"
                    ));
                }
            }
            Command::Key { name } if !self.blocked() => {
                let valid = matches!(
                    name.as_str(),
                    "focus_left"
                        | "focus_right"
                        | "focus_up"
                        | "focus_down"
                        | "move_left"
                        | "move_right"
                        | "stack_toggle"
                        | "toggle_group_mode"
                        | "toggle_pin"
                        | "focus_monitor_next"
                        | "focus_monitor_prev"
                );
                if !valid {
                    return Err(format!("unknown key action: {name}").into());
                }
                self.input = Some(Instant::now());
                self.input_qpc_us = Some(perf::qpc_us());
                self.keypress(&name);
                if !self.dirty {
                    self.input = None;
                    self.input_qpc_us = None;
                }
            }
            Command::State { json } => return self.state_snapshot(json),
            Command::Perf {
                reset,
                trace,
                seconds,
                json,
                ..
            } => {
                if reset {
                    perf::reset();
                    return Ok("ok".into());
                }
                if trace.is_some() {
                    return Ok(serde_json::to_string(&perf::export_chrome_trace(seconds))?);
                }
                let frame_telemetry = self
                    .diag
                    .command(Diagnostic::Live)
                    .ok()
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
                let report = perf::build_report(frame_telemetry);
                return if json {
                    Ok(serde_json::to_string_pretty(&report)?)
                } else {
                    Ok(perf::format_summary(&report))
                };
            }
            Command::Obs { action } => {
                return match action {
                    crate::ObsAction::Start { dir } => Ok(crate::obs::start(&dir)?),
                    crate::ObsAction::Stop => Ok(crate::obs::stop()?),
                    crate::ObsAction::Status => Ok(crate::obs::status()),
                    crate::ObsAction::Snapshot { seconds } => {
                        Ok(perf::export_obs_snapshot(std::path::Path::new(""), seconds))
                    }
                };
            }
            Command::Diag { action } => return self.diag.command(action),
            Command::Db { action } => {
                return match action {
                    crate::DbAction::Export { dest } => {
                        crate::db::export_live(dest.clone()).map_err(io::Error::other)?;
                        Ok(format!("exported {}", dest.display()))
                    }
                    crate::DbAction::Import { src } => {
                        crate::recorder::stop();
                        crate::db::import_live(src.clone()).map_err(io::Error::other)?;
                        self.cfg = self.backend.load_config()?;
                        self.hot = HotCfg::from_toml(&self.cfg);
                        self.config_version += 1;
                        let diag_cfg = crate::db::DiagnosticsConfig::from_toml(&self.cfg);
                        self.diag.enabled = diag_cfg.eff_spans();
                        perf::set_diag_enabled(diag_cfg.eff_spans());
                        crate::db::update_live_diag(diag_cfg.clone());
                        crate::recorder::sync_with_config(&diag_cfg, crate::test_mode());
                        let _ = reload.send(self.cfg.clone());
                        for s in self.strips.values_mut() {
                            s.set_gap(self.hot.gap_px);
                        }
                        win32::apply_window_shadows(
                            &self.journal.path,
                            self.hot.disable_window_shadows,
                        );
                        self.force_place = true;
                        self.reveal();
                        Ok(format!("imported {} and reloaded", src.display()))
                    }
                    crate::DbAction::Prune => {
                        let stats = crate::db::prune_live().map_err(io::Error::other)?;
                        Ok(serde_json::to_string_pretty(&stats)?)
                    }
                    _ => Ok("runs in the client".into()),
                };
            }
            _ => return Err("command unavailable".into()),
        }
        Ok("ok".into())
    }
    /// Rectangles of unmanaged app windows on a monitor. Test daemons share the desktop with the developer's
    /// own windows, which they treat as unmanaged; carving those out would hide every border they draw, so an
    /// isolated instance carves out only windows of the class named in PLANOR_HOLES (none if unset).
    pub(crate) fn state_snapshot(&self, json: bool) -> Result<String> {
        let park_x = self
            .displays
            .iter()
            .map(|m| m.2.x + m.2.w)
            .max()
            .unwrap_or(0)
            + 1024;
        let stack_peek = self.cfg["layout"]["stack_peek_px"]
            .as_integer()
            .unwrap_or(DEFAULT_STACK_PEEK as i64) as i32;
        let monitors: Vec<serde_json::Value> = self
            .displays
            .iter()
            .map(|(name, work, bounds)| {
                serde_json::json!({
                    "name": name,
                    "work": work,
                    "bounds": bounds,
                    "horizontal": bounds.horizontal(),
                })
            })
            .collect();

        let mut strips_json = Vec::new();
        let mut tiles_json = Vec::new();
        let mut parked_json = Vec::new();

        // The same debounced foreground id the render path uses (#107 parity): a raw
        // backend.foreground() read can see the transient NULL during a window activation.
        let focused_id = self.managed_foreground_id(self.last_foreground);
        for ((desk, name), strip) in &self.strips {
            if Some(*desk) != self.desktop {
                continue;
            }
            let cols: Vec<serde_json::Value> = strip
                .columns
                .iter()
                .enumerate()
                .map(|(idx, col)| {
                    serde_json::json!({
                        "index": idx,
                        "members": col.members,
                        "active_index": col.active,
                        "active_id": col.members.get(col.active).copied().unwrap_or(0),
                        "length": col.length,
                        "minimum": col.minimum(),
                        "frac": col.frac,
                    })
                })
                .collect();
            strips_json.push(serde_json::json!({
                "desktop": format!("{desk:032x}"),
                "monitor": name,
                "area": strip.area,
                "gap": strip.gap,
                "share": strip.share,
                "split": strip.split,
                "focus": strip.focus,
                "offset": strip.offset,
                "fullscreen_id": strip.fullscreen_id(),
                "columns": cols,
            }));

            let mon_bounds = self
                .displays
                .iter()
                .find(|m| &m.0 == name)
                .map(|m| m.2)
                .unwrap_or(strip.area);
            for (id, mut rect) in strip.rects(stack_peek) {
                let Some((ci, member_idx)) = strip.locate(id) else {
                    continue;
                };
                let fullscreen = strip.fullscreen_id() == Some(id);
                if fullscreen {
                    // A full-screen tile is the whole monitor (taskbar included), on landscape and
                    // portrait alike; the strip layout may have scrolled it by the taskbar offset.
                    rect = mon_bounds;
                } else {
                    rect = self.fitted_rect(strip, id, ci, rect);
                }
                let bound = if fullscreen { mon_bounds } else { strip.area };
                let preview = strip.columns[ci].members[strip.columns[ci].active] != id;
                let hidden = !strip.columns[ci].shown(member_idx);
                let clipped = rect.x < bound.x
                    || rect.y < bound.y
                    || rect.x + rect.w > bound.x + bound.w
                    || rect.y + rect.h > bound.y + bound.h;
                let parked = hidden || preview || clipped;
                let os_rect = self.backend.frame(id);
                let color = if fullscreen {
                    None
                } else if strip.columns[ci].members.len() > 1
                    && !preview
                    && focused_id.is_some_and(|f| strip.columns[ci].members.contains(&f))
                {
                    self.cfg["borders"]["stacked_color"].as_str()
                } else if focused_id == Some(id)
                    && name == &self.active
                    && strip.active() == Some(id)
                {
                    self.cfg["borders"]["focused_color"].as_str()
                } else {
                    None
                };
                tiles_json.push(serde_json::json!({
                    "id": id,
                    "monitor": name,
                    "column_index": ci,
                    "expected_rect": rect,
                    "bound": bound,
                    "os_rect": os_rect,
                    "color": color,
                    "fullscreen": fullscreen,
                    "preview": preview,
                    "hidden": hidden,
                    "pinned": false,
                    "parked": parked,
                }));
                if parked {
                    let reason = if hidden {
                        "hidden"
                    } else if preview {
                        "preview"
                    } else {
                        "clipped"
                    };
                    parked_json.push(serde_json::json!({
                        "id": id,
                        "monitor": name,
                        "expected_rect": rect,
                        "os_rect": os_rect,
                        "reason": reason,
                    }));
                }
            }
        }

        for &id in &self.pinned {
            let os_rect = self.backend.frame(id);
            let monitor = os_rect
                .and_then(|r| {
                    self.displays
                        .iter()
                        .find(|(_, _, b)| {
                            r.x >= b.x && r.x < b.x + b.w && r.y >= b.y && r.y < b.y + b.h
                        })
                        .map(|m| m.0.clone())
                })
                .unwrap_or_default();
            let rect = os_rect.unwrap_or_default();
            tiles_json.push(serde_json::json!({
                "id": id,
                "monitor": monitor,
                "column_index": serde_json::Value::Null,
                "expected_rect": rect,
                "bound": rect,
                "os_rect": os_rect,
                "color": self.cfg["borders"]["pinned_color"].as_str(),
                "fullscreen": false,
                "preview": false,
                "hidden": false,
                "pinned": true,
                "parked": false,
            }));
        }

        let mut pinned: Vec<isize> = self.pinned.iter().copied().collect();
        pinned.sort_unstable();
        let mut orphans: Vec<isize> = self.orphans.iter().copied().collect();
        orphans.sort_unstable();
        let homes: BTreeMap<String, String> = self
            .homes
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect();

        if !json {
            let mut lines = Vec::new();
            lines.push(format!(
                "Planor state: uptime={}ms cfg_v={} seq={} paused={} locked={} test_mode={} active={} park_x={}",
                self.started.elapsed().as_millis(),
                self.config_version,
                self.seq,
                self.paused,
                self.locked,
                crate::test_mode(),
                self.active,
                park_x
            ));
            lines.push(format!(
                "monitors={} strips={} tiles={} parked={} pinned={} orphans={}",
                monitors.len(),
                strips_json.len(),
                tiles_json.len(),
                parked_json.len(),
                pinned.len(),
                orphans.len()
            ));
            for ((desk, name), s) in &self.strips {
                if Some(*desk) != self.desktop {
                    continue;
                }
                lines.push(format!(
                    "  strip {} cols={} focus={} offset={} area={:?}",
                    name,
                    s.columns.len(),
                    s.focus,
                    s.offset,
                    s.area
                ));
            }
            return Ok(lines.join("\n"));
        }

        let payload = serde_json::json!({
            "schema_version": 1,
            "uptime_ms": self.started.elapsed().as_millis() as u64,
            "config_version": self.config_version,
            "pid": std::process::id(),
            "instance": crate::instance(),
            "test_mode": crate::test_mode(),
            "paused": self.paused,
            "locked": self.locked,
            "seq": self.seq,
            "active_desktop": self.desktop.map(|d| format!("{d:032x}")),
            "active_monitor": self.active,
            "park_x": park_x,
            "stalls": perf::stall_count(),
            "video_recorder_running": crate::recorder::is_running(),
            "auto_flagger_level": crate::db::current_diag().eff_flagger_level().as_str(),
            "auto_flagger_pixel_running": crate::recorder::is_pixel_flagger_running(),
            "auto_flagger_flags": crate::flagger::total_flags(),
            "monitors": monitors,
            "strips": strips_json,
            "tiles": tiles_json,
            "parked": parked_json,
            "pinned": pinned,
            "orphans": orphans,
            "homes": homes,
        });
        Ok(serde_json::to_string_pretty(&payload)?)
    }
    fn holes(&self) -> Vec<Rect> {
        let _span = perf::SpanGuard::new(perf::SpanKind::DaemonHoles);
        if crate::fault::is(crate::fault::Fault::NoHoles) {
            return vec![];
        }
        let Some(only) = self.backend.holes_class_filter() else {
            return vec![];
        };
        let park_x = self
            .displays
            .iter()
            .map(|m| m.2.x + m.2.w)
            .max()
            .unwrap_or(0)
            + 1024;
        let mut managed_above: Vec<Rect> = Vec::new();
        let mut out: Vec<Rect> = Vec::new();
        // The window being dragged or resized is a real window, and the overlay (topmost) paints stand-ins of
        // its neighbours and of its own old tile over it. Cut a hole over its live frame so it stays on top.
        if let Some(d) = self.drag.as_ref()
            && (d.moved || d.resizing)
            && !d.visuals_cleared
            && let Some(r) = self.backend.frame(d.id)
        {
            out.push(r);
        }
        // `windows()` yields top-to-bottom Z-order. Only the portion of an unmanaged window / system
        // flyout NOT occluded by managed tiles above it should punch a hole in the overlay; an
        // unmanaged app sitting behind managed tiles must not erase their focus borders.
        for w in self.backend.windows() {
            let is_managed = self.owning(w).is_some_and(|k| Some(k.0) == self.desktop)
                || (self.pinned.contains(&w) && self.backend.on_current_desktop(w));
            if is_managed {
                if self.backend.is_visible(w)
                    && !self.backend.is_iconic(w)
                    && !self.backend.is_cloaked(w)
                    && let Some(r) = self.backend.frame(w)
                    && r.x < park_x - 2
                {
                    managed_above.push(r);
                }
                continue;
            }
            // The dragged window is lifted topmost on purpose; it already has its own hole above, so it must not be
            // counted again as a floating occluder (which would also punch it out of the zone drawn over it).
            if self.owning(w).is_some() || self.pinned.contains(&w) || self.lifted == Some(w) {
                continue;
            }
            if !self.backend.overlay_occluder(w) {
                continue;
            }
            if !only.as_ref().is_none_or(|c| self.backend.class_of(w) == *c) {
                continue;
            }
            let Some(r) = self.backend.frame(w) else {
                continue;
            };
            for piece in subtract_rects(r, &managed_above) {
                if self.displays.iter().any(|m| {
                    piece.x < m.2.x + m.2.w
                        && piece.x + piece.w > m.2.x
                        && piece.y < m.2.y + m.2.h
                        && piece.y + piece.h > m.2.y
                }) {
                    out.push(piece);
                }
            }
        }
        out
    }
    /// Rule: no window sits behind a tiled one. Unmanaged windows and PiP (topmost or not) stay in front of every
    /// tile: any such window found below a managed tile in z-order is raised, without taking focus.
    pub(crate) fn keep_unmanaged_in_front(&mut self) {
        if self.drag.is_some() || self.pad.is_some() {
            return;
        }
        let isolated = self.backend.isolated_instance();
        let own_pid = std::process::id();
        let mut seen_tile = false;
        let mut behind: Vec<isize> = Vec::new();
        for w in self.backend.windows() {
            let managed = self.owning(w).is_some_and(|k| Some(k.0) == self.desktop)
                || (self.pinned.contains(&w) && self.backend.on_current_desktop(w));
            if managed {
                if self.backend.is_visible(w) && !self.backend.is_iconic(w) {
                    seen_tile = true;
                }
                continue;
            }
            if seen_tile
                && self.owning(w).is_none()
                && !self.pinned.contains(&w)
                && self.backend.overlay_occluder(w)
                && raise_unmanaged_in_front(isolated, self.backend.get_window_pid(w), own_pid)
            {
                // Never wait for a hung app on the daemon thread: the raise would block until it recovers.
                if self.backend.is_hung(w) {
                    if self.diag.enabled || crate::obs::active() {
                        diag::trace(format!("RAISE {w} skipped: hung app"));
                    }
                    continue;
                }
                behind.push(w);
            }
        }
        // Bottom first, so their relative order is kept.
        for w in behind.into_iter().rev() {
            self.backend.raise_no_activate(w);
        }
    }
    pub(crate) fn tick(&mut self) -> Result<()> {
        crate::win32::MOVE_CAPTURE.store(
            self.drag.as_ref().is_some_and(|d| d.moved) || self.pad.is_some(),
            std::sync::atomic::Ordering::Release,
        );
        self.follow_group_badge();
        self.expire_fling_osd();
        // The origin rule needs to know when the mouse last moved, not just where it is when a window opens.
        if self.hot.anim_native_replacement && self.hot.anim_enabled {
            let now = self.started.elapsed().as_millis() as u64;
            self.anim.observe_mouse(self.backend.cursor_pos(), now);
        }
        if self.drag.is_none() {
            self.drop_lift();
        }
        if let Some((_, _, _, at0)) = self.edge_latch {
            let now = self.backend.cursor_pos();
            if (now.0 - at0.0).abs() + (now.1 - at0.1).abs() > EDGE_LATCH_JITTER_PX {
                self.release_edge_latch();
            }
        }
        if self.wheel_fingers != 0 {
            let idle = self.wheel_mode_at.elapsed();
            // The sequence is the scroll burst that follows the clicks: it ends when the wheel pauses (or when nothing
            // was scrolled at all for a couple of seconds).
            if (self.wheel_mode_scrolled && idle > Duration::from_millis(600))
                || idle > Duration::from_millis(2500)
            {
                self.end_wheel_mode();
            }
        }
        if self.locked {
            return Ok(());
        }
        self.retry_capture_failures();
        self.check_unmarked_damaged_regions();
        // Own-process windows (Win+W note box, Settings) are skipped by WINEVENT_SKIPOWNPROCESS,
        // so poll foreground changes here to remove/restore the focus highlight promptly.
        // Debounce transient NULL foregrounds (common during window activation) for 2 ticks so
        // the focus border does not blink off and back on.
        if !self.pad_scrolling && self.settle.is_none() && self.pad.is_none() {
            let fg = self.backend.foreground();
            if self.self_activated.is_some_and(|(target, at)| {
                at.elapsed() > Duration::from_millis(250)
                    || (fg != 0 && (fg == target || self.managed_foreground_id(fg) == Some(target)))
            }) {
                self.self_activated = None;
            }
            if fg == 0 {
                if self.last_foreground != 0 {
                    self.null_fg_ticks = self.null_fg_ticks.saturating_add(1);
                    if self.null_fg_ticks >= 2 {
                        self.last_foreground = 0;
                        self.dirty = true;
                    }
                }
            } else {
                self.null_fg_ticks = 0;
                if fg != self.last_foreground {
                    self.last_foreground = fg;
                    self.dirty = true;
                }
                if !self.blocked()
                    && self.inertia.is_none()
                    && self.drag.is_none()
                    && !self.has_pending_self_activation()
                    && let Some(managed_id) = self.managed_foreground_id(fg)
                {
                    let active_id = self
                        .key()
                        .and_then(|k| self.strips.get(&k))
                        .and_then(|s| s.active());
                    if self.scroll_hold_fg == Some(managed_id) {
                        // 3-finger scroll settled without autofocus (#76): keep the scrolled view
                        // until OS foreground actually moves to a different window.
                    } else {
                        self.scroll_hold_fg = None;
                        if active_id != Some(managed_id) {
                            self.select(managed_id);
                            let visible = self
                                .owning(managed_id)
                                .and_then(|k| self.strips.get(&k))
                                .is_some_and(|s| s.in_view(managed_id));
                            if visible {
                                self.dirty = true;
                            } else {
                                self.action = "scroll";
                                self.reveal();
                            }
                        }
                    }
                }
            }
        }
        // An unmanaged window appearing, moving or closing changes what the overlay must stay clear of.
        if std::mem::take(&mut self.holes_stale)
            || crate::win32::take_holes_refresh_request()
            || self.holes_checked.elapsed() >= Duration::from_millis(200)
        {
            self.holes_checked = Instant::now();
            if self.holes() != self.last_holes {
                self.dirty = true
            }
        }
        // Explorer reserves a monitor's taskbar space after the display change that brings the monitor back,
        // so the work area read by `topology` can still be the whole monitor. Nothing else re-reads it, and the
        // strip would keep tiles running under the taskbar. Re-run topology when the work areas differ.
        if self.deadline.is_none() && self.monitors_checked.elapsed() >= Duration::from_millis(500)
        {
            self.monitors_checked = Instant::now();
            if self.displays != self.backend.monitors() {
                self.deadline = Some(Instant::now() + Duration::from_millis(1500));
            }
        }
        if self.deadline.is_some_and(|t| Instant::now() >= t) {
            self.deadline = None;
            if self.diag.enabled || crate::obs::active() {
                diag::trace("TOPOLOGY rescan (work areas or monitors changed)");
            }
            self.topology();
            self.scan();
            if self.rules_pending {
                self.apply_rule_changes();
            }
        }
        if self.desktop_checked.elapsed() >= Duration::from_millis(150) {
            self.desktop_checked = Instant::now();
            let d = self.backend.current_desktop();
            // A failed query (explorer.exe down or restarting) is "unknown", not "another desktop": clearing here
            // set `desktop = None`, which blocks the whole engine until explorer returned (2026-12-10 note #16).
            if d.is_some() && d != self.desktop {
                if self.diag.enabled || crate::obs::active() {
                    // #56: a virtual-desktop switch (or a failed desktop query, `None`) clears every visual.
                    diag::trace(format!(
                        "CLEAR reason=desktop from={:?} to={d:?}",
                        self.desktop.map(|v| format!("{v:032x}"))
                    ));
                }
                self.clear()?;
                self.desktop = d;
                self.placed.clear();
                self.instant = true;
                self.scan();
                if self.rules_pending {
                    self.apply_rule_changes();
                }
            }
        }
        self.refresh();
        if self
            .gesture_rec
            .as_ref()
            .is_some_and(|r| Instant::now() >= r.until)
        {
            self.write_gesture_recording();
        }
        if self
            .pad
            .as_ref()
            .is_some_and(|p| p.last_contact.elapsed() > Duration::from_millis(800))
        {
            self.pad_end()
        }
        // Momentum normally runs on `fast_tick`; this keeps it going if the fast timer is not wired (tests).
        if self
            .inertia
            .is_some_and(|(_, _, last, _)| last.elapsed() >= Duration::from_millis(30))
        {
            self.pad_inertia()
        }
        if self.settle.is_some_and(|t| Instant::now() >= t) {
            self.pad_settle()
        }
        if self.drag.is_some() && !self.blocked() {
            self.drag_update_inner(true, true)
        }
        self.run_auto_flagger();
        Ok(())
    }
    fn run_auto_flagger(&mut self) {
        let diag = crate::db::current_diag();
        let level = diag.eff_flagger_level();
        if level == crate::db::FlaggerLevel::Off || self.paused || self.locked {
            crate::flagger::clear_scene();
            return;
        }
        let Some(interval) = crate::flagger::daemon_poll_interval(level) else {
            return;
        };
        if self.last_flagger.elapsed() < interval {
            return;
        }
        self.last_flagger = Instant::now();

        let deep_os = level >= crate::db::FlaggerLevel::Standard;
        let settled = self.drag.is_none()
            && self.pad.is_none()
            && self.edge_latch.is_none()
            && self.inertia.is_none()
            && self.settle.is_none()
            && !self.dirty
            && !self.last_scene_live
            && self
                .anim_until
                .is_none_or(|u| Instant::now() >= u + Duration::from_millis(350));
        let stack_peek = self.cfg["layout"]["stack_peek_px"]
            .as_integer()
            .unwrap_or(DEFAULT_STACK_PEEK as i64) as i32;
        let stroke_px = self.cfg["borders"]["width_px"].as_integer().unwrap_or(3) as i32;
        let focused_rgb = self.cfg["borders"]["focused_color"]
            .as_str()
            .and_then(crate::flagger::parse_hex_rgb)
            .unwrap_or([0x3B, 0x82, 0xF6]);
        let stacked_rgb = self.cfg["borders"]["stacked_color"]
            .as_str()
            .and_then(crate::flagger::parse_hex_rgb)
            .unwrap_or([0xA8, 0x55, 0xF7]);
        let pinned_rgb = self.cfg["borders"]["pinned_color"]
            .as_str()
            .and_then(crate::flagger::parse_hex_rgb)
            .unwrap_or([0xF5, 0x9E, 0x0B]);

        let monitors: Vec<crate::flagger::MonitorSnap> = self
            .displays
            .iter()
            .enumerate()
            .map(|(idx, (name, work, bounds))| crate::flagger::MonitorSnap {
                index: idx as i64,
                name: name.clone(),
                bounds: *bounds,
                work: *work,
                taskbar_rects: crate::flagger::taskbar_rects_for_monitor(*bounds, *work),
            })
            .collect();

        let focused_id = self.managed_foreground_id(self.last_foreground);
        let mut tiles = Vec::new();
        let mut borders = Vec::new();

        for ((desk, name), strip) in &self.strips {
            if Some(*desk) != self.desktop {
                continue;
            }
            let mon_idx = monitors
                .iter()
                .find(|m| &m.name == name)
                .map(|m| m.index)
                .unwrap_or(0);
            let mon_bounds = self
                .displays
                .iter()
                .find(|m| &m.0 == name)
                .map(|m| m.2)
                .unwrap_or(strip.area);
            for (id, mut rect) in strip.rects(stack_peek) {
                let Some((ci, member_idx)) = strip.locate(id) else {
                    continue;
                };
                let fullscreen = strip.fullscreen_id() == Some(id);
                if fullscreen {
                    // A full-screen tile is the whole monitor (taskbar included), on landscape and
                    // portrait alike; the strip layout may have scrolled it by the taskbar offset.
                    rect = mon_bounds;
                } else {
                    rect = self.fitted_rect(strip, id, ci, rect);
                }
                let bound = if fullscreen { mon_bounds } else { strip.area };
                let preview = strip.columns[ci].members[strip.columns[ci].active] != id;
                let hidden = !strip.columns[ci].shown(member_idx);
                let clipped = rect.x < bound.x
                    || rect.y < bound.y
                    || rect.x + rect.w > bound.x + bound.w
                    || rect.y + rect.h > bound.y + bound.h;
                let parked = hidden || preview || clipped;
                let is_focused =
                    focused_id == Some(id) && name == &self.active && strip.active() == Some(id);
                let proc_name = {
                    let p = self.backend.process_name(id);
                    if p.is_empty() { None } else { Some(p) }
                };
                let rule_action = self.matching_rule_action(id, proc_name.as_deref());
                let (actual_os, is_elevated, is_cloaked, is_minimized, is_alive, is_on_desk) =
                    if deep_os {
                        (
                            self.backend.frame(id),
                            self.backend
                                .get_window_pid(id)
                                .and_then(crate::db::is_process_elevated),
                            self.backend.is_cloaked(id),
                            self.backend.is_iconic(id),
                            self.backend.is_window(id),
                            self.backend.on_current_desktop(id),
                        )
                    } else {
                        (None, None, false, false, true, true)
                    };
                if !fullscreen && !parked && !hidden {
                    let b_rgb = if strip.columns[ci].members.len() > 1
                        && !preview
                        && focused_id.is_some_and(|f| strip.columns[ci].members.contains(&f))
                    {
                        Some(stacked_rgb)
                    } else if is_focused {
                        Some(focused_rgb)
                    } else {
                        None
                    };
                    if let Some(rgb) = b_rgb {
                        // The overlay draws the border on the computed tile rect (clipped to the work area),
                        // not on the app's real frame: a window frame that reports 1 px outside the work area
                        // (DWM invisible borders) must not be reported as a border bleeding onto a neighbour.
                        borders.push(crate::flagger::BorderSnap {
                            hwnd: id,
                            monitor_index: mon_idx,
                            rect,
                            stroke_px,
                            rgb,
                        });
                    }
                }
                tiles.push(crate::flagger::TileSnap {
                    hwnd: id,
                    monitor_index: mon_idx,
                    monitor_name: name.clone(),
                    expected: rect,
                    actual_os,
                    parked,
                    hidden,
                    fullscreen,
                    focused: is_focused,
                    stacked_inactive: preview,
                    process_name: proc_name,
                    rule_action,
                    is_elevated,
                    is_cloaked,
                    is_minimized,
                    is_alive,
                    is_on_current_desktop: is_on_desk,
                });
            }
        }
        for &id in &self.pinned {
            if let Some(r) = self.backend.frame(id) {
                let mon_idx = monitors
                    .iter()
                    .find(|m| {
                        r.x >= m.bounds.x
                            && r.x < m.bounds.x + m.bounds.w
                            && r.y >= m.bounds.y
                            && r.y < m.bounds.y + m.bounds.h
                    })
                    .map(|m| m.index)
                    .unwrap_or(0);
                borders.push(crate::flagger::BorderSnap {
                    hwnd: id,
                    monitor_index: mon_idx,
                    rect: r,
                    stroke_px,
                    rgb: pinned_rgb,
                });
            }
        }

        let mut unmanaged_above = Vec::new();
        if deep_os && let Some(only) = self.backend.holes_class_filter() {
            let park_x = self
                .displays
                .iter()
                .map(|m| m.2.x + m.2.w)
                .max()
                .unwrap_or(0)
                + 1024;
            let mut managed_above: Vec<Rect> = Vec::new();
            for w in self.backend.windows() {
                let is_managed = self.owning(w).is_some_and(|k| Some(k.0) == self.desktop)
                    || (self.pinned.contains(&w) && self.backend.on_current_desktop(w));
                if is_managed {
                    if self.backend.is_visible(w)
                        && !self.backend.is_iconic(w)
                        && !self.backend.is_cloaked(w)
                        && let Some(r) = self.backend.frame(w)
                        && r.x < park_x - 2
                    {
                        managed_above.push(r);
                    }
                    continue;
                }
                if self.owning(w).is_some() || self.pinned.contains(&w) || self.lifted == Some(w) {
                    continue;
                }
                if !self.backend.overlay_occluder(w) {
                    continue;
                }
                if !only.as_ref().is_none_or(|c| self.backend.class_of(w) == *c) {
                    continue;
                }
                let Some(r) = self.backend.frame(w) else {
                    continue;
                };
                let p = self.backend.process_name(w);
                let pname = if p.is_empty() { None } else { Some(p) };
                for piece in subtract_rects(r, &managed_above) {
                    if self.displays.iter().any(|m| {
                        piece.x < m.2.x + m.2.w
                            && piece.x + piece.w > m.2.x
                            && piece.y < m.2.y + m.2.h
                            && piece.y + piece.h > m.2.y
                    }) {
                        unmanaged_above.push(crate::flagger::UnmanagedSnap {
                            hwnd: w,
                            rect: piece,
                            process_name: pname.clone(),
                        });
                    }
                }
            }
        }

        let snap = crate::flagger::SceneSnapshot {
            qpc_us: perf::qpc_us(),
            seq: self.seq as i64,
            settled,
            monitors,
            tiles,
            borders,
            holes: self.last_holes.clone(),
            unmanaged_above,
        };
        crate::flagger::evaluate_and_emit_daemon(&snap, &diag);
        if level >= crate::db::FlaggerLevel::Deep {
            crate::flagger::publish_scene(Arc::new(snap));
        } else {
            crate::flagger::clear_scene();
        }
    }
    fn matching_rule_action(&self, id: isize, proc_name: Option<&str>) -> Option<String> {
        let rules = self.cfg.get("rules")?.as_array()?;
        let cls = self.backend.class_of(id);
        for r in rules {
            let p_pat = r.get("process").and_then(|v| v.as_str());
            let c_pat = r.get("class").and_then(|v| v.as_str());
            if p_pat.is_none() && c_pat.is_none() {
                continue;
            }
            let p_ok =
                p_pat.is_none_or(|pat| proc_name.is_some_and(|p| p.eq_ignore_ascii_case(pat)));
            let c_ok = c_pat.is_none_or(|pat| cls.eq_ignore_ascii_case(pat));
            if p_ok && c_ok {
                return r
                    .get("action")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
            }
        }
        None
    }
    /// Write a finished `planor gestures record` capture: one meta line, then one line per event in time
    /// order: `contacts` frames (an empty `pts` is a lift), `button` clicks and `mark` step labels, each with
    /// `t` in microseconds from the start. The format `replay` and the tests read.
    pub(crate) fn write_gesture_recording(&mut self) {
        let Some(rec) = self.gesture_rec.take() else {
            return;
        };
        crate::input::RECORD_ALL.store(false, std::sync::atomic::Ordering::Relaxed);
        let mut text = format!("{}\n", rec.meta);
        for e in &rec.events {
            text += &format!("{e}\n");
        }
        let result = std::fs::write(&rec.out, text);
        if self.diag.enabled || crate::obs::active() {
            diag::trace(format!(
                "GESTURES recorded {} events to {} ({result:?})",
                rec.events.len(),
                rec.out.display()
            ));
        }
    }
    /// True while the strip moves by itself (momentum or drag edge-scroll) and should be stepped at frame rate.
    pub(crate) fn wants_fast_tick(&self) -> bool {
        self.inertia.is_some()
            || self.drag.as_ref().is_some_and(|d| {
                // Any carried window: its border and hole follow the real window every frame, not every slow tick.
                !d.resizing && d.moved
            })
    }
    /// One frame-rate step (about 8 ms): momentum after a swipe, drag edge-scrolling, or dwell check.
    pub(crate) fn fast_tick(&mut self) {
        if self.locked {
            return;
        }
        if self.inertia.is_some() {
            self.pad_inertia()
        }
        if self.blocked() {
            return;
        }
        let Some((scrolling, carried)) = self.drag.as_ref().map(|d| {
            (
                !d.resizing
                    && d.moved
                    && (d.edge_scroll_at.is_some()
                        || d.dwell_since.is_some()
                        || d.zone_since.is_some()),
                !d.resizing && d.moved,
            )
        }) else {
            return;
        };
        if scrolling {
            self.drag_update();
        } else if carried {
            // Nothing scrolls or dwells, but the carried window's border and hole must still follow it every frame.
            self.drag_update_inner(false, false);
        }
        // The hole (and so the border) over the carried window follows the real frame now, not at the next slow tick.
        if carried && std::mem::take(&mut self.holes_stale) {
            self.holes_checked = Instant::now();
            if self.holes() != self.last_holes {
                self.dirty = true;
            }
        }
        // The border is painted from the real frame: when the window's last movement left it somewhere other
        // than the painted border (no further event arrives once it rests), repaint at the resting position.
        if carried
            && let Some((painted, _)) = self.last_drag_border
            && let Some(id) = self.drag.as_ref().map(|d| d.id)
            && let Some(frame) = self.backend.frame(id)
            && frame != painted
        {
            self.dirty = true;
        }
    }
    fn refresh(&mut self) {
        self.observe_button();
        if self.blocked() {
            return;
        }
        self.release_held_births();
        self.retry_pending_shows();
        if self.last_scan.elapsed() >= Duration::from_secs(1) {
            self.last_scan = Instant::now();
            for id in self.backend.windows() {
                if self.owning(id).is_none() {
                    self.add(id)
                }
            }
        }
        if self.hot.focus_follows_mouse
            && !self.pad_scrolling
            && self.settle.is_none()
            && self.inertia.is_none()
            && self.pad.is_none()
            && self.drag.is_none()
        {
            let (px, py) = self.backend.cursor_pos();
            if self.last_cursor != Some((px, py)) {
                self.last_cursor = Some((px, py));
                let id = self.backend.window_at_point(px, py);
                if self.owning(id).is_some() && self.backend.foreground() != id {
                    self.select(id);
                    self.activate_window(id);
                    self.dirty = true
                }
            }
        }
    }
    /// Retry windows whose journal capture was not durable yet. They were never managed or
    /// parked (no durable record), so retry them on the next tick; the capture path is bounded.
    fn retry_capture_failures(&mut self) {
        if self.capture_retry.is_empty() || self.blocked() {
            return;
        }
        let ids: Vec<isize> = self.capture_retry.iter().copied().collect();
        for id in ids {
            if !self.backend.is_window(id) {
                self.capture_retry.remove(&id);
                self.skipped.remove(&id);
                continue;
            }
            if self.owning(id).is_some()
                || !self.backend.eligible(id, &self.cfg)
                || !self.backend.on_current_desktop(id)
                || self.pinned.contains(&id)
                || self.orphans.contains(&id)
                || self.birth_held_by_user(id)
            {
                continue;
            }
            self.capture_retry.remove(&id);
            self.skipped.remove(&id);
            self.add_with_frame(id, None, true, false, planor::anim::Effect::Open, None);
        }
    }

    pub(crate) fn scan(&mut self) {
        let _span = perf::SpanGuard::new(perf::SpanKind::DaemonScan);
        let mut candidates: Vec<(isize, Option<Rect>)> = {
            let _phase = perf::SpanGuard::new(perf::SpanKind::DaemonScanEnumerate);
            if self.blocked() {
                Vec::new()
            } else {
                self.backend
                    .windows()
                    .into_iter()
                    .filter(|&id| {
                        self.owning(id).is_none()
                            && !self.skipped.contains(&id)
                            && !self.held_births.contains_key(&id)
                            && !self.pinned.contains(&id)
                            && self.backend.eligible(id, &self.cfg)
                            && self.backend.on_current_desktop(id)
                    })
                    .map(|id| (id, self.backend.frame(id)))
                    .collect()
            }
        };
        candidates.sort_by_key(|(_, rect)| {
            rect.map(|r| {
                let portrait = self.displays.iter().any(|(_, b, _)| {
                    r.x >= b.x
                        && r.x < b.x + b.w
                        && r.y >= b.y
                        && r.y < b.y + b.h
                        && !b.horizontal()
                });
                if portrait { r.y } else { r.x }
            })
        });
        let before: HashSet<isize> = self.journal.entries.keys().copied().collect();
        self.journal.begin_batch();
        let _manage_phase = perf::SpanGuard::new(perf::SpanKind::DaemonScanManage);
        for (id, rect) in candidates {
            // Each window is its own bounded step; a 40-window startup scan takes ~300 ms in total and was reported
            // as a daemon stall on every start. One window blocking for the threshold still is one.
            perf::heartbeat_daemon();
            // A window carried under a held mouse button (a torn-off tab) is managed after the release, also when a scan
            // (startup, a topology change) finds it first.
            if self.birth_held_by_user(id) {
                continue;
            }
            self.add_with_frame(id, rect, false, true, planor::anim::Effect::Open, None)
        }
        if let Err(e) = self.journal.end_batch() {
            crate::db::record_error(
                "db_error",
                "daemon::journal::save",
                None,
                None,
                None,
                format!("journal batch save failed; unmanaging new windows: {e}"),
            );
            let unsaved: Vec<isize> = self
                .journal
                .entries
                .keys()
                .copied()
                .filter(|id| !before.contains(id))
                .collect();
            for id in unsaved {
                self.journal.entries.remove(&id);
                self.backend.remove_recovery_cookie(id);
                if let Some(k) = self.owning(id) {
                    self.strips.get_mut(&k).unwrap().remove(id);
                }
                self.skipped.insert(id);
                self.capture_retry.insert(id);
            }
        }
        self.select(self.backend.foreground());
        self.reveal()
    }
    fn check_unmarked_damaged_regions(&mut self) {
        // Unit tests use SimBackend/scripted ticks; the detector is covered by direct Win32 tests.
        if cfg!(test) {
            return;
        }
        if self.last_region_check.elapsed() < Duration::from_millis(1000) {
            return;
        }
        self.last_region_check = Instant::now();
        let mut ids: Vec<isize> = Vec::new();
        for strip in self.strips.values() {
            for col in &strip.columns {
                for &id in &col.members {
                    if ids.len() < 128 {
                        ids.push(id);
                    }
                }
            }
        }
        ids.sort_unstable();
        ids.dedup();
        ids.truncate(128);
        for id in ids {
            let _ = crate::win32::report_damaged_unmarked_region(id, self.seq as i64);
        }
    }

    fn settle_pending_rolls(&mut self) {
        let mut settled_any = false;
        for s in self.strips.values_mut() {
            if s.columns.iter().any(|c| c.frac != 0.0) {
                s.settle_roll();
                settled_any = true;
            }
        }
        if settled_any {
            self.dirty = true;
        }
    }
    fn clear_scroll_state(&mut self) {
        if !self.pad_scrolling && (self.settle.is_some() || self.inertia.is_some()) {
            self.settle_pending_rolls();
        }
        self.scroll_start_focus = None;
        self.scroll_dpi = None;
        self.inertia = None;
        self.wheel_mode = None;
        self.settle = None;
        self.scroll_hold_fg = None;
    }
    fn select(&mut self, id: isize) {
        self.clear_scroll_state();
        if let Some((desk, name)) = self.owning(id)
            && Some(desk) == self.desktop
        {
            self.active = name.clone();
            self.strips.get_mut(&(desk, name)).unwrap().select(id)
        }
    }
    pub(crate) fn topology(&mut self) {
        let _span = perf::SpanGuard::new(perf::SpanKind::DaemonTopology);
        let started = Instant::now();
        self.monitors_checked = Instant::now();
        self.max_refresh_hz = self.backend.max_refresh_hz();
        let old = std::mem::replace(&mut self.displays, self.backend.monitors());
        let orphans_before = self.orphans.len();
        let homes_before = self.homes.len();
        let mut drag_cancelled = false;
        if old != self.displays {
            crate::win32::set_taskbars(
                self.displays
                    .iter()
                    .flat_map(|(_, work, bounds)| subtract_rects(*bounds, &[*work]))
                    .collect(),
            );
            self.topology_gen = self.topology_gen.wrapping_add(1);
            // #114, #116: a topology change cancels any in-flight drag and invalidates its timers.
            if self.drag.take().is_some() | self.pad.take().is_some() {
                drag_cancelled = true;
                self.flung = false;
                self.gesture = Default::default();
            }
        }
        self.displays_arc = Arc::from(self.displays.as_slice());
        if old != self.displays && crate::db::writer_is_active() {
            let now_qpc = crate::perf::qpc_us();
            let all_bounds: Vec<Rect> = self.displays.iter().map(|m| m.2).collect();
            for (idx, (dev, work, bounds)) in self.displays.iter().enumerate() {
                let (dpi, hz) =
                    crate::db::query_screen_metrics(dev, bounds.x, bounds.y, bounds.w, bounds.h);
                let scale_pct = ((dpi as f64 / 96.0) * 100.0).round() as u32;
                let orientation = if bounds.w >= bounds.h {
                    "landscape"
                } else {
                    "portrait"
                };
                let (taskbar_edge, taskbar_px) = if work.y + work.h < bounds.y + bounds.h {
                    ("bottom", (bounds.y + bounds.h) - (work.y + work.h))
                } else if work.y > bounds.y {
                    ("top", work.y - bounds.y)
                } else if work.x > bounds.x {
                    ("left", work.x - bounds.x)
                } else if work.x + work.w < bounds.x + bounds.w {
                    ("right", (bounds.x + bounds.w) - (work.x + work.w))
                } else {
                    ("none", 0)
                };
                let park_edge = if all_bounds
                    .iter()
                    .any(|o| o != bounds && o.x >= bounds.x + bounds.w)
                {
                    "bottom"
                } else {
                    "right"
                };
                crate::db::emit(crate::db::DbEvent::Screen(crate::db::ScreenRow {
                    monitor_index: idx as i64,
                    qpc_us: now_qpc,
                    device_name: dev.clone(),
                    x: bounds.x,
                    y: bounds.y,
                    w: bounds.w,
                    h: bounds.h,
                    work_x: work.x,
                    work_y: work.y,
                    work_w: work.w,
                    work_h: work.h,
                    dpi,
                    scale_pct,
                    refresh_hz: hz,
                    orientation,
                    is_primary: bounds.x == 0 && bounds.y == 0,
                    taskbar_edge,
                    taskbar_px,
                    park_edge: park_edge.to_string(),
                }));
            }
        }
        for ((_, name), s) in &mut self.strips {
            if let Some((_, area, _)) = self.displays.iter().find(|m| &m.0 == name) {
                s.set_area(*area);
                for (id, _) in s.rects(0) {
                    if self.orphans.remove(&id) {
                        self.backend.show_no_activate(id);
                    }
                }
            } else if old.iter().any(|m| &m.0 == name) {
                for (id, _) in s.rects(0) {
                    self.orphans.insert(id);
                    self.homes.insert(id, name.clone());
                    self.backend.minimize_no_activate(id);
                }
            }
        }
        self.return_home();
        if !self.displays.iter().any(|m| m.0 == self.active) {
            self.active = self
                .displays
                .first()
                .map(|m| m.0.clone())
                .unwrap_or_default()
        }
        self.placed.clear();
        self.fit_cross.clear();
        self.fit_axis.clear();
        self.last_tile_geometry.clear();
        self.force_place = true;
        self.dirty = true;
        if old != self.displays {
            // What the strips did with the change, for the next "why did my windows move when the screen changed"
            // (a `TOPOLOGY` mark in `marks` and a trace line; no schema involved).
            let line = topology_change_summary(&TopologyHandoff {
                generation: self.topology_gen,
                old: &old,
                new: &self.displays,
                orphaned: self.orphans.len().saturating_sub(orphans_before),
                homes_before,
                homes_after: self.homes.len(),
                drag_cancelled,
                took: started.elapsed(),
            });
            perf::record_instant("TOPOLOGY", "topology", line.clone());
            if self.diag.enabled || crate::obs::active() {
                diag::trace(format!("TOPOLOGY {line}"));
            }
        }
        // Building the overlay windows and their GPU surfaces takes ~100 ms each; start now, in parallel
        // with the window scan, so the first placement does not wait for it.
        let _ = self.renderer.send(render::Message::Warm(
            self.displays.iter().map(|m| (m.0.clone(), m.2)).collect(),
        ));
    }
    /// The strip of a monitor, created with the layout settings `add` uses.
    fn home_strip(&mut self, key: Key, area: Rect) -> &mut Strip {
        let s = self.strips.entry(key).or_insert_with(|| Strip::new(area));
        s.gap = self.hot.gap_px;
        s.split = self.hot.first_pair_split;
        s.share = self.hot.default_tile_share;
        s
    }
    /// Puts every window whose monitor is attached again back on that monitor, including windows that
    /// `pull-orphans` moved to another monitor. A window whose monitor is still detached stays remembered.
    fn return_home(&mut self) {
        let peek = self.hot.reveal_peek_px();
        let entries: Vec<(isize, String)> = self.homes.drain().collect();
        for (id, home) in entries {
            let Some(owner) = self.owning(id) else {
                continue;
            };
            let Some(area) = self.displays.iter().find(|m| m.0 == home).map(|m| m.1) else {
                self.homes.insert(id, home);
                continue;
            };
            if owner.1 != home {
                if let Some(s) = self.strips.get_mut(&owner) {
                    s.remove(id);
                    s.fill();
                }
                let minimum = self.backend.minimum(id, area.horizontal());
                let s = self.home_strip((owner.0, home), area);
                s.insert(id, minimum);
                // Inserted columns are focused; show it, so it is not left parked off-screen.
                s.reveal(peek);
            }
            self.orphans.remove(&id);
        }
    }
    /// Keep `HWND_TOPMOST` synchronized for fullscreen windows (#91, #93): a fullscreen window is
    /// only topmost while it is the active, visible column on the active monitor and no gesture/drag
    /// is moving it away. Dropping topmost immediately when scrolling away or focusing another column
    /// prevents a borderless fullscreen browser from covering the strip or resisting off-screen parking.
    fn sync_fullscreen_topmost(&mut self, live: bool) {
        let want_topmost = if !live && self.drag.is_none() && self.pad.is_none() {
            self.key().and_then(|k| {
                let s = self.strips.get(&k)?;
                let fs_id = s.fullscreen_id()?;
                if s.active() == Some(fs_id) && s.in_view(fs_id) {
                    Some(fs_id)
                } else {
                    None
                }
            })
        } else {
            None
        };
        let to_drop: Vec<isize> = self
            .fs_topmost
            .iter()
            .copied()
            .filter(|&id| Some(id) != want_topmost)
            .collect();
        for id in to_drop {
            self.backend.set_topmost(id, false);
            self.fs_topmost.remove(&id);
        }
        if let Some(id) = want_topmost
            && self.fs_topmost.insert(id)
        {
            self.backend.set_topmost(id, true);
        }
    }
    pub(crate) fn layout(&mut self) -> Result<()> {
        self.sync_drag_alpha();
        // Safety net for #108 L1 (the daemon loop calls `layout` every pass): any other way out of a live gesture
        // that sends no scene (momentum cancelled by a focus change, a settle that returned early, a blocked
        // desktop) still ends it. Not while a settle is queued: that settle sends the final scene itself, and a
        // non-live scene before it would put the real windows at the mid-scroll position only to move them
        // again at the snap (#108 re-review N1).
        if self.last_scene_live
            && !self.pad_scrolling
            && self.inertia.is_none()
            && self.settle.is_none()
        {
            self.dirty = true;
        }
        if self.blocked() || !self.dirty {
            return Ok(());
        }
        let t = Instant::now();
        let _span = perf::SpanGuard::new(perf::SpanKind::DaemonLayout);
        self.dirty = false;
        self.covering
            .retain(|_, covered_at| covered_at.elapsed() < Duration::from_millis(500));
        for s in self.strips.values_mut() {
            s.fill_gaps()
        }
        let settled_state = !self.blocked()
            && self.drag.is_none()
            && !self.pad_scrolling
            && self.pad.is_none()
            && self.settle.is_none()
            && self.inertia.is_none();
        if settled_state {
            let stack_peek = self.hot.stack_peek_px.unwrap_or(DEFAULT_STACK_PEEK);
            for ((desk, _), strip) in &self.strips {
                if Some(*desk) != self.desktop {
                    continue;
                }
                for v in planor::check_strip_invariants(strip, stack_peek) {
                    perf::record_instant("INVARIANT", "invariant", v.trace_line());
                    if self.diag.enabled || crate::obs::active() {
                        diag::trace(v.trace_line());
                    }
                    if std::env::var_os("PLANOR_NO_INVARIANT_PANIC").is_none() {
                        debug_assert!(false, "{}", v.trace_line());
                    }
                }
            }
        }
        let cap: usize =
            self.strips.values().map(|s| s.columns.len()).sum::<usize>() + self.pinned.len();
        let mut tiles = Vec::with_capacity(cap);
        let raw_fg = self.backend.foreground();
        if raw_fg != 0 {
            self.null_fg_ticks = 0;
            self.last_foreground = raw_fg;
        } else if self.last_foreground == 0 || self.null_fg_ticks >= 2 {
            self.last_foreground = 0;
        }
        let focused_id = self.managed_foreground_id(self.last_foreground);
        // Unmanaged app windows (an elevated Task Manager, a rule-ignored app) and system flyouts:
        // the overlay must never paint over them when they sit in front of managed tiles. `holes()`
        // subtracts managed/pinned windows above them in Z-order; the renderer masks them directly
        // in Direct2D (`D2D1_PRIMITIVE_BLEND_COPY`) and only uses `SetWindowRgn(..., 0)` where an
        // active DWM thumbnail overlaps a hole.
        // Test daemons share the desktop with the developer's own windows, which they treat as unmanaged;
        // carving those out would hide every border they draw, so isolated instances skip it unless a test
        // asks for it with PLANOR_HOLES.
        let live = self.pad_scrolling || self.inertia.is_some();
        self.sync_fullscreen_topmost(live);
        if !(live && self.holes_checked.elapsed() < Duration::from_millis(150)) {
            self.holes_checked = Instant::now();
            let holes = self.holes();
            if holes != self.last_holes {
                self.last_holes = holes;
                self.last_holes_arc = Arc::from(self.last_holes.as_slice());
            }
        }
        let hot = self.hot;
        // Milestone 4.8 (#112, #113, #114, #115): no drop zones. Emit a single non-interactive
        // animated SVG cue when in dwell preview, active group mode, or quarter-span stack exit,
        // and compute non-mutating preview strips for vacancy closure / preview shift / immediate stack.
        let stack_peek = hot.stack_peek_px.unwrap_or(DEFAULT_STACK_PEEK);
        let mut preview_strips: HashMap<Key, Strip> = HashMap::new();
        let mut cue: Option<crate::cue::GestureCue> = None;
        if let Some(d) = self.drag.as_mut()
            && d.moved
            && !d.resizing
            && !d.visuals_cleared
        {
            let dest_key = d.destination.clone().unwrap_or_else(|| d.key.clone());
            let _held_rect = self.backend.frame(d.id).unwrap_or(d.original);

            // No cue card. The target gets a small filled drop box in the middle range and, in group mode, a mauve border.
            d.cue_sig = None;
            let prev_cue_start = d.cue_started_at.take();
            // Group mode: the drop zones show from the first movement of the drag (see `planor::group_zone_plan`).
            if self.group_mode
                && cue.is_none()
                && !d.pad_drag
                && Some(dest_key.0) == self.desktop
                && let Some(zs) = self.strips.get(&dest_key)
                && let Some(held_col) = zs.locate(d.id).map(|(c, _)| c)
            {
                let horizontal = zs.area.horizontal();
                let along = |p: (i32, i32)| if horizontal { p.0 } else { p.1 };
                let pointer = self.backend.cursor_pos();
                let dir: i8 = match along(pointer) - along(d.start_point) {
                    0 => 0,
                    x if x > 0 => 1,
                    _ => -1,
                };
                let rects = zs.rects(stack_peek);
                let col_rect = |c: usize| -> Option<Rect> {
                    let m = *zs.columns.get(c)?.members.first()?;
                    let r = rects.iter().find(|(w, _)| *w == m)?.1;
                    clip(
                        Rect {
                            x: r.x,
                            y: if horizontal { zs.area.y } else { r.y },
                            w: if horizontal { r.w } else { zs.area.w },
                            h: if horizontal { zs.area.h } else { r.h },
                        },
                        zs.area,
                    )
                };
                let hit = (0..zs.columns.len())
                    .filter(|c| *c != held_col)
                    .find_map(|c| {
                        col_rect(c)
                            .filter(|r| contains(*r, pointer))
                            .map(|r| (c, r))
                    })
                    .map(|(c, r)| {
                        let (lo, span) = if horizontal { (r.x, r.w) } else { (r.y, r.h) };
                        let edge = if c < held_col {
                            planor::EntryEdge::Trailing
                        } else {
                            planor::EntryEdge::Leading
                        };
                        let from_edge = match edge {
                            planor::EntryEdge::Leading => along(pointer) - lo,
                            planor::EntryEdge::Trailing => lo + span - along(pointer),
                        };
                        (c, edge, from_edge.clamp(0, span) as i64, span as i64)
                    });
                let plan = planor::group_zone_plan(zs.columns.len(), held_col, hit, dir);
                let boxes: Vec<Rect> = plan
                    .iter()
                    .filter_map(|z| {
                        // The zone is sized from the window's FULL width (not the part on screen), so it is the same
                        // size whether or not the next window is fully visible; only what is off screen is cut.
                        let full = {
                            let m = *zs.columns.get(z.col)?.members.first()?;
                            let r = rects.iter().find(|(w, _)| *w == m)?.1;
                            if horizontal {
                                Rect {
                                    y: zs.area.y,
                                    h: zs.area.h,
                                    ..r
                                }
                            } else {
                                Rect {
                                    x: zs.area.x,
                                    w: zs.area.w,
                                    ..r
                                }
                            }
                        };
                        let q = if horizontal { full.w / 4 } else { full.h / 4 }.max(1);
                        // The second quarter from its edge (the first quarter is dead space).
                        let zone = match (horizontal, z.trailing) {
                            (true, false) => Rect {
                                x: full.x + q,
                                w: q,
                                ..full
                            },
                            (true, true) => Rect {
                                x: full.x + full.w - 2 * q,
                                w: q,
                                ..full
                            },
                            (false, false) => Rect {
                                y: full.y + q,
                                h: q,
                                ..full
                            },
                            (false, true) => Rect {
                                y: full.y + full.h - 2 * q,
                                h: q,
                                ..full
                            },
                        };
                        clip(zone, zs.area)
                    })
                    .collect();
                if let Some(first) = plan.first().zip(boxes.first()) {
                    // The unclipped column: the drawn zone keeps its size when the next window is partly off screen.
                    let tr = zs
                        .columns
                        .get(first.0.col)
                        .and_then(|c| c.members.first())
                        .and_then(|m| rects.iter().find(|(w, _)| w == m))
                        .map(|(_, r)| {
                            if horizontal {
                                Rect {
                                    y: zs.area.y,
                                    h: zs.area.h,
                                    ..*r
                                }
                            } else {
                                Rect {
                                    x: zs.area.x,
                                    w: zs.area.w,
                                    ..*r
                                }
                            }
                        });
                    let input = crate::cue::CueInput::Mouse {
                        modifier: hot.drag_stack_modifier_name,
                    };
                    cue = Some(crate::cue::GestureCue {
                        slot: None,
                        zone_trailing: first.0.trailing,
                        incoming_rgb: hot.focused_color.unwrap_or(0x3B82F6),
                        monitor: dest_key.1.clone(),
                        monitor_area: zs.area,
                        held_rect: _held_rect,
                        target_rect: tr,
                        zones: boxes,
                        horizontal,
                        first_toward_end: false,
                        input,
                        kind: crate::cue::CueKind::DropBox { rgb: DROP_BOX_RGB },
                        started_at: Instant::now(),
                    });
                }
            }
            // The drop box: a small filled box in the target while the pointer is between 1/4 and 3/4 of it,
            // on the monitor the window is over (it moves to the next monitor when the window crosses).
            if let DragPhase::MiddleGroup { target, .. } = d.phase
                && Some(dest_key.0) == self.desktop
                && let Some(dest_strip) = self.strips.get(&dest_key)
                && let Some(target_rect) = dest_strip
                    .rects(stack_peek)
                    .into_iter()
                    .find(|(w, _)| *w == target)
                    .and_then(|(_, r)| clip(r, dest_strip.area))
            {
                let input = if d.pad_drag {
                    crate::cue::CueInput::Trackpad
                } else {
                    crate::cue::CueInput::Mouse {
                        modifier: hot.drag_stack_modifier_name,
                    }
                };
                // Pin the loop to the moment the box appeared; the first leg heads toward the edge the
                // pointer is closest to (nearer the far end: down / right).
                let started = match prev_cue_start {
                    Some(t) => t,
                    None => {
                        let (px, py) = self.backend.cursor_pos();
                        let vertical_axis = dest_strip.area.horizontal();
                        d.cue_first_end = if vertical_axis {
                            py >= target_rect.y + target_rect.h / 2
                        } else {
                            px >= target_rect.x + target_rect.w / 2
                        };
                        Instant::now()
                    }
                };
                d.cue_started_at = Some(started);
                // The arrows point where the window will go: that is the side a drop lands on (last when they point
                // down / right, first otherwise), frozen on arrival like the arrows.
                d.drop_after = d.cue_first_end;
                // Once the pointer has rested on the strip, the gap opened for the incoming window is outlined in it.
                let mut slot = None;
                if d.strip_open
                    && let DragPhase::MiddleGroup {
                        target: gt,
                        direction,
                    } = d.phase
                    && let Some(st) = dest_strip.locate(gt).map(|(c, _)| &dest_strip.columns[c])
                {
                    let held = d.id;
                    let members: Vec<isize> =
                        st.members.iter().copied().filter(|m| *m != held).collect();
                    let n = members.len().max(1);
                    let idx = d.group_slot_in(&members, gt, direction).min(members.len());
                    let h = dest_strip.area.horizontal();
                    let gap = (if h { d.original.h } else { d.original.w }) / 4;
                    let (lo, len) = if h {
                        (target_rect.y, target_rect.h)
                    } else {
                        (target_rect.x, target_rect.w)
                    };
                    let at = lo + (len as i64 * idx as i64 / n as i64) as i32;
                    slot = Some(if h {
                        Rect {
                            x: target_rect.x,
                            y: at - gap / 2,
                            w: target_rect.w,
                            h: gap,
                        }
                    } else {
                        Rect {
                            x: at - gap / 2,
                            y: target_rect.y,
                            w: gap,
                            h: target_rect.h,
                        }
                    });
                }
                let planned: Vec<Rect> = cue.as_ref().map(|c| c.zones.clone()).unwrap_or_default();
                cue = Some(crate::cue::GestureCue {
                    slot,
                    zone_trailing: d.entry_edge == Some(planor::EntryEdge::Trailing),
                    incoming_rgb: hot.focused_color.unwrap_or(0x3B82F6),
                    monitor: dest_key.1.clone(),
                    monitor_area: dest_strip.area,
                    held_rect: _held_rect,
                    target_rect: Some(target_rect),
                    zones: planned,
                    horizontal: dest_strip.area.horizontal(),
                    input,
                    kind: crate::cue::CueKind::DropBox { rgb: DROP_BOX_RGB },
                    first_toward_end: d.cue_first_end,
                    started_at: started,
                });
            }

            // Compute non-mutating preview strips without touching authoritative `self.strips`.
            let preview_active = matches!(d.phase, DragPhase::MiddleGroup { .. });
            // Only a stack (group mode) closes the vacated home slot; merely hovering the zone moves nothing else.
            // Only once the strip has opened after its rest: a pointer merely passing through the zone moves nothing,
            // so a fast drag across monitors no longer reflows the home strip (and re-places every tile) twice.
            // Group mode off: the neighbours retile at once, closing the held window's slot, so the layout already
            // shows the result. Group mode holds the strip still: only a crossed monitor closes the home slot.
            let close_home = if self.group_mode {
                dest_key != d.key
                    && d.strip_open
                    && matches!(d.phase, DragPhase::MiddleGroup { .. })
            } else {
                true
            };
            // A group dragged outside group mode keeps its place until the drop (it moves as one column).
            let held_in_group = !self.group_mode
                && self.strips.get(&d.key).is_some_and(|s| {
                    s.locate(d.id)
                        .is_some_and(|(c, _)| s.columns[c].members.len() > 1)
                });
            if close_home
                && !held_in_group
                && (self.group_mode || !(dest_key == d.key && preview_active))
                && let Some(home_s) = self.strips.get(&d.key)
            {
                let mut cloned = home_s.clone();
                cloned.remove(d.id);
                cloned.fill();
                preview_strips.insert(d.key.clone(), cloned);
            }
            // Middle range and group mode: no preview strip. The group keeps its geometry (no regrouping, no
            // resizing, no new peeks) until the drop actually groups the window; only the gap below shows.
            // (owner: dragging onto a window must not move it). The strip reorders on drop.
        }
        // #206 held shadow preview and #208 white slot bar depend on the final drag/cue state.
        let shadow_preview = self.hold_preview_tiles();
        let slot_bar = self.current_slot_bar(cue.as_ref());
        for (key, base_strip) in &self.strips {
            let (desk, name) = key;
            if Some(*desk) != self.desktop {
                continue;
            }
            let strip = preview_strips.get(key).unwrap_or(base_strip);
            // A group carried by a drag (group mode off) folds: its other members slide behind the dragged window
            // and are hidden, nothing is resized. They unfold again at the drop.
            let carried: Option<(isize, Vec<isize>)> = self.drag.as_ref().and_then(|d| {
                (d.moved && !self.group_mode && d.key == *key)
                    .then(|| {
                        let s = self.strips.get(&d.key)?;
                        let (c, _) = s.locate(d.id)?;
                        (s.columns[c].members.len() > 1)
                            .then(|| (d.id, s.columns[c].members.clone()))
                    })
                    .flatten()
            });
            for (id, mut rect) in strip.rects(stack_peek) {
                // Folded under the carried window: same place, same size as the dragged one, nothing resized.
                if let Some((lead, members)) = carried.as_ref()
                    && id != *lead
                    && members.contains(&id)
                    && let Some(f) = self.backend.frame(*lead)
                {
                    rect = f;
                }
                // As soon as the pointer is over a zone, the target's column (the existing window, or every
                // member of a group) moves by a quarter of the held window AGAINST the arrows, making room on the side
                // the arrows point to; a drop lands there (first or last, see `drop_after`). Nothing else moves.
                if let Some(d) = self.drag.as_ref()
                    && d.moved
                    && !d.resizing
                    && d.strip_open
                    && let DragPhase::MiddleGroup { target, direction } = d.phase
                    && strip
                        .locate(target)
                        .is_some_and(|(c, _)| Some(c) == strip.locate(id).map(|x| x.0))
                    && d.destination
                        .as_ref()
                        .is_some_and(|dest| dest.0 == *desk && dest.1 == *name)
                {
                    // The rested-on strip opens an empty zone for the incoming window without resizing anything: the
                    // members before the slot slide back and the ones after it forward (a slot at either end pushes the
                    // whole group one way). The slot rolls through the stack with the pointer / swipe.
                    let members: Vec<isize> = strip
                        .locate(target)
                        .map(|(c, _)| strip.columns[c].members.clone())
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|m| *m != d.id)
                        .collect();
                    let slot = d.group_slot_in(&members, target, direction);
                    let idx = members.iter().position(|m| *m == id).unwrap_or(0);
                    let gap = if strip.area.horizontal() {
                        d.original.h
                    } else {
                        d.original.w
                    } / 4;
                    let step = if idx < slot {
                        if slot < members.len() { -gap / 2 } else { -gap }
                    } else if slot > 0 {
                        gap / 2
                    } else {
                        gap
                    };
                    if strip.area.horizontal() {
                        rect.y += step;
                    } else {
                        rect.x += step;
                    }
                }
                if let Some(saved) = self.journal.entries.get(&id) {
                    let (i, _) = strip.locate(id).unwrap();
                    if self.drag.as_ref().is_some_and(|d| d.id == id) {
                        continue;
                    }
                    let fullscreen = strip.fullscreen_id() == Some(id);
                    if fullscreen
                        && let Some((_, _, b)) = self.displays.iter().find(|m| &m.0 == name)
                    {
                        // A full-screen tile is the whole monitor (taskbar included), on landscape and
                        // portrait alike; the strip layout may have scrolled it by the taskbar offset.
                        rect = *b;
                    } else {
                        rect = self.fitted_rect(strip, id, i, rect);
                    }
                    let c = if fullscreen {
                        None
                    } else if self.drag.as_ref().is_some_and(|d| {
                        // Only a drop that would STACK lights the target in the stacked (mauve) border; a plain
                        // tile-beside preview never does. The green centre highlight is gone.
                        d.moved
                            && !d.resizing
                            && !d.visuals_cleared
                            && d.destination
                                .as_ref()
                                .is_some_and(|dest| dest.0 == *desk && dest.1 == *name)
                            && d.target
                                .is_some_and(|t| strip.locate(t).is_some_and(|(c, _)| c == i))
                            && matches!(d.phase, DragPhase::MiddleGroup { .. })
                            && d.target == Some(id)
                    }) {
                        hot.stacked_color
                    } else if strip.columns[i].members.len() > 1
                        && strip.columns[i].members[strip.columns[i].active] == id
                        && focused_id.is_some_and(|f| strip.columns[i].members.contains(&f))
                    {
                        // #107: a group's border shows only while the group holds the focus. Any member
                        // counts, so a roll that moves `active` before the foreground follows keeps it.
                        hot.stacked_color
                    } else if focused_id == Some(id)
                        && name == &self.active
                        && (strip.active() == Some(id) || self.scroll_hold_fg == Some(id))
                    {
                        hot.focused_color
                    } else {
                        None
                    };
                    let preview = strip.columns[i].members[strip.columns[i].active] != id;
                    let hidden = !strip.columns[i].shown(
                        strip.columns[i]
                            .members
                            .iter()
                            .position(|&m| m == id)
                            .unwrap_or(0),
                    );
                    tiles.push(render::Tile {
                        id,
                        rect,
                        monitor: name.clone(),
                        pinned: false,
                        fullscreen,
                        os_frame: if fullscreen {
                            self.backend.frame(id)
                        } else {
                            None
                        },
                        preview,
                        hidden,
                        bound: if fullscreen {
                            self.displays
                                .iter()
                                .find(|m| &m.0 == name)
                                .map(|m| m.2)
                                .unwrap_or(strip.area)
                        } else {
                            strip.area
                        },
                        color: c,
                        cookie: saved.cookie,
                        cover: if !fullscreen && !preview && !hidden {
                            self.covering.get(&id).copied()
                        } else {
                            None
                        },
                    });
                }
            }
        }
        for &id in &self.pinned {
            if let (Some(rect), Some(saved)) =
                (self.backend.frame(id), self.journal.entries.get(&id))
                && let Some((name, _, _)) = self.displays.iter().find(|(_, _, b)| {
                    rect.x >= b.x && rect.x < b.x + b.w && rect.y >= b.y && rect.y < b.y + b.h
                })
            {
                tiles.push(render::Tile {
                    id,
                    rect,
                    monitor: name.clone(),
                    color: hot.pinned_color,
                    cookie: saved.cookie,
                    pinned: true,
                    fullscreen: false,
                    os_frame: None,
                    preview: false,
                    hidden: false,
                    bound: rect,
                    cover: None,
                })
            }
        }
        // Consume the action for this scene so subsequent hole-only or focus-only refreshes carry a
        // neutral action (`"idle"`, zero duration) instead of re-running `"open_close"` handoffs.
        let action = std::mem::replace(&mut self.action, "idle");
        let force_place = std::mem::take(&mut self.force_place);
        let geom: Vec<TileGeom> = tiles
            .iter()
            .map(|t| {
                (
                    t.id,
                    t.rect,
                    t.monitor.clone(),
                    t.pinned,
                    t.fullscreen,
                    t.preview,
                    t.hidden,
                    t.bound,
                )
            })
            .collect();
        self.last_cue = cue.clone();
        // The carried window has no tile (it is real, with a hole over it): hand its border to the overlay.
        let drag_border = self.drag.as_ref().and_then(|d| {
            if !(d.moved && !d.resizing && !d.visuals_cleared)
                || focused_id != Some(d.id)
                || self.active != d.key.1
            {
                return None;
            }
            let grouped = self
                .strips
                .get(&d.key)
                .and_then(|s| s.locate(d.id).map(|(c, _)| s.columns[c].members.len() > 1))
                .unwrap_or(false);
            let color = if grouped {
                hot.stacked_color
            } else {
                hot.focused_color
            }?;
            Some((self.backend.frame(d.id)?, color))
        });
        // A holes/colour/cue-only refresh with unchanged tile geometry must NEVER supersede an active
        // animation or open/close handoff with a new scene epoch; patch directly on the renderer instead.
        let overlay_only = action == "idle"
            && !force_place
            && !live
            && !(self.last_scene_live && self.settle.is_none())
            && !self.instant
            && !self.quick
            && !self.last_tile_geometry.is_empty()
            && self.last_tile_geometry == geom;
        // Every border position the overlay is asked to paint, including overlay-only refreshes.
        if (self.diag.enabled || crate::obs::active())
            && let Some((r, color)) = &drag_border
            && self.last_drag_border != Some((*r, *color))
        {
            diag::trace(format!(
                "DRAGBORDER rect={},{},{},{} rgb={color:06X}",
                r.x, r.y, r.w, r.h
            ));
        }
        if (self.diag.enabled || crate::obs::active())
            && drag_border.is_none()
            && self.last_drag_border.is_some()
        {
            let why = self.drag.as_ref().map(|d| {
                format!(
                    "moved={} resizing={} cleared={} focused={} active_ok={}",
                    d.moved,
                    d.resizing,
                    d.visuals_cleared,
                    focused_id == Some(d.id),
                    self.active == d.key.1
                )
            });
            diag::trace(format!(
                "DRAGBORDER off {}",
                why.as_deref().unwrap_or("no drag")
            ));
        }
        self.last_drag_border = drag_border;
        // The zone is drawn on the overlay over the dragged window, so the window is lifted above the overlay only
        // while no zone shows; with one showing it drops back so the zone paints over it (the window keeps its hole
        // rules from `holes`).
        if let Some(id) = self.drag.as_ref().filter(|d| d.moved).map(|d| d.id) {
            if cue.as_ref().is_some_and(|c| {
                c.slot.is_some()
                    || !c.zones.is_empty()
                    || matches!(c.kind, crate::cue::CueKind::DropBox { .. })
            }) {
                self.drop_lift();
            } else {
                self.lift_dragged(id);
            }
        }
        if overlay_only {
            self.overlay_seq += 1;
            let colors = tiles.iter().map(|t| (t.id, t.color)).collect();
            self.renderer.send(render::Message::OverlayUpdate {
                seq: self.seq,
                update_id: self.overlay_seq,
                holes: Arc::clone(&self.last_holes_arc),
                colors,
                cue,
                drag_border,
                slot_bar,
                shadow_preview,
            })?;
            slow("layout", t);
            return Ok(());
        }
        self.seq += 1;
        for tile in &tiles {
            if !tile.pinned {
                self.placed.insert(tile.id, (self.seq, tile.rect));
            }
        }
        self.last_tile_geometry = geom;
        // The real animation time of this scene (0 when placed at once: under the fingers, a monitor
        // crossing, a fullscreen switch, or a neutral hole/focus refresh). The EXPECT lines carry
        // the same value, so the recorder's lag check waits for what is actually on screen.
        let duration = if !std::mem::take(&mut self.instant)
            && hot.anim_enabled
            && hot.anim_action_enabled(action)
            && !self.reduced_motion_stops_all_movement()
        {
            // Live touchpad scrolling re-targets every few milliseconds; a short ease per update
            // smooths it without the strip trailing the fingers.
            if std::mem::take(&mut self.quick) {
                70
            } else {
                hot.anim_duration_ms
            }
        } else {
            self.quick = false;
            0
        };
        if self.diag.enabled || crate::obs::active() {
            // What the overlay is asked to paint besides tiles, so the recorder can verify it by position and layer.
            if let Some(c) = &cue {
                let kind = match c.kind {
                    crate::cue::CueKind::DropBox { .. } => "box",
                    crate::cue::CueKind::StackExit { .. } => "exit",
                    _ => "group",
                };
                let (sr, held) = (c.slot, c.held_rect);
                diag::trace(format!(
                    "CUE monitor={} kind={kind} held={},{},{},{} target={} slot={}",
                    c.monitor,
                    held.x,
                    held.y,
                    held.w,
                    held.h,
                    c.target_rect
                        .map(|r| format!("{},{},{},{}", r.x, r.y, r.w, r.h))
                        .unwrap_or_else(|| "-".into()),
                    sr.map(|r| format!("{},{},{},{}", r.x, r.y, r.w, r.h))
                        .unwrap_or_else(|| "-".into()),
                ));
            }
            let animate_ms = duration;
            for t in &tiles {
                // A tile whose rect leaves its strip area is parked off-screen (never drawn there), so the
                // expectation says so instead of promising a visible tile the recorder would never find.
                let off_strip = !t.fullscreen
                    && !t.pinned
                    && (t.rect.x < t.bound.x
                        || t.rect.y < t.bound.y
                        || t.rect.x + t.rect.w > t.bound.x + t.bound.w
                        || t.rect.y + t.rect.h > t.bound.y + t.bound.h);
                diag::trace(format!(
                    "EXPECT id={} rect={},{},{},{} monitor={} kind={} hidden={} animate_ms={}{}{}",
                    t.id,
                    t.rect.x,
                    t.rect.y,
                    t.rect.w,
                    t.rect.h,
                    t.monitor,
                    if t.fullscreen {
                        "fullscreen"
                    } else if t.hidden || off_strip {
                        "parked"
                    } else if t.preview {
                        "peek"
                    } else {
                        "tile"
                    },
                    if t.hidden || off_strip { 1 } else { 0 },
                    animate_ms,
                    if live { " live=1" } else { "" },
                    if t.cover.is_some() { " cover=1" } else { "" }
                ));
            }
        }
        crate::render::WARM_SNAPSHOTS.store(
            self.hot.anim_native_replacement && self.hot.anim_enabled,
            std::sync::atomic::Ordering::Relaxed,
        );
        // Window animations Planor draws itself: resolve this scene's queued requests into sprites (the pure
        // model decides the rectangles; the renderer only samples them on the GPU), then remember where every
        // tile is so a window that leaves next has a start.
        let sprites = if duration > 0 && self.anim.has_pending() {
            let requests = self.anim.take_pending();
            let slots: HashMap<isize, Rect> = tiles.iter().map(|t| (t.id, t.rect)).collect();
            // The full monitor rectangles (taskbar included), not the work areas: a minimizing window has to slide
            // past the taskbar, and a window enters from just outside the monitor.
            let areas: Vec<Rect> = self.displays.iter().map(|d| d.2).collect();
            planor::anim::resolve(
                &requests,
                |id| self.anim.last_rect(id),
                |id| slots.get(&id).copied(),
                |r| {
                    let (cx, cy) = (r.x + r.w / 2, r.y + r.h / 2);
                    let mon = areas
                        .iter()
                        .find(|a| cx >= a.x && cx < a.x + a.w && cy >= a.y && cy < a.y + a.h)
                        .or(areas.first())
                        .copied()?;
                    let others: Vec<Rect> = areas.iter().copied().filter(|o| *o != mon).collect();
                    Some((mon, planor::anim::entry_for(mon, &others, mon.horizontal())))
                },
                planor::anim::MAX_CONCURRENT,
            )
        } else {
            self.anim.clear_pending();
            Vec::new()
        };
        let rects: Vec<(isize, Rect)> = tiles.iter().map(|t| (t.id, t.rect)).collect();
        self.anim.remember(&rects);
        self.keep_unmanaged_in_front();
        crate::win32::set_edge_zones(self.edge_zones().into_iter().map(|z| z.0).collect());
        crate::win32::set_managed(self.managed_tile_ids());
        let tiles_len = tiles.len();
        render::EPOCH.store(self.seq, std::sync::atomic::Ordering::Release);
        self.renderer.send(render::Message::Scene(render::Scene {
            epoch: self.seq,
            // Only an input that caused this scene counts towards gesture-to-place latency: one that changed
            // nothing (a lift, a tap) stayed pending and was charged to an unrelated scene seconds later
            // (p99 7.9 s, max 10.7 s in the user's daemon).
            input: self
                .input
                .take()
                .filter(|t| t.elapsed() < Duration::from_millis(250)),
            input_qpc_us: self
                .input_qpc_us
                .take()
                .filter(|&t| perf::qpc_us() - t < 250_000),
            diagnostics: (self.diag.enabled || crate::obs::active()),
            tiles,
            monitors: Arc::clone(&self.displays_arc),
            duration,

            spring: hot.anim_spring,
            width: hot.border_width_px,
            radius: hot.border_radius_px,
            holes: Arc::clone(&self.last_holes_arc),
            holes_age_us: self.holes_checked.elapsed().as_micros() as i64,
            cue,
            drag_border,
            action,
            live,
            force_place,
            sprites,
            drag_opacity: hot.drag_opacity,
            dragged_id: self
                .drag
                .as_ref()
                .filter(|d| d.moved && !d.resizing && !d.visuals_cleared)
                .map(|d| d.id),
            reduced_motion: hot.anim_follow_reduced_motion && !self.windows_motion_on(),
            slot_bar,
            shadow_preview,
        }))?;
        self.last_scene_live = live;
        self.anim_until = if !live && duration > 0 {
            Some(Instant::now() + Duration::from_millis(duration + 120))
        } else {
            None
        };
        if self.diag.enabled || crate::obs::active() {
            diag::trace(format!(
                "SCENE seq={} tiles={} holes={}",
                self.seq,
                tiles_len,
                self.last_holes.len()
            ));
        }
        slow("layout", t);
        Ok(())
    }
    fn contacts(&mut self, p: Vec<(f64, f64)>) {
        if let Some(rec) = self.gesture_rec.as_mut() {
            let pts: Vec<[f64; 2]> = p
                .iter()
                .map(|&(x, y)| [(x * 100.).round() / 100., (y * 100.).round() / 100.])
                .collect();
            rec.push(serde_json::json!({ "kind": "contacts", "pts": pts }));
            if rec.passive {
                self.gesture = Default::default();
                return;
            }
        }
        // Four-finger double tap: a quick four-finger touch that never moved, twice in a row, toggles group mode.
        match p.len() {
            4 => {
                let c = (
                    p.iter().map(|q| q.0).sum::<f64>() / 4.,
                    p.iter().map(|q| q.1).sum::<f64>() / 4.,
                );
                match self.tap_start.as_mut() {
                    None => self.tap_start = Some((Instant::now(), c, false)),
                    Some((_, o, moved)) => {
                        if (c.0 - o.0).hypot(c.1 - o.1) > self.hot.axis_lock_deadzone.max(1.) {
                            *moved = true;
                        }
                    }
                }
            }
            3 => (),
            n => {
                if let Some((at, _, moved)) = self.tap_start.take()
                    && n < 3
                    && !moved
                    && at.elapsed() <= Duration::from_millis(300)
                {
                    let now = Instant::now();
                    if self
                        .last_tap
                        .take()
                        .is_some_and(|t| now.duration_since(t) <= Duration::from_millis(500))
                    {
                        self.toggle_group_mode();
                    } else {
                        self.last_tap = Some(now);
                    }
                }
            }
        }
        // 1 or 2 fingers only arrive while recording; to the gestures they are a lift. Five or more are
        // passed on: they veto the gesture.
        let p = if p.len() >= 3 { p } else { vec![] };
        if (self.diag.enabled || crate::obs::active())
            && (p.len() == 3 || p.len() == 4 || self.pad.is_some() || self.pad_scrolling)
        {
            let pts = if p.is_empty() {
                "-".to_string()
            } else {
                p.iter()
                    .map(|(x, y)| format!("{x:.2},{y:.2}"))
                    .collect::<Vec<_>>()
                    .join(";")
            };
            diag::trace(format!("PAD contacts n={} pts={pts}", p.len()));
        }
        if (p.len() == 3 || p.len() == 4)
            && let Some(pad) = self.pad.as_mut()
        {
            // Keep the fallback timeout alive while fingers remain on the pad even when held still
            // (without touching `pad.seen`, which `pad_move` uses for acceleration `dt`).
            pad.last_contact = Instant::now();
        }
        // Drag axis lock: the strip axis of the strip that owns the foreground window (as pad_begin picks it).
        if self.pad.is_none() {
            self.gesture.axis_lock = if self.hot.drag_axis_lock {
                let fg = self.backend.foreground();
                self.owning(fg)
                    .or_else(|| self.key())
                    .and_then(|k| self.strips.get(&k))
                    .map(|s| s.area.horizontal())
            } else {
                None
            };
            // A swipe that starts across the strip axis is still recognised when a monitor lies that way, so a
            // flick up/down/left/right reaches it; the carry stays on the axis (pad_move zeroes the cross travel)
            // while the raw finger travel feeds the fling.
            self.gesture.cross_ok = (false, false);
            if let Some(h) = self.gesture.axis_lock {
                let fg = self.backend.foreground();
                let home = self
                    .owning(fg)
                    .or_else(|| self.key())
                    .and_then(|k| self.displays.iter().find(|m| m.0 == k.1).map(|m| m.2));
                if let Some(b) = home {
                    let bounds = self.displays.iter().map(|m| m.2).collect::<Vec<_>>();
                    let has = |dx, dy| planor::fling_target(b, &bounds, dx, dy).is_some();
                    self.gesture.cross_ok = if h {
                        (has(0, -1), has(0, 1))
                    } else {
                        (has(-1, 0), has(1, 0))
                    };
                }
            }
            self.gesture.monitor_rays = Vec::new();
        }
        let swipe = self
            .gesture
            .sample(&p, self.hot.axis_lock_deadzone, self.hot.swipe_step_px);
        // Three fingers move the focus, four fingers move the focused window. With the
        // natural direction the content follows the fingers (swipe right = focus left).
        // Gesture trace (diagnostics): what was recognised and when, for lining up with a note.
        if (self.diag.enabled || crate::obs::active())
            && !matches!(
                swipe,
                Swipe::None | Swipe::DragMove(..) | Swipe::Scroll(_) | Swipe::ScrollV(_)
            )
        {
            diag::trace(format!("PAD {swipe:?}"));
        }
        match swipe {
            Swipe::DragStart => {
                if self.diag.enabled || crate::obs::active() {
                    diag::trace(format!(
                        "PAD drag start, window {:?}",
                        self.key()
                            .and_then(|k| self.strips.get(&k))
                            .and_then(|s| s.active())
                    ));
                }
                self.pad_begin();
            }
            Swipe::DragMove(dx, dy) => self.pad_move(dx, dy),
            Swipe::DragEnd => self.pad_end(),
            Swipe::DragCancel => self.pad_cancel(),
            Swipe::Scroll(d) => self.pad_scroll(d, false),
            Swipe::ScrollV(d) => self.pad_scroll(d, true),
            Swipe::ScrollEnd => self.pad_scroll_end(),
            Swipe::Step {
                fingers,
                horizontal,
                direction,
            } => {
                let natural = self.hot.swipe_natural_direction;
                let forward = (direction > 0) != natural;
                let key = match (fingers, horizontal, forward) {
                    (3, true, false) => "focus_left",
                    (3, true, true) => "focus_right",
                    (3, false, false) => "focus_up",
                    (3, false, true) => "focus_down",
                    (4, true, false) => "move_left",
                    (4, true, true) => "move_right",
                    _ => return,
                };
                diag::trace(format!(
                    "PAD step fingers={fingers} horizontal={horizontal} direction={direction} key={key}"
                ));
                self.quick = true;
                self.keypress(key);
            }
            Swipe::None => (),
        }
    }
    fn clear(&mut self) -> Result<()> {
        self.last_tile_geometry.clear();
        self.last_cue = None;
        let (tx, rx) = crossbeam_channel::bounded(1);
        self.renderer.send(render::Message::Clear(tx))?;
        // Bounded: a renderer stuck on a hung window must not freeze the daemon thread (#133).
        rx.recv_timeout(RENDERER_ACK_TIMEOUT)?;
        Ok(())
    }
    fn pin(&mut self) {
        let id = self.backend.foreground();
        let _ = self.clear();
        if self.pinned.remove(&id) {
            self.backend.set_topmost(id, false);
            self.add_with_frame(id, None, false, false, planor::anim::Effect::Open, None)
        } else if let Some(k) = self.owning(id) {
            self.backend.set_topmost(id, true);
            self.pinned.insert(id);
            self.strips.get_mut(&k).unwrap().remove(id);
            self.reveal()
        }
    }
    fn keypress(&mut self, key: &str) {
        self.action = if key == "stack_toggle" {
            "stack_switch"
        } else {
            "scroll"
        };
        if self.blocked() {
            return;
        }
        self.clear_scroll_state();
        // Act on the monitor that really holds focus, not the one Planor last recorded.
        if !self.has_pending_self_activation() {
            let focused = self.backend.foreground();
            if self.owning(focused).is_some() {
                self.select(focused)
            }
        }
        if key == "toggle_group_mode" {
            self.toggle_group_mode();
            return;
        }
        if key == "toggle_pin" {
            self.pin();
            return;
        }
        if key.starts_with("focus_monitor_") && !self.displays.is_empty() {
            let pos = self
                .displays
                .iter()
                .position(|m| m.0 == self.active)
                .unwrap_or(0);
            let n = self.displays.len();
            self.active = self.displays[(pos + if key.ends_with("next") { 1 } else { n - 1 }) % n]
                .0
                .clone()
        }
        let mut transferred = false;
        if let Some((dx, dy)) = match key {
            "focus_left" => Some((-1, 0)),
            "focus_right" => Some((1, 0)),
            "focus_up" => Some((0, -1)),
            "focus_down" => Some((0, 1)),
            _ => None,
        } && let Some(strip) = self.key().and_then(|k| self.strips.get(&k))
        {
            let cross = (dx != 0) != strip.area.horizontal();
            let at_edge = if cross {
                strip
                    .columns
                    .get(strip.focus)
                    .is_none_or(|c| c.members.len() == 1)
            } else if dx + dy < 0 {
                strip.focus == 0
            } else {
                strip.focus + 1 >= strip.columns.len()
            };
            if at_edge {
                let bounds = self.displays.iter().map(|m| m.2).collect::<Vec<_>>();
                if let Some(index) = self
                    .displays
                    .iter()
                    .position(|m| m.0 == self.active)
                    .and_then(|i| planor::adjacent(bounds[i], &bounds, dx, dy))
                {
                    let name = &self.displays[index].0;
                    if self.desktop.is_some_and(|d| {
                        self.strips
                            .get(&(d, name.clone()))
                            .and_then(|s| s.active())
                            .is_some()
                    }) {
                        self.active = name.clone();
                        transferred = true
                    }
                }
            }
        }
        let Some(s) = self.key().and_then(|k| self.strips.get_mut(&k)) else {
            return;
        };
        let step = if key.ends_with("left") || key.ends_with("up") {
            -1
        } else {
            1
        };
        match key {
            _ if transferred => (),
            "focus_left" | "focus_right" | "focus_up" | "focus_down" => s.navigate(
                step,
                (key.ends_with("left") || key.ends_with("right")) != s.area.horizontal(),
            ),
            "move_left" | "move_right" => {
                let i = s.focus;
                let j = i
                    .saturating_add_signed(step)
                    .min(s.columns.len().saturating_sub(1));
                if i != j {
                    s.columns.swap(i, j);
                    s.focus = j
                }
            }
            "stack_toggle" => {
                if let Some(id) = s.active() {
                    if s.columns[s.focus].members.len() > 1 {
                        s.ungroup(id)
                    } else if s.columns.len() > 1 {
                        let i = if s.focus > 0 { s.focus - 1 } else { 1 };
                        let target = s.columns[i].members[s.columns[i].active];
                        s.group(id, target)
                    }
                }
            }
            _ => (),
        }
        let id = s.active();
        self.reveal();
        if let Some(id) = id {
            self.activate_window(id);
            if self.hot.warp_cursor_to_focused
                && let Some(r) = self.strips[&self.key().unwrap()]
                    .rects(0)
                    .into_iter()
                    .find(|(wid, _)| *wid == id)
                    .map(|(_, r)| r)
            {
                self.backend.set_cursor_pos(r.x + r.w / 2, r.y + r.h / 2);
            }
        }
    }
    /// The dragged window stays above every tile and the overlay for the whole drag.
    fn lift_dragged(&mut self, id: isize) {
        if self.lifted.is_some_and(|l| l != id) {
            self.drop_lift();
        }
        if self.lifted != Some(id) && !self.pinned.contains(&id) {
            self.backend.set_topmost(id, true);
            self.lifted = Some(id);
        }
        self.backend.raise_no_activate(id);
    }
    /// Give the lifted window its normal z-order back.
    fn drop_lift(&mut self) {
        if let Some(id) = self.lifted.take() {
            self.backend.set_topmost(id, false);
        }
    }
    fn drag_begin(&mut self, id: isize) {
        if let Some(key) = self.owning(id)
            && let Some(original) = self.backend.frame(id)
        {
            let point = self.backend.cursor_pos();
            let pad_drag = self.pad.is_some();
            let saw_lbutton_down = !pad_drag && self.backend.primary_button_down();
            self.drag_gen = self.drag_gen.wrapping_add(1);
            self.lift_dragged(id);
            self.drag = Some(DragSession {
                id,
                key,
                original,
                start_point: point,
                point,
                target: None,
                entry_edge: None,
                target_rect: None,
                dwell_anchor: point,
                dwell_since: None,
                phase: DragPhase::None,
                mode: planor::Drag::None,
                cue_started_at: None,
                cue_first_end: false,
                group_slot: None,
                zone_since: None,
                strip_open: false,
                drop_after: false,
                cue_sig: None,
                pad_perp_accum: 0.0,
                destination: None,
                resizing: false,
                edge_scroll_at: None,
                edge_scroll_since: None,
                edge_scroll_vel: 0.0,
                edge_scroll_frac: 0.0,
                edge_scroll_dir: 0,
                moved: pad_drag,
                pad_drag,
                saw_lbutton_down,
                lbutton_up_since: None,
                visuals_cleared: false,
                movesize_exit_since: None,
                release_seq: self.backend.last_release().0,
                hold_anchor: point,
                hold_since: Some(Instant::now()),
                hold_preview: false,
            });
            self.dirty = true;
        } else if self.drag.take().is_some() {
            // Starting a move/size on an unmanaged window (e.g. a torn-off browser tab) clears any
            // stray drag session left behind on an earlier window.
            self.dirty = true;
        }
    }
    /// Three fingers sideways: the strip follows the fingers live (no animation) and the focus moves to
    /// whichever window is nearest the centre, so scrolling and focusing are one continuous motion.
    /// Three fingers sideways (`vertical == false`) or up and down. Called once per touchpad report.
    fn pad_scroll(&mut self, d: f64, vertical: bool) {
        if self.blocked() || self.pad.is_some() {
            return;
        }
        if !self.pad_scrolling {
            self.pad_scrolling = true;
            self.scroll_frac = 0.;
            self.inertia = None;
            self.wheel_mode = None;
            self.v_travel = 0.;
            self.hopped = false;
            self.scroll_samples.clear();
            // Resuming within the settle delay keeps the focus the scroll already chose.
            if self.settle.is_none() && self.scroll_hold_fg.is_none() {
                let focused = self.backend.foreground();
                if self.owning(focused).is_some() {
                    self.select(focused)
                }
            }
            self.scroll_dpi = self.backend.contact_dpi();
            self.scroll_start_focus = self.key().and_then(|k| {
                self.strips
                    .get(&k)
                    .and_then(|s| s.active())
                    .map(|id| (k, id))
            });
        }
        self.settle = None;
        self.inertia = None;
        let now = Instant::now();
        self.scroll_samples.push_back((now, d, vertical));
        while self
            .scroll_samples
            .front()
            .is_some_and(|s| now.duration_since(s.0) > Duration::from_millis(150))
        {
            self.scroll_samples.pop_front();
        }
        let dpi = self.scroll_dpi;
        let _ = self.scroll_by(d, vertical, true, dpi);
    }
    /// Move the strip (or roll the focused group) by `d` finger units. Shared by the live gesture and the
    /// momentum that carries on after the fingers lift. Returns `(changed, clamped)`.
    fn scroll_by(
        &mut self,
        d: f64,
        vertical: bool,
        live: bool,
        contact_dpi: Option<f64>,
    ) -> (bool, bool) {
        let gain = self.hot.swipe_scroll_gain;
        let natural = self.hot.swipe_natural_direction;
        let signed = if natural { -d } else { d } * gain;
        if self.hopped {
            return (false, true);
        }
        let Some(s) = self.key().and_then(|k| self.strips.get_mut(&k)) else {
            return (false, true);
        };
        // The same controls on every monitor, turned with it: fingers along the strip scroll it (sideways
        // on a landscape monitor, up and down on a portrait one); fingers across it roll the group.
        let along = vertical != s.area.horizontal();
        if !along {
            let prev = s.columns.get(s.focus).map(|c| (c.active, c.frac));
            if !s.roll(group_roll_delta(signed, contact_dpi)) {
                // No group here: a long swipe across the strip hops to the monitor that way instead
                // (up/down from a landscape monitor, left/right from a portrait one), once per gesture.
                self.v_travel += d;
                if self.v_travel.abs() >= 90. {
                    let forward = (self.v_travel > 0.) != natural;
                    self.v_travel = 0.;
                    self.hopped = true;
                    let from = self.active.clone();
                    self.keypress(match (vertical, forward) {
                        (true, true) => "focus_down",
                        (true, false) => "focus_up",
                        (false, true) => "focus_right",
                        (false, false) => "focus_left",
                    });
                    let to = self.active.clone();
                    self.flash_monitor_fling(&from, &to);
                }
                return (false, false);
            }
            let after = s.columns.get(s.focus).map(|c| (c.active, c.frac));
            if after == prev {
                return (false, signed.abs() > 1e-6);
            }
        } else {
            self.scroll_frac += strip_scroll_px(signed, s.area.length(), contact_dpi);
            let whole = self.scroll_frac.trunc();
            self.scroll_frac -= whole;
            let delta_px = whole as i32;
            if delta_px == 0 {
                return (false, false);
            }
            let prev_offset = s.offset;
            let prev_focus = s.focus;
            s.scroll(delta_px);
            if self.hot.scroll_autofocus {
                s.focus_nearest_center();
            }
            if s.offset == prev_offset && s.focus == prev_focus {
                return (false, true);
            }
        }
        // Under the fingers the strip follows with no easing at all (one to one). The momentum after the
        // lift is stepped at frame rate (see `fast_tick`), so it is placed directly too: re-targeting a
        // 70 ms ease every step restarted the curve each time, the stutter in "scroll is not smooth".
        let _ = live;
        self.instant = true;
        if self.diag.enabled || crate::obs::active() {
            let frac = s.columns.get(s.focus).map(|c| c.frac).unwrap_or(0.0);
            diag::trace(format!(
                "PAD scroll live={live} axis={} d={d:.2} offset={} focus={} frac={frac:.4}",
                if vertical { 'v' } else { 'h' },
                s.offset,
                s.focus
            ));
        }
        self.action = "scroll";
        self.dirty = true;
        (true, false)
    }
    /// A wheel over a taskbar: scroll the strip of that monitor along its own axis (sideways on a landscape
    /// monitor, up and down on a portrait one); wheel down / tilt right moves forward, whichever wheel is used.
    /// Focus follows the window nearest the centre and settles shortly after the wheel stops.
    fn wheel(&mut self, delta: i32, tilt: bool, shift: bool, at: (i32, i32)) {
        if let Some(rec) = self.gesture_rec.as_mut() {
            rec.push(serde_json::json!({ "kind": "wheel", "delta": delta, "tilt": tilt, "shift": shift, "x": at.0, "y": at.1 }));
        }
        if self.blocked() || self.drag.is_some() || self.pad.is_some() {
            return;
        }
        let Some(name) = self
            .displays
            .iter()
            .find(|m| contains(m.2, at))
            .map(|m| m.0.clone())
        else {
            return;
        };
        if self
            .desktop
            .is_some_and(|d| self.strips.contains_key(&(d, name.clone())))
        {
            self.active = name;
        }
        // A latched border keeps resizing until the mouse moves.
        if let Some((key, col, leading, at0)) = self.edge_latch.clone() {
            let now = self.backend.cursor_pos();
            if (now.0 - at0.0).abs() + (now.1 - at0.1).abs() > EDGE_LATCH_JITTER_PX {
                self.release_edge_latch();
            } else {
                self.wheel_resize(delta, tilt, &key, col, leading);
                return;
            }
        }
        // Wheel-click modes: the wheel acts like three or four fingers (see `middle_clicks`).
        if self.wheel_fingers != 0 {
            self.wheel_mode_at = Instant::now();
            self.wheel_mode_scrolled = true;
            let horizontal = self
                .key()
                .and_then(|k| self.strips.get(&k))
                .is_none_or(|s| s.area.horizontal());
            let notches = delta.clamp(-240, 240) as f64 / 120.;
            if self.wheel_fingers == 4 || tilt {
                // Four fingers move the window along the strip; three fingers' sideways travel (the tilt wheel) rolls
                // the focused group.
                let forward_if_positive = tilt;
                self.wheel_acc += if forward_if_positive {
                    notches
                } else {
                    -notches
                };
                while self.wheel_acc.abs() >= 1. {
                    let fwd = self.wheel_acc > 0.;
                    self.wheel_acc -= self.wheel_acc.signum();
                    let key = match (self.wheel_fingers, horizontal, fwd) {
                        (4, _, false) => "move_left",
                        (4, _, true) => "move_right",
                        (_, true, false) => "focus_up",
                        (_, true, true) => "focus_down",
                        (_, false, false) => "focus_left",
                        (_, false, true) => "focus_right",
                    };
                    self.quick = true;
                    self.keypress(key);
                }
                return;
            }
        } else if let Some((_, key, col, leading)) =
            self.edge_zones().into_iter().find(|z| contains(z.0, at))
        {
            self.edge_latch = Some((key.clone(), col, leading, self.backend.cursor_pos()));
            self.edge_frac = 0.;
            self.update_wheel_capture();
            self.wheel_resize(delta, tilt, &key, col, leading);
            return;
        }
        let step = self.hot.win_wheel_step_px;
        // Wheel down is a negative delta; the tilt wheel is positive to the right. Fine touchpad steps scroll by
        // their fraction of a notch; a fast spin can pack several notches into one event: at most two per event.
        let delta = delta.clamp(-240, 240);
        let notches = if tilt { delta } else { -delta } as f64 / 120.;
        if !self.pad_scrolling && (self.inertia.is_some() || self.settle.is_some()) {
            self.settle_pending_rolls();
        }
        self.scroll_start_focus = None;
        self.scroll_dpi = None;
        self.inertia = None;
        let now = Instant::now();
        let Some(key) = self.key() else { return };
        // Marks the coming settle as the wheel's, so focus follows the window the scroll brought in.
        self.wheel_mode = Some((key.clone(), now, false, false));
        let Some(s) = self.strips.get_mut(&key) else {
            return;
        };
        let _ = (tilt, shift);
        s.scroll((notches * step).round() as i32);
        s.focus_nearest_center();
        if self.diag.enabled || crate::obs::active() {
            diag::trace(format!(
                "WHEEL delta={delta} tilt={tilt} offset={} focus={}",
                s.offset, s.focus
            ));
        }
        self.action = "scroll";
        self.quick = true;
        self.dirty = true;
        self.settle = Some(Instant::now() + Duration::from_millis(260));
    }
    /// The resizable borders of every strip's active window: a thin band along each outer edge that is a real window
    /// edge (not cut by the work area). `(band, strip, column, leading)`; a wheel turned over a band resizes it.
    pub(crate) fn edge_zones(&self) -> Vec<(Rect, Key, usize, bool)> {
        // Where Windows shows its resize arrows: the invisible resize border outside the visible edge (at least 6 px,
        // more when the window reports a wider one) and 2 px inside it, never past the monitor.
        const OUT_MIN: i32 = 6;
        const IN: i32 = 2;
        let stack_peek = self.hot.stack_peek_px.unwrap_or(DEFAULT_STACK_PEEK);
        let mut out = Vec::new();
        if self.blocked() || self.drag.is_some() || self.pad.is_some() {
            return out;
        }
        for (key, s) in &self.strips {
            if Some(key.0) != self.desktop
                || s.fullscreen_id().is_some()
                || s.focus >= s.columns.len()
            {
                continue;
            }
            let Some(id) = s.active() else { continue };
            let Some(r) = s
                .rects(stack_peek)
                .into_iter()
                .find(|(w, _)| *w == id)
                .map(|(_, r)| r)
            else {
                continue;
            };
            let Some(c) = clip(r, s.area) else { continue };
            let Some((mlo, mhi, _mon)) = self
                .displays
                .iter()
                .find(|m| m.0 == key.1)
                .map(|m| (m.1.x, m.1.y, m.2))
            else {
                continue;
            };
            let horizontal = s.area.horizontal();
            let (win, vis) = (self.backend.window_rect(id), self.backend.frame(id));
            let reach = |lead: bool| {
                let extra = match (win, vis) {
                    (Some(w), Some(v)) if horizontal => {
                        if lead {
                            v.x - w.x
                        } else {
                            w.x + w.w - (v.x + v.w)
                        }
                    }
                    (Some(w), Some(v)) => {
                        if lead {
                            v.y - w.y
                        } else {
                            w.y + w.h - (v.y + v.h)
                        }
                    }
                    _ => 0,
                };
                extra.max(OUT_MIN)
            };
            for lead in [true, false] {
                if lead && s.focus == 0 {
                    continue;
                }
                let (lo, hi, mlo, mhi, whole) = if horizontal {
                    (
                        r.x,
                        r.x + r.w,
                        mlo,
                        mlo + s.area.w,
                        c.x == r.x || c.x + c.w == r.x + r.w,
                    )
                } else {
                    (
                        r.y,
                        r.y + r.h,
                        mhi,
                        mhi + s.area.h,
                        c.y == r.y || c.y + c.h == r.y + r.h,
                    )
                };
                let _ = whole;
                // The edge must really be that window's: not cut off by the work area (scrolled partly out).
                let (clo, chi) = if horizontal {
                    (c.x, c.x + c.w)
                } else {
                    (c.y, c.y + c.h)
                };
                if (lead && clo != lo) || (!lead && chi != hi) {
                    continue;
                }
                // #204: an edge flush with the monitor's outside boundary is never a resize handle
                // (wheel or mouse drag). Resize between neighbouring tiles is preserved.
                if (lead && lo <= mlo) || (!lead && hi >= mhi) {
                    continue;
                }
                let (from, to) = if lead {
                    (lo - reach(true), lo + IN)
                } else {
                    (hi - IN, hi + reach(false))
                };
                let (from, to) = (from.max(mlo), to.min(mhi));
                if to <= from {
                    continue;
                }
                let band = if horizontal {
                    Rect {
                        x: from,
                        w: to - from,
                        ..c
                    }
                } else {
                    Rect {
                        y: from,
                        h: to - from,
                        ..c
                    }
                };
                out.push((band, key.clone(), s.focus, lead));
            }
        }
        out
    }
    /// A wheel turned over a resizable border resizes it: along the strip axis the border follows the scroll (a
    /// trackpad two-finger swipe across it); the other axis, and any mouse wheel in landscape, grows on up and
    /// shrinks on down. 30 px per notch.
    fn wheel_resize(&mut self, delta: i32, tilt: bool, key: &Key, col: usize, leading: bool) {
        let Some(s) = self.strips.get_mut(key) else {
            return;
        };
        let n = delta.clamp(-240, 240) as f64 / 120.;
        let growth = if s.area.horizontal() {
            if tilt {
                if leading { -n } else { n }
            } else {
                n
            }
        } else if tilt {
            n
        } else {
            let moved = -n;
            if leading { -moved } else { moved }
        };
        self.edge_frac += growth * 30.;
        let px = self.edge_frac.trunc() as i32;
        self.edge_frac -= px as f64;
        let Some(s) = self.strips.get_mut(key) else {
            return;
        };
        if px == 0 || col >= s.columns.len() {
            return;
        }
        // Never past the app's maximum, the strip, nor (core) below the app's minimum or the neighbour's.
        let (max_w, max_h) = s.columns[col]
            .members
            .get(s.columns[col].active)
            .map(|&m| self.backend.maximum_size(m))
            .unwrap_or((i32::MAX, i32::MAX));
        let cap = if s.area.horizontal() { max_w } else { max_h }.min(s.area.length());
        let len = (s.columns[col].length + px).min(cap.max(s.columns[col].length.min(cap)));
        if len == s.columns[col].length {
            return;
        }
        s.resize(col, len, leading);
        self.active = key.1.clone();
        self.action = "resize";
        self.instant = true;
        self.reveal();
    }
    /// The wheel button pressed 2 times (three fingers) or 3+ times (toggle group mode) in quick succession.
    fn middle_clicks(&mut self, n: u32) {
        if n >= 3 {
            self.toggle_group_mode();
            return;
        }
        self.wheel_fingers = 3;
        self.wheel_mode_at = Instant::now();
        self.wheel_mode_scrolled = false;
        self.wheel_acc = 0.;
        self.update_wheel_capture();
    }
    /// Bounds of the monitor the mouse is on (the first monitor when it is outside every one).
    fn mouse_monitor(&self) -> Option<Rect> {
        let (px, py) = self.backend.cursor_pos();
        self.displays
            .iter()
            .map(|m| m.2)
            .find(|b| px >= b.x && py >= b.y && px < b.x + b.w && py < b.y + b.h)
            .or_else(|| self.displays.first().map(|m| m.2))
    }
    /// Latch group mode on or off and show or hide the "Group mode" OSD on the monitor the mouse is on.
    fn set_group_mode(&mut self, on: bool) {
        self.group_mode = on;
        self.badge_on = if on { self.mouse_monitor() } else { None };
        self.backend.set_group_badge(self.badge_on);
    }
    /// #209: show the fling arrow OSD on the destination monitor for a short moment.
    fn show_fling_osd(&mut self, monitor: Rect, dir: (i8, i8)) {
        if dir == (0, 0) {
            return;
        }
        self.fling_badge = Some((
            monitor,
            dir,
            Instant::now() + Duration::from_millis(crate::group_badge::FLING_MS),
        ));
        self.backend.flash_fling(Some(monitor), dir);
    }
    /// Fling arrows between two monitors, pointing from the source toward the destination screen.
    fn flash_monitor_fling(&mut self, from: &str, to: &str) {
        if from == to {
            return;
        }
        let centre = |name: &str| {
            self.displays
                .iter()
                .find(|m| m.0 == name)
                .map(|m| (m.2.x + m.2.w / 2, m.2.y + m.2.h / 2, m.2))
        };
        let (Some((ax, ay, _)), Some((bx, by, mon))) = (centre(from), centre(to)) else {
            return;
        };
        let (dx, dy) = ((bx - ax) as i64, (by - ay) as i64);
        let dir = if dx.abs() >= dy.abs() {
            (if dx >= 0 { 1 } else { -1 }, 0)
        } else {
            (0, if dy >= 0 { 1 } else { -1 })
        };
        self.show_fling_osd(mon, dir);
    }
    fn expire_fling_osd(&mut self) {
        if let Some((_, _, until)) = self.fling_badge
            && Instant::now() >= until
        {
            self.fling_badge = None;
            self.backend.flash_fling(None, (0, 0));
        }
    }
    /// Keep the pill on the monitor the mouse is on while group mode stays latched.
    fn follow_group_badge(&mut self) {
        if self.group_mode && self.badge_on != self.mouse_monitor() {
            self.badge_on = self.mouse_monitor();
            self.backend.set_group_badge(self.badge_on);
        }
    }
    /// Four-finger double tap or three wheel clicks: groups are locked until this latches group mode on; it ends with
    /// the next join or detach, or when toggled again.
    fn toggle_group_mode(&mut self) {
        self.set_group_mode(!self.group_mode);
        self.action = "drag_reflow";
        self.instant = false;
        self.dirty = true;
    }
    fn update_wheel_capture(&self) {
        crate::win32::WHEEL_CAPTURE.store(
            self.wheel_fingers != 0 || self.edge_latch.is_some(),
            std::sync::atomic::Ordering::Release,
        );
    }
    fn release_edge_latch(&mut self) {
        self.edge_latch = None;
        self.edge_frac = 0.;
        self.update_wheel_capture();
    }
    fn end_wheel_mode(&mut self) {
        self.wheel_fingers = 0;
        self.wheel_acc = 0.;
        self.update_wheel_capture();
    }
    fn pad_scroll_end(&mut self) {
        if !std::mem::take(&mut self.pad_scrolling) {
            return;
        }
        self.scroll_frac = 0.;
        let scroll_dpi = self.scroll_dpi.take();
        if self.hopped {
            // A swipe that hopped monitors ignores the rest of the gesture and queues no settle or momentum, so
            // the lift itself must reach the renderer as a non-live scene even though it changes no layout, or
            // live stand-ins poll forever (#108 L1). Every other lift ends with its settle or momentum scene.
            if self.last_scene_live {
                self.dirty = true;
            }
            self.scroll_samples.clear();
            self.clear_scroll_state();
            return;
        }
        // Momentum: a swipe that was still moving when the fingers lifted keeps going and slows down, the
        // way a page or a phone list does.
        let now = Instant::now();
        let vertical = self.scroll_samples.back().map(|s| s.2).unwrap_or(false);
        let mut recent = Vec::new();
        for (t, d, v) in &self.scroll_samples {
            let age = now.duration_since(*t);
            if age <= Duration::from_millis(100) && *v == vertical {
                recent.push((age.as_secs_f64(), *d));
            }
        }
        self.scroll_samples.clear();
        let unit_dpi = scroll_dpi.unwrap_or(96.0).max(1.0);
        let total_travel_in: f64 = recent.iter().map(|&(_, d)| d).sum::<f64>() / unit_dpi;
        let speed = scroll_fling_velocity(&recent);
        let speed_ips = speed / unit_dpi;
        let fling_dir = fling_advance_direction(
            speed_ips,
            total_travel_in,
            self.hot.swipe_natural_direction,
            250.0 / 96.0,
            18.0 / 96.0,
        );
        // Deliberate fling while still on (or just reaching) the adjacent target: choose the destination at
        // lift and animate directly to it in one continuous motion (no inertia decay pause + second slide).
        if let (Some(dir), Some((start_key, start_win))) =
            (fling_dir, self.scroll_start_focus.take())
            && self.key().as_ref() == Some(&start_key)
            && let Some(s) = self.strips.get_mut(&start_key)
        {
            let along = vertical != s.area.horizontal();
            let mut handled = false;
            if along {
                if self.hot.scroll_autofocus
                    && s.active() == Some(start_win)
                    && !s.columns.is_empty()
                {
                    s.settle_roll();
                    let max_col = s.columns.len().saturating_sub(1) as isize;
                    s.focus = (s.focus as isize + dir).clamp(0, max_col) as usize;
                    handled = true;
                }
            } else if let Some((start_col, start_member)) = s.locate(start_win)
                && s.focus == start_col
                && let Some(c) = s.columns.get_mut(start_col)
                && c.members.len() > 1
            {
                let n = c.members.len() as isize;
                let target = if c.wraps() {
                    (start_member as isize + dir).rem_euclid(n) as usize
                } else {
                    (start_member as isize + dir).clamp(0, n - 1) as usize
                };
                let pos = c.active as f64 + c.frac;
                let nearest = if c.wraps() {
                    (pos.round() as isize).rem_euclid(n) as usize
                } else {
                    (pos.round() as isize).clamp(0, n - 1) as usize
                };
                if nearest == start_member || nearest == target {
                    c.active = target;
                    c.frac = 0.0;
                    handled = true;
                }
            }
            if handled {
                let id = s.active();
                self.inertia = None;
                self.settle = None;
                self.wheel_mode = None;
                self.action = "scroll";
                self.quick = true;
                self.reveal();
                if self.hot.scroll_autofocus {
                    self.scroll_hold_fg = None;
                    if let Some(id) = id {
                        self.activate_window(id);
                    }
                } else {
                    self.scroll_hold_fg = self.managed_foreground_id(self.backend.foreground());
                }
                return;
            }
        }
        self.scroll_start_focus = None;
        let enabled = self.hot.swipe_inertia;
        if enabled && speed_ips.abs() > (220.0 / 96.0) {
            self.inertia = Some((vertical, speed, now, scroll_dpi));
            self.settle = None;
        } else {
            // Settle only after the fingers have stayed off for a moment, so a swipe that continues
            // right away is not interrupted by a snap and a focus change.
            self.settle = Some(now + Duration::from_millis(220));
        }
    }
    /// One tick of momentum.
    fn pad_inertia(&mut self) {
        let Some((vertical, speed, last, dpi)) = self.inertia else {
            return;
        };
        let now = Instant::now();
        let dt = now.duration_since(last).as_secs_f64().min(0.1);
        let (_, clamped) = self.scroll_by(speed * dt, vertical, false, dpi);
        let speed = speed * 0.78f64.powf(dt / 0.032);
        let speed_ips = speed / dpi.unwrap_or(96.0).max(1.0);
        if clamped || speed_ips.abs() < (120.0 / 96.0) || self.blocked() {
            self.inertia = None;
            self.settle = Some(now + Duration::from_millis(120));
        } else {
            self.inertia = Some((vertical, speed, now, dpi));
        }
    }
    fn pad_settle(&mut self) {
        self.settle = None;
        self.scroll_start_focus = None;
        self.scroll_dpi = None;
        let from_wheel = self.wheel_mode.take().is_some();
        if self.blocked() {
            return;
        }
        if let Some(s) = self.key().and_then(|k| self.strips.get_mut(&k)) {
            s.settle_roll();
        }
        let id = self
            .key()
            .and_then(|k| self.strips.get(&k))
            .and_then(|s| s.active());
        self.action = "scroll";
        self.quick = true;
        if from_wheel || self.hot.scroll_autofocus {
            self.reveal();
            self.scroll_hold_fg = None;
            if let Some(id) = id {
                self.activate_window(id)
            }
        } else {
            // Free scroll (#87, #88): keep the exact scrolled offset where the user stopped
            // without snapping back/forward, while marking dirty so the live overlay settles.
            self.dirty = true;
            self.scroll_hold_fg = self.managed_foreground_id(self.backend.foreground());
        }
    }
    fn pad_begin(&mut self) {
        if self.blocked() || self.drag.is_some() {
            return;
        }
        self.clear_scroll_state();
        let focused = self.backend.foreground();
        if self.owning(focused).is_some() {
            self.select(focused)
        }
        let Some(id) = self
            .key()
            .and_then(|k| self.strips.get(&k))
            .and_then(|s| s.active())
        else {
            return;
        };
        let Some(rect) = self.backend.window_rect(id) else {
            return;
        };
        self.drag_begin(id);
        let Some(d) = self.drag.as_mut() else {
            return;
        };
        d.pad_drag = true;
        d.moved = true;
        d.saw_lbutton_down = false;
        // Keep the cursor where it is when it is over the window, and carry the window by the offset between
        // the two (no recentring). A cursor elsewhere (another monitor, a desktop gap) would make the window
        // jump by that offset, so only then is it brought to the window's centre.
        let frame = self.backend.frame(id).unwrap_or(rect);
        let (px, py) = self.backend.cursor_pos();
        let over_window =
            px >= frame.x && px < frame.x + frame.w && py >= frame.y && py < frame.y + frame.h;
        let (cx, cy) = if over_window {
            (px, py)
        } else {
            let c = (frame.x + frame.w / 2, frame.y + frame.h / 2);
            self.backend.set_cursor_pos(c.0, c.1);
            c
        };
        // #111: four-finger movement stays strictly on its starting monitor; only a qualifying fling transfers.
        let home = self.owning(id);
        let own = home
            .as_ref()
            .and_then(|k| self.displays.iter().find(|m| m.0 == k.1).map(|m| m.2))
            .or_else(|| {
                self.displays
                    .iter()
                    .find(|m| {
                        cx >= m.2.x && cx < m.2.x + m.2.w && cy >= m.2.y && cy < m.2.y + m.2.h
                    })
                    .map(|m| m.2)
            });
        let Some(b) = own else {
            // No monitor to confine the drag to: do not pick the window up at all.
            self.drag = None;
            return;
        };
        // The grab point is confined to the home monitor (#111). The window may overhang an edge: a window as
        // wide as the monitor must still move across the strip axis, so its rect is not clamped.
        let limits = (
            b.x as f64,
            b.y as f64,
            (b.x + b.w - 1).max(b.x) as f64,
            (b.y + b.h - 1).max(b.y) as f64,
        );
        let now = Instant::now();
        if let Some(d) = self.drag.as_mut() {
            d.start_point = (cx, cy);
            d.point = (cx, cy);
            d.dwell_anchor = (cx, cy);
            d.destination = home.clone();
        }
        let home_lock = self.gesture.axis_lock.and(
            home.as_ref()
                .and_then(|k| self.strips.get(k))
                .map(|st| st.area.horizontal()),
        );
        self.pad = Some(PadDrag {
            id,
            grab: ((cx - rect.x) as f64, (cy - rect.y) as f64),
            cursor: (cx as f64, cy as f64),
            limits,
            seen: now,
            last_contact: now,
            speed: 0.,
            moved: now,
            samples: Default::default(),
            lock: home_lock,
            line: if home_lock.unwrap_or(true) {
                cy as f64
            } else {
                cx as f64
            },
            home,
            col_axis: None,
            col_accum: (0., 0.),
        });
    }
    fn pad_move(&mut self, dx: f64, dy: f64) {
        let base = self.hot.swipe_drag_gain;
        let accel = self.hot.swipe_drag_accel;
        let stack_peek = self.hot.stack_peek_px.unwrap_or(DEFAULT_STACK_PEEK);
        let perp_thresh = (2.0 * self.hot.axis_lock_deadzone).max(20.0);
        // The visible rect of the window's own group column (None for a lone window or a gone strip).
        let column = self.pad.as_ref().and_then(|p| {
            let s = p.home.as_ref().and_then(|k| self.strips.get(k))?;
            let (ci, _) = s.locate(p.id)?;
            if s.columns[ci].members.len() < 2 {
                return None;
            }
            let own = s.columns[ci].members.clone();
            s.rects(stack_peek)
                .into_iter()
                .filter(|(id, _)| own.contains(id))
                .filter_map(|(_, r)| r.intersect(s.area))
                .reduce(|a, b| a.union(b))
        });
        let home_horizontal = self
            .pad
            .as_ref()
            .and_then(|p| p.home.as_ref())
            .and_then(|k| self.strips.get(k))
            .map(|s| s.area.horizontal())
            .unwrap_or(true);
        let Some(p) = self.pad.as_mut() else { return };
        let inside = |r: Rect, c: (f64, f64)| {
            c.0 >= r.x as f64
                && c.0 < (r.x + r.w) as f64
                && c.1 >= r.y as f64
                && c.1 < (r.y + r.h) as f64
        };
        let in_column = column.is_some_and(|r| inside(r, p.cursor));
        // Raw deltas feed the fling velocity (a throw may go any way) and trackpad perpendicular stack entry.
        let (raw_dx, raw_dy) = (dx, dy);
        let (mut dx, mut dy) = (dx, dy);
        // #111: axis lock keeps the carry along the strip axis outside own group column; never releases
        // to cross monitors on an ordinary drag.
        if let Some(h) = p.lock
            && !in_column
        {
            if h {
                dy = 0.;
            } else {
                dx = 0.;
            }
        }
        // Inside the own group column the same track rule applies, with the track picked by the first move.
        if p.lock.is_some() && in_column {
            let axis = match p.col_axis {
                Some(a) => {
                    // Drift off the track is held; a deliberate push across it (perp threshold) switches tracks.
                    let (on, off) = if a {
                        (raw_dx, raw_dy)
                    } else {
                        (raw_dy, raw_dx)
                    };
                    if on.abs() >= off.abs() {
                        p.col_accum = (0., 0.);
                    }
                    p.col_accum.0 += off;
                    if p.col_accum.0.abs() >= perp_thresh {
                        p.col_accum = (0., 0.);
                        Some(!a)
                    } else {
                        Some(a)
                    }
                }
                None => {
                    p.col_accum.0 += raw_dx;
                    p.col_accum.1 += raw_dy;
                    (p.col_accum.0.hypot(p.col_accum.1) >= self.hot.axis_lock_deadzone)
                        .then(|| p.col_accum.0.abs() >= p.col_accum.1.abs())
                }
            };
            p.col_axis = axis;
            match axis {
                Some(true) => dy = 0.,
                Some(false) => dx = 0.,
                None => {
                    dx = 0.;
                    dy = 0.;
                }
            }
        } else {
            p.col_axis = None;
            p.col_accum = (0., 0.);
        }
        let now = Instant::now();
        let dt = now.duration_since(p.seen).as_secs_f64().clamp(0.008, 0.1);
        let speed = raw_dx.hypot(raw_dy) / dt;
        p.speed = p.speed * 0.8 + speed * 0.2;
        let gain = base * (1. + accel * p.speed / 1000.).min(1.6);
        p.seen = now;
        p.samples.push_back((now, raw_dx, raw_dy));
        while p
            .samples
            .front()
            .is_some_and(|s| now.duration_since(s.0) > Duration::from_millis(150))
        {
            p.samples.pop_front();
        }
        // #113: four-finger trackpad perpendicular swipe after middle-range preview commits/cancels stack entry.
        let mut perp_triggered = false;
        if let Some(d) = self.drag.as_mut()
            && d.pad_drag
        {
            let raw_perp = if home_horizontal { raw_dy } else { raw_dx };
            match d.phase {
                DragPhase::MiddleGroup { target, .. } => {
                    // Swiping along the group axis rolls the carousel: each step moves the drop slot to the next /
                    // previous member (up / left = previous). The slot stops at the first / last member.
                    d.pad_perp_accum += raw_perp;
                    if d.pad_perp_accum.abs() >= perp_thresh {
                        let step: i64 = if d.pad_perp_accum < 0.0 { -1 } else { 1 };
                        d.pad_perp_accum = 0.0;
                        let members: Vec<isize> = self
                            .strips
                            .get(&d.key)
                            .and_then(|st| {
                                st.locate(target)
                                    .map(|(c, _)| st.columns[c].members.clone())
                            })
                            .unwrap_or_default();
                        let held = d.id;
                        let members: Vec<isize> =
                            members.into_iter().filter(|m| *m != held).collect();
                        let direction = match d.phase {
                            DragPhase::MiddleGroup { direction, .. } => direction,
                            _ => 0,
                        };
                        let cur = d.group_slot_in(&members, target, direction) as i64;
                        let n = cur + step;
                        if n >= 0 && n as usize <= members.len() {
                            d.group_slot = Some(n as usize);
                            perp_triggered = true;
                        }
                    }
                }
                _ => {
                    d.pad_perp_accum = 0.0;
                }
            }
        }
        if perp_triggered {
            self.action = "drag_reflow";
            self.instant = false;
            self.dirty = true;
        }
        let (l, t, r, b) = p.limits;
        p.cursor.0 = (p.cursor.0 + dx * gain).clamp(l, r);
        p.cursor.1 = (p.cursor.1 + dy * gain).clamp(t, b);
        if let Some(h) = p.lock
            && column.is_some()
            && !column.is_some_and(|r| inside(r, p.cursor))
        {
            let c = if h { &mut p.cursor.1 } else { &mut p.cursor.0 };
            let gap = p.line - *c;
            *c = if gap.abs() < 2. {
                p.line
            } else {
                *c + gap * 0.5
            };
        }
        let (cx, cy) = (p.cursor.0.round() as i32, p.cursor.1.round() as i32);
        let (wx, wy) = (
            (p.cursor.0 - p.grab.0).round() as i32,
            (p.cursor.1 - p.grab.1).round() as i32,
        );
        let pid = p.id;
        let (wx, wy) = {
            let home_name = p.home.as_ref().map(|k| k.1.clone());
            let others: Vec<Rect> = self
                .displays
                .iter()
                .filter(|m| Some(&m.0) != home_name.as_ref())
                .map(|m| m.2)
                .collect();
            let size = self
                .backend
                .frame(pid)
                .map(|f| (f.w, f.h))
                .unwrap_or((0, 0));
            keep_off_other_monitors(
                Rect {
                    x: wx,
                    y: wy,
                    w: size.0,
                    h: size.1,
                },
                &others,
            )
        };
        let should_move = now.duration_since(p.moved)
            >= Duration::from_micros(planor::pacing::pad_move_min_interval_us(
                self.max_refresh_hz,
            ));
        if should_move {
            p.moved = now;
        }
        self.backend.set_cursor_pos(cx, cy);
        if should_move {
            let _gspan = perf::SpanGuard::new(perf::SpanKind::GestureToPlace);
            self.backend.move_window_async(pid, wx, wy);
            self.drag_update();
        }
    }
    /// Five fingers while carrying a window: nothing is dropped, the layout puts the window back.
    /// Do NOT reset `self.gesture` here: `Gesture::sample` already set `vetoed = true` so the
    /// staged lift (5 -> 4 -> 3 -> 0) stays ignored until fewer than 3 fingers remain.
    fn pad_cancel(&mut self) {
        if self.pad.take().is_some() {
            self.drag = None;
            self.flung = false;
            self.instant = true;
            self.force_place = true;
            self.dirty = true;
        }
    }
    fn pad_end(&mut self) {
        let Some(p) = self.pad.take() else { return };
        self.gesture = Default::default();
        let now = Instant::now();
        let ages: Vec<(f64, f64, f64)> = p
            .samples
            .iter()
            .map(|(t, dx, dy)| (now.duration_since(*t).as_secs_f64(), *dx, *dy))
            .collect();
        let (vx, vy) = planor::fling_velocity(&ages);
        let (fx, fy) = {
            let home_name = p.home.as_ref().map(|k| k.1.clone());
            let others: Vec<Rect> = self
                .displays
                .iter()
                .filter(|m| Some(&m.0) != home_name.as_ref())
                .map(|m| m.2)
                .collect();
            let size = self
                .backend
                .frame(p.id)
                .map(|f| (f.w, f.h))
                .unwrap_or((0, 0));
            keep_off_other_monitors(
                Rect {
                    x: (p.cursor.0 - p.grab.0).round() as i32,
                    y: (p.cursor.1 - p.grab.1).round() as i32,
                    w: size.0,
                    h: size.1,
                },
                &others,
            )
        };
        self.backend.move_window_async(p.id, fx, fy);
        let threshold = self.hot.swipe_fling_speed;
        // A committed group entry or stack exit is the gesture; a brisk lift must not turn it into a transfer.
        let committed = self.drag.as_ref().is_some_and(|d| {
            matches!(
                d.phase,
                DragPhase::MiddleGroup { direction, .. } if direction != 0 || d.group_slot.is_some()
            ) || matches!(d.phase, DragPhase::StackExit { .. })
        });
        if self.hot.swipe_fling_enabled && !committed && vx.hypot(vy) >= threshold {
            let (dx, dy) = if vx.abs() >= vy.abs() {
                (if vx > 0. { 1 } else { -1 }, 0)
            } else {
                (0, if vy > 0. { 1 } else { -1 })
            };
            let current = self
                .drag
                .as_ref()
                .map(|d| d.key.1.clone())
                .or_else(|| self.key().map(|k| k.1));
            let bounds = self.displays.iter().map(|m| m.2).collect::<Vec<_>>();
            // #111: a fling transfers only across a connected/reachable monitor boundary, never a disconnected gap.
            let dest = current
                .as_ref()
                .and_then(|n| self.displays.iter().position(|m| &m.0 == n))
                .and_then(|i| {
                    // Up, down, left or right only (dominant axis, no diagonals): the monitor on that side nearest the
                    // centre, even when it is offset or across a small gap.
                    planor::fling_target(bounds[i], &bounds, dx, dy)
                });
            if let Some(i) = dest {
                let b = bounds[i];
                let dest_mon = self.displays[i].0.clone();
                let from_mon = current.clone().unwrap_or_default();
                self.flash_monitor_fling(&from_mon, &dest_mon);
                self.backend.set_cursor_pos(b.x + b.w / 2, b.y + b.h / 2);
                if let Some(d) = self.drag.as_mut() {
                    d.destination = Some((d.key.0, dest_mon));
                    d.phase = DragPhase::None;
                    d.target = None;
                    d.mode = planor::Drag::None;
                }
                self.flung = true;
            }
        }
        self.drag_end(p.id)
    }
    fn drag_update(&mut self) {
        self.drag_update_inner(true, false);
    }
    fn drag_update_inner(&mut self, allow_edge_scroll: bool, poll_release: bool) {
        let Some((drag_id, drag_key)) = self.drag.as_ref().map(|d| (d.id, d.key.clone())) else {
            return;
        };
        if !self.backend.is_window(drag_id)
            || !self.backend.is_visible(drag_id)
            || self.backend.is_iconic(drag_id)
            || self.owning(drag_id).as_ref() != Some(&drag_key)
        {
            self.drag = None;
            self.dirty = true;
            return;
        }
        let now = Instant::now();
        let hot = self.hot;
        let Some(d) = self.drag.as_mut() else { return };
        let release_sampled = d.lbutton_up_since.is_some();
        if d.moved || d.resizing {
            // The overlay hole over the dragged window's live frame must follow it every update.
            self.holes_stale = true;
        }
        if !d.pad_drag && poll_release {
            if !release_sampled && self.backend.primary_button_down() {
                d.saw_lbutton_down = true;
            } else if d.saw_lbutton_down {
                let since = *d.lbutton_up_since.get_or_insert_with(Instant::now);
                if self.backend.in_movesize(drag_id) == Some(false) {
                    let exited = d.movesize_exit_since.get_or_insert_with(Instant::now);
                    if exited.elapsed() >= Duration::from_millis(500) {
                        self.drag = None;
                        self.force_place = true;
                        self.dirty = true;
                        return;
                    }
                } else {
                    d.movesize_exit_since = None;
                }
                if since.elapsed() >= Duration::from_millis(250) && !d.visuals_cleared {
                    d.visuals_cleared = true;
                    self.dirty = true;
                }
            }
        }
        if release_sampled {
            return;
        }
        let allow_edge_scroll = allow_edge_scroll && d.lbutton_up_since.is_none();
        if !d.pad_drag
            && !d.resizing
            && !d.moved
            && let Some(cur) = self.backend.frame(d.id)
        {
            if is_edge_resize(d.original, cur) {
                d.resizing = true;
            } else if (cur.x - d.original.x).abs() > 2
                || (cur.y - d.original.y).abs() > 2
                || (cur.w - d.original.w).abs() > 2
                || (cur.h - d.original.h).abs() > 2
            {
                d.moved = true;
            }
        }
        if d.resizing || !d.moved {
            if d.target.is_some()
                || d.mode != planor::Drag::None
                || d.phase != DragPhase::None
                || d.destination.is_some()
            {
                d.target = None;
                d.entry_edge = None;
                d.target_rect = None;
                d.dwell_since = None;
                d.phase = DragPhase::None;
                d.mode = planor::Drag::None;
                d.destination = None;
                d.edge_scroll_at = None;
                d.edge_scroll_frac = 0.0;
                d.edge_scroll_dir = 0;
                d.edge_scroll_since = None;
                d.edge_scroll_vel = 0.0;
                self.dirty = true;
            }
            // A live mouse edge resize reflows the neighbour and the strip as the pointer moves, just like the
            // wheel-border resize: otherwise the resized window grows over its neighbour until mouse release
            // (Win+W 2026-12-14 #172). The final frame is still committed at MOVESIZEEND (min/max/snap-back).
            let resizing = d.resizing;
            let original = d.original;
            let drag_id = d.id;
            if resizing && let Some(cur) = self.backend.frame(drag_id) {
                if let Some(s) = self.strips.get_mut(&drag_key) {
                    if let Some((col, _)) = s.locate(drag_id) {
                        let horizontal = s.area.horizontal();
                        let leading = if horizontal {
                            cur.x != original.x
                        } else {
                            cur.y != original.y
                        };
                        let len = if horizontal { cur.w } else { cur.h };
                        let origin_len = if horizontal { original.w } else { original.h };
                        // Only follow a drag whose start frame matched the tile layout (not an app's own frame
                        // mismatch): a cancelled resize must leave such a mismatched slot and neighbour untouched.
                        let aligned = (origin_len - s.columns[col].length).abs() <= 2;
                        let outer = self
                            .displays
                            .iter()
                            .find(|m| m.0 == drag_key.1)
                            .is_some_and(|m| {
                                outer_boundary_resize_ignored(original, cur, m.1, horizontal)
                            });
                        if aligned && !outer && len > 0 && s.columns[col].length != len {
                            s.resize(col, len, leading);
                            self.active = drag_key.1.clone();
                            self.action = "resize";
                            self.instant = true;
                            self.force_place = true;
                            self.dirty = true;
                            self.reveal();
                        }
                    }
                }
            }
            return;
        }

        let release = self.backend.last_release();
        let p = if !d.pad_drag && release.0 > d.release_seq && !self.backend.primary_button_down() {
            release.1
        } else {
            self.backend.cursor_pos()
        };
        let prev_point = d.point;
        let point_moved = p != d.point;
        d.point = p;
        // #206: a stationary drag held for animation.hold_preview_ms opens the live shadow preview.
        let held_still = (p.0 - d.hold_anchor.0).abs() <= 6 && (p.1 - d.hold_anchor.1).abs() <= 6;
        if !held_still {
            d.hold_anchor = p;
            d.hold_since = Some(now);
            if d.hold_preview {
                d.hold_preview = false;
                self.action = "drag_reflow";
                self.instant = true;
                self.dirty = true;
            }
        } else if d.hold_since.is_none() {
            d.hold_since = Some(now);
        }
        if d.moved
            && !d.resizing
            && !d.hold_preview
            && hot.hold_preview_ms > 0
            && d.hold_since.is_some_and(|t| {
                now.duration_since(t) >= Duration::from_millis(hot.hold_preview_ms)
            })
        {
            d.hold_preview = true;
            self.action = "drag_reflow";
            self.instant = true;
            self.dirty = true;
        }

        // #111: four-finger pad drags stay bound to their starting monitor (only fling transfers).
        // Mouse drags resolve the monitor currently under the cursor; disconnected gaps yield None.
        let k = if d.pad_drag && !self.flung {
            d.key.clone()
        } else {
            // Another monitor is a drop target only inside its work area: its taskbar strip is not a place to
            // tile into, so a release there puts the window back in its slot (2026-12-09 note #7).
            let home_name = d.key.1.clone();
            let Some((monitor, _, _)) = self.displays.iter().find(|(name, work, r)| {
                let area = if *name == home_name { r } else { work };
                p.0 >= area.x && p.0 < area.x + area.w && p.1 >= area.y && p.1 < area.y + area.h
            }) else {
                d.target = None;
                d.entry_edge = None;
                d.target_rect = None;
                d.dwell_since = None;
                d.phase = DragPhase::None;
                d.mode = planor::Drag::None;
                d.destination = None;
                d.edge_scroll_at = None;
                d.edge_scroll_frac = 0.0;
                d.edge_scroll_dir = 0;
                d.edge_scroll_since = None;
                d.edge_scroll_vel = 0.0;
                self.dirty = true;
                return;
            };
            (d.key.0, monitor.clone())
        };
        if d.destination.as_ref() != Some(&k) {
            // #116: crossed onto another monitor -> immediately stop scrolling the old monitor and
            // reset neighbour target/dwell state for the new monitor's strip.
            d.destination = Some(k.clone());
            d.edge_scroll_at = None;
            d.edge_scroll_frac = 0.0;
            d.edge_scroll_dir = 0;
            d.edge_scroll_since = None;
            d.edge_scroll_vel = 0.0;
            d.target = None;
            d.entry_edge = None;
            d.target_rect = None;
            d.dwell_since = None;
            d.phase = DragPhase::None;
            d.mode = planor::Drag::None;
            d.pad_perp_accum = 0.0;
            self.dirty = true;
        }

        // #116: configurable percentage drag edge-scroll on the active monitor (both mouse and pad).
        let mut edge_scrolled = false;
        // The edge zone wins over a preview or stack-exit phase (dragging toward an edge usually pauses over a
        // neighbour first); only a committed group (modifier latched) holds the strip still.
        let block_edge_scroll = d.pad_drag && matches!(d.phase, DragPhase::MiddleGroup { .. });
        if allow_edge_scroll && !block_edge_scroll && hot.drag_edge_scroll_percent > 0 {
            if let Some(s) = self.strips.get_mut(&k) {
                let horizontal = s.area.horizontal();
                let (pos, lo, hi) = if horizontal {
                    (p.0, s.area.x, s.area.x + s.area.w)
                } else {
                    (p.1, s.area.y, s.area.y + s.area.h)
                };
                let mut dir =
                    planor::edge_scroll_direction(pos, lo, hi, hot.drag_edge_scroll_percent);
                // Reversing (moving back toward the centre while still inside the zone) stops the scroll promptly.
                let prev_pos = if horizontal {
                    prev_point.0
                } else {
                    prev_point.1
                };
                if dir != 0 && point_moved && (pos - prev_pos) * dir < 0 {
                    dir = 0;
                }
                if dir != 0 {
                    if dir != d.edge_scroll_dir {
                        d.edge_scroll_dir = dir;
                        d.edge_scroll_frac = 0.0;
                        d.edge_scroll_at = None;
                        d.edge_scroll_since = Some(now);
                    }
                    let held_s = d
                        .edge_scroll_since
                        .get_or_insert(now)
                        .elapsed()
                        .as_secs_f64();
                    let zone = planor::edge_scroll_zone_px(hi - lo, hot.drag_edge_scroll_percent)
                        .max(1) as f64;
                    let depth = if dir < 0 {
                        (lo as f64 + zone - pos as f64) / zone
                    } else {
                        (pos as f64 - (hi as f64 - zone)) / zone
                    };
                    let speed = edge_scroll_speed(depth, held_s);
                    let hz = self.max_refresh_hz.clamp(30.0, 240.0);
                    let elapsed_s = d
                        .edge_scroll_at
                        .map(|t| t.elapsed().as_secs_f64())
                        .unwrap_or(1.0 / hz);
                    // Smoothed velocity (review of owner note "way smoother, nearly there"): the target speed
                    // follows the pointer depth, but the actual speed only approaches it exponentially, so a
                    // sudden change in depth never jumps the strip from 1300 to 280 px/s.
                    let target = speed * dir as f64;
                    if d.edge_scroll_vel == 0.0 || d.edge_scroll_vel.signum() != target.signum() {
                        // Start (or reverse) at the target: the hold-time ramp already eases the start in.
                        d.edge_scroll_vel = target;
                    }
                    let blend = 1.0 - (-elapsed_s / 0.09).exp();
                    d.edge_scroll_vel += (target - d.edge_scroll_vel) * blend;
                    let speed = d.edge_scroll_vel.abs();
                    if let Some((px, rem)) =
                        edge_scroll_step_at(elapsed_s, hz, dir, d.edge_scroll_frac, speed)
                    {
                        d.edge_scroll_at = Some(now);
                        d.edge_scroll_frac = rem;
                        if px != 0 {
                            let before = s.offset;
                            s.scroll(px);
                            if s.offset != before {
                                edge_scrolled = true;
                                if self.diag.enabled || crate::obs::active() {
                                    diag::trace(format!(
                                        "EDGE step px={px} dt_ms={:.1} speed={speed:.0} offset={}",
                                        elapsed_s * 1000.0,
                                        s.offset
                                    ));
                                }
                                // Placed at once: restarting a 70 ms ease on every ~11 ms step lagged the strip behind the
                                // pointer and pulsed (owner notes 21:01, 21:28).
                                self.instant = true;
                                self.dirty = true;
                            }
                        }
                    }
                } else {
                    d.edge_scroll_at = None;
                    d.edge_scroll_frac = 0.0;
                    d.edge_scroll_dir = 0;
                    d.edge_scroll_since = None;
                    d.edge_scroll_vel = 0.0;
                }
            }
        } else {
            d.edge_scroll_at = None;
            d.edge_scroll_frac = 0.0;
            d.edge_scroll_dir = 0;
            d.edge_scroll_since = None;
            d.edge_scroll_vel = 0.0;
        }
        if edge_scrolled {
            // Strip moved underneath the pointer: never spuriously complete dwell/grouping while scrolling.
            d.target_rect = None;
            d.entry_edge = None;
            d.dwell_anchor = p;
            d.dwell_since = Some(now);
        }

        let group_mode = self.group_mode;
        let peek = hot.stack_peek_px.unwrap_or(DEFAULT_STACK_PEEK);
        let home = self.strips.get(&d.key);
        let own_col = home.and_then(|s| s.locate(d.id)).map(|(i, _)| i);
        let grouped = home
            .zip(own_col)
            .is_some_and(|(s, i)| s.columns[i].members.len() > 1);

        // #115: quarter-span directional stack exit along the stack axis (left/right in landscape, up/down in portrait).
        let stack_exit_dir = if grouped
            && group_mode
            && k == d.key
            && let (Some(s), Some(ci)) = (self.strips.get(&k), own_col)
        {
            let horizontal = s.area.horizontal();
            let (delta_along, delta_cross) = if horizontal {
                (p.0 - d.start_point.0, p.1 - d.start_point.1)
            } else {
                (p.1 - d.start_point.1, p.0 - d.start_point.0)
            };
            // Group mode only: pulling the held window a quarter of its own extent along the strip axis (width on a
            // landscape strip, height on a portrait one) detaches it toward that side.
            let relevant_span = (if horizontal {
                d.original.w
            } else {
                d.original.h
            })
            .max(1);
            let in_own_col = contains(group_column_rect(s, d.id, peek), p);
            // Along the stack's own axis (down/up in a landscape strip, right/left in a portrait one): pulling
            // the held window a quarter of the column depth out of its deck also leaves the group.
            let depth = if horizontal { s.area.h } else { s.area.w };
            let over_sibling = s.columns[ci].members.iter().any(|m| {
                *m != d.id
                    && s.rects(peek)
                        .iter()
                        .find(|(id, _)| id == m)
                        .and_then(|(_, r)| clip(*r, s.area))
                        .is_some_and(|v| contains(v, p))
            });
            planor::classify_stack_exit(delta_along, delta_cross, relevant_span, in_own_col)
                .or_else(|| {
                    if over_sibling {
                        None
                    } else {
                        planor::classify_stack_exit(delta_cross, delta_along, depth.max(1), true)
                    }
                })
        } else {
            None
        };

        // Hit-test visible tiles on destination strip `k`. While the pointer stays inside the frozen
        // rect of the current target, that rect is used (review #2).
        let frozen = d.target_rect.filter(|(tid, v)| {
            contains(*v, p)
                && *tid != d.id
                && self
                    .strips
                    .get(&k)
                    .is_some_and(|s| s.locate(*tid).is_some())
        });
        let hit_strip: Option<&Strip> = self.strips.get(&k);
        let hit = hit_strip.and_then(|s| {
            let horizontal = s.area.horizontal();
            let found = match frozen {
                Some(fr) => Some(fr),
                None => s
                    .rects(peek)
                    .into_iter()
                    .filter(|(id, _)| *id != d.id)
                    .filter_map(|(id, r)| clip(r, s.area).map(|v| (id, v)))
                    .find(|(_, v)| contains(*v, p)),
            };
            found.map(|(tid, v)| {
                let t_col = s.locate(tid).map(|(c, _)| c);
                let sibling = k == d.key && t_col == own_col;
                let (lo, span, cur_along, prev_along) = if horizontal {
                    (v.x, v.w.max(1), p.0, prev_point.0)
                } else {
                    (v.y, v.h.max(1), p.1, prev_point.1)
                };
                (tid, sibling, t_col, lo, span, cur_along, prev_along, v)
            })
        });
        d.target_rect = hit.map(|h| (h.0, h.7));

        // A target/phase change under a held pointer (e.g. the strip scrolled or the group slot
        // moved) invalidates the preview layout until the pointer rests again.
        let prev_phase = d.phase;
        let prev_target = d.target;
        let prev_mode = d.mode;

        let (new_target, new_phase, new_mode) = match hit {
            Some((tid, true, _, _, _, _, _, _)) if stack_exit_dir.is_none() => {
                // Reordering siblings within the window's own group column.
                d.entry_edge = None;
                d.target_rect = None;
                d.dwell_since = None;
                d.pad_perp_accum = 0.0;
                (
                    Some(tid),
                    DragPhase::SiblingSwap { target: tid },
                    planor::Drag::Swap,
                )
            }
            Some((tid, false, t_col, lo, span, cur_along, prev_along, _)) => {
                let edge = if prev_target == Some(tid)
                    && let Some(e) = d.entry_edge
                {
                    e
                } else {
                    let origin_col_on_k = if k == d.key { own_col } else { None };
                    let mut inferred = planor::infer_entry_edge(
                        Some(prev_along),
                        lo,
                        span,
                        origin_col_on_k,
                        t_col,
                        cur_along,
                    );
                    // Arriving from another monitor: the side is where that monitor sits relative to this one along
                    // the strip axis; when it is level with it (stacked), the pointer's travel direction decides.
                    if k != d.key
                        && let (Some(home_s), Some(dest_s)) =
                            (self.strips.get(&d.key), self.strips.get(&k))
                    {
                        let h = dest_s.area.horizontal();
                        let centre = |r: Rect| if h { r.x + r.w / 2 } else { r.y + r.h / 2 };
                        let by_monitor = centre(home_s.area) - centre(dest_s.area);
                        let travel = if h {
                            p.0 - prev_point.0
                        } else {
                            p.1 - prev_point.1
                        };
                        let toward = if by_monitor.abs() > 8 {
                            -by_monitor
                        } else {
                            travel
                        };
                        if toward != 0 {
                            inferred = if toward > 0 {
                                planor::EntryEdge::Leading
                            } else {
                                planor::EntryEdge::Trailing
                            };
                        }
                    }
                    d.entry_edge = Some(inferred);
                    d.dwell_anchor = p;
                    d.dwell_since = None;
                    d.pad_perp_accum = 0.0;
                    inferred
                };
                let was_zone = match prev_phase {
                    DragPhase::MiddleGroup { target, .. } if target == tid => Some(true),
                    DragPhase::PastThreeQuarters { target, .. } if target == tid => {
                        Some(!group_mode)
                    }
                    _ => None,
                };
                let (_progress, band) =
                    planor::classify_neighbour_entry_sticky(cur_along, lo, span, edge, was_zone);
                match band {
                    planor::NeighbourBand::BeforeQuarter => {
                        d.dwell_since = None;
                        d.pad_perp_accum = 0.0;
                        if let Some(trailing) = stack_exit_dir {
                            (None, DragPhase::StackExit { trailing }, planor::Drag::None)
                        } else {
                            (
                                Some(tid),
                                DragPhase::BeforeQuarter { target: tid },
                                planor::Drag::None,
                            )
                        }
                    }
                    planor::NeighbourBand::Middle { after } if !group_mode => {
                        // Groups are locked: outside group mode the drop zone is a plain retile beside the target.
                        d.dwell_since = None;
                        d.pad_perp_accum = 0.0;
                        (
                            Some(tid),
                            DragPhase::PastThreeQuarters { target: tid, after },
                            if after {
                                planor::Drag::After
                            } else {
                                planor::Drag::Before
                            },
                        )
                    }
                    planor::NeighbourBand::Middle { .. } => {
                        let prev_dir = match prev_phase {
                            DragPhase::MiddleGroup { target, direction } if target == tid => {
                                direction
                            }
                            _ => 0,
                        };
                        d.dwell_since = None;
                        if let Some(trailing) = stack_exit_dir {
                            // Pulling a member out of its group exits it first: the exit threshold wins over the zone.
                            d.pad_perp_accum = 0.0;
                            (None, DragPhase::StackExit { trailing }, planor::Drag::None)
                        } else {
                            // The first half of the target, on the side the window comes from, is the drop zone: it pairs.
                            (
                                Some(tid),
                                DragPhase::MiddleGroup {
                                    target: tid,
                                    direction: prev_dir,
                                },
                                planor::Drag::Stack,
                            )
                        }
                    }
                    planor::NeighbourBand::PastThreeQuarters { after } => {
                        d.dwell_since = None;
                        d.pad_perp_accum = 0.0;
                        let tile_mode = if after {
                            planor::Drag::After
                        } else {
                            planor::Drag::Before
                        };
                        (
                            Some(tid),
                            DragPhase::PastThreeQuarters { target: tid, after },
                            tile_mode,
                        )
                    }
                }
            }
            _ => {
                d.entry_edge = None;
                d.target_rect = None;
                d.dwell_since = None;
                d.pad_perp_accum = 0.0;
                if let Some(trailing) = stack_exit_dir {
                    (None, DragPhase::StackExit { trailing }, planor::Drag::None)
                } else {
                    (None, DragPhase::None, planor::Drag::None)
                }
            }
        };

        let keep_slot = matches!(
            (prev_phase, new_phase),
            (DragPhase::MiddleGroup { target: a, .. }, DragPhase::MiddleGroup { target: b, .. }) if a == b
        );
        if !keep_slot {
            d.group_slot = None;
        }
        // 250 ms resting on the strip opens the gap; leaving the strip (or changing target) closes it and normal
        // tiling carries on. Moving more than a few pixels restarts the wait until the gap is open.
        if keep_slot {
            if !d.strip_open {
                let still =
                    (p.0 - d.dwell_anchor.0).abs() <= 6 && (p.1 - d.dwell_anchor.1).abs() <= 6;
                if !still || d.zone_since.is_none() {
                    d.dwell_anchor = p;
                    d.zone_since = Some(now);
                } else if d
                    .zone_since
                    .is_some_and(|z| now.duration_since(z) >= Duration::from_millis(250))
                {
                    d.strip_open = true;
                    d.zone_since = None;
                    self.action = "drag_reflow";
                    self.instant = false;
                    self.dirty = true;
                }
            }
        } else {
            d.strip_open = false;
            d.zone_since = if matches!(new_phase, DragPhase::MiddleGroup { .. }) {
                d.dwell_anchor = p;
                Some(now)
            } else {
                None
            };
        }
        // Mouse: moving along the group axis (up / down on a landscape strip) rolls the drop slot through the members,
        // like the pad swipe does.
        if !d.pad_drag
            && keep_slot
            && let DragPhase::MiddleGroup { target, .. } = new_phase
            && let Some(st) = self.strips.get(&d.key)
        {
            let delta = if st.area.horizontal() {
                p.1 - prev_point.1
            } else {
                p.0 - prev_point.0
            } as f64;
            d.pad_perp_accum += delta;
            if d.pad_perp_accum.abs() >= 24.0 {
                let step: i64 = if d.pad_perp_accum < 0.0 { -1 } else { 1 };
                d.pad_perp_accum = 0.0;
                let held = d.id;
                let members: Vec<isize> = st
                    .locate(target)
                    .map(|(c, _)| st.columns[c].members.clone())
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|m| *m != held)
                    .collect();
                let direction = match d.phase {
                    DragPhase::MiddleGroup { direction, .. } => direction,
                    _ => 0,
                };
                let cur = d.group_slot_in(&members, target, direction) as i64;
                let n = cur + step;
                if n >= 0 && n as usize <= members.len() {
                    d.group_slot = Some(n as usize);
                    self.action = "drag_reflow";
                    self.instant = false;
                    self.dirty = true;
                }
            }
        } else if !d.pad_drag && !keep_slot {
            d.pad_perp_accum = 0.0;
        }
        d.target = new_target;
        d.phase = new_phase;
        d.mode = new_mode;

        if (d.pad_drag && matches!(new_phase, DragPhase::MiddleGroup { .. }))
            || matches!(new_phase, DragPhase::StackExit { .. })
        {
            d.edge_scroll_at = None;
            d.edge_scroll_frac = 0.0;
            d.edge_scroll_dir = 0;
            d.edge_scroll_since = None;
            d.edge_scroll_vel = 0.0;
        }

        let is_preview_or_group = |ph: DragPhase| matches!(ph, DragPhase::MiddleGroup { .. });
        let has_cue = |ph: DragPhase| {
            matches!(
                ph,
                DragPhase::MiddleGroup { .. } | DragPhase::StackExit { .. }
            )
        };

        if new_phase != prev_phase {
            if let Some(d) = self.drag.as_mut()
                && d.hold_preview
            {
                d.hold_preview = false;
                d.hold_since = Some(now);
                self.action = "drag_reflow";
                self.instant = true;
                self.dirty = true;
            }
            if self.diag.enabled || crate::obs::active() {
                diag::trace(format!(
                    "DRAG phase {prev_phase:?} -> {new_phase:?} at {p:?}"
                ));
            }
            if is_preview_or_group(new_phase) || is_preview_or_group(prev_phase) {
                // Immediate smooth animation for preview shift or stack entry (#113, #114).
                self.action = "drag_reflow";
                self.instant = false;
            }
            self.dirty = true;
        } else if new_target != prev_target
            || new_mode != prev_mode
            || (point_moved && has_cue(new_phase))
        {
            // Keep overlay cue tracking the held window (overlay_only avoids OS placements).
            self.dirty = true;
        }
    }
    fn drag_end(&mut self, id: isize) {
        let flung = std::mem::take(&mut self.flung);
        if self.drag.as_ref().is_some_and(|d| d.id != id) {
            self.drag = None;
            self.force_place = true;
            self.dirty = true;
            return;
        }
        if !flung {
            let was_instant = self.instant;
            self.drag_update_inner(false, false);
            self.instant = was_instant;
        }
        let Some(mut d) = self.drag.take() else {
            return;
        };
        self.drop_lift();
        // Released outside every zone (or after a plain retile): group mode ends, and with it the pill. A release in a
        // zone joins the group and a pull past a quarter detaches; both close it further down.
        if self.group_mode
            && !matches!(
                d.phase,
                DragPhase::MiddleGroup { .. } | DragPhase::StackExit { .. }
            )
        {
            self.set_group_mode(false);
        }
        self.force_place = true;
        if let Some(rec) = self.gesture_rec.as_mut() {
            rec.push(serde_json::json!({
                "kind": "drop",
                "window": d.id,
                "mode": format!("{:?}", if flung { planor::Drag::None } else { d.mode }),
                "phase": format!("{:?}", if flung { DragPhase::None } else { d.phase }),
                "target": if flung { None } else { d.target },
                "flung": flung,
                "to_other_monitor": d.destination.as_ref().is_some_and(|k| k != &d.key),
            }));
        }
        self.dirty = true;
        if flung {
            d.target = None;
            d.phase = DragPhase::None;
            d.mode = planor::Drag::None;
        }
        if id != d.id
            || self.blocked()
            || self.owning(id) != Some(d.key.clone())
            || self.backend.current_desktop() != Some(d.key.0)
        {
            return;
        }
        let Some(r) = (if flung {
            Some(d.original)
        } else {
            self.backend.frame(id)
        }) else {
            return;
        };
        let s = self.strips.get_mut(&d.key).unwrap();
        if r == d.original && !flung && !d.pad_drag {
            return;
        }
        let home = self.displays.iter().find(|m| m.0 == d.key.1).map(|m| m.2);
        let on_home = home.is_some_and(|b| {
            let w = (r.x + r.w).min(b.x + b.w) - r.x.max(b.x);
            let h = (r.y + r.h).min(b.y + b.h) - r.y.max(b.y);
            w > 0 && h > 0 && (w as i64 * h as i64) * 2 >= r.w as i64 * r.h as i64
        });
        let horizontal = s.area.horizontal();
        let outer_ignored = self
            .displays
            .iter()
            .find(|m| m.0 == d.key.1)
            .is_some_and(|m| outer_boundary_resize_ignored(d.original, r, m.1, horizontal));
        let resized = !flung
            && !d.pad_drag
            && !outer_ignored
            && (d.resizing || (!d.moved && on_home && is_edge_resize(d.original, r)));
        if resized {
            let horizontal = s.area.horizontal();
            let leading = if horizontal {
                r.x != d.original.x
            } else {
                r.y != d.original.y
            };
            s.resize(
                s.locate(id).unwrap().0,
                if horizontal { r.w } else { r.h },
                leading,
            );
            self.action = "resize";
            self.reveal();
            return;
        }
        let Some(dest) = d.destination.clone() else {
            return;
        };
        if self.displays != self.backend.monitors() {
            self.deadline = Some(Instant::now() + Duration::from_millis(1500));
            return;
        }
        let Some((_, area, _)) = self.displays.iter().find(|m| m.0 == dest.1).cloned() else {
            return;
        };
        if let Some(target) = d.target
            && (!self.backend.is_window(target) || self.owning(target) != Some(dest.clone()))
        {
            return;
        }
        // #113: releasing before crossing 1/4 of a neighbour on the starting monitor returns the held
        // window to its origin. Onto another monitor (mouse only) it tiles beside the neighbour instead.
        if !flung && dest == d.key && matches!(d.phase, DragPhase::BeforeQuarter { .. }) {
            self.action = "drag_reflow";
            self.instant = false;
            self.reveal();
            return;
        }
        // #115: quarter-span directional stack exit commits ungroup toward the pulled direction.
        if !flung
            && dest == d.key
            && let DragPhase::StackExit { trailing: _ } = d.phase
        {
            // The new window goes on the side of the group closest to the mouse.
            let pointer = self.backend.cursor_pos();
            let trailing = {
                let s = self.strips.get(&dest).unwrap();
                let col =
                    group_column_rect(s, id, self.hot.stack_peek_px.unwrap_or(DEFAULT_STACK_PEEK));
                if s.area.horizontal() {
                    pointer.0 >= col.x + col.w / 2
                } else {
                    pointer.1 >= col.y + col.h / 2
                }
            };
            let s = self.strips.get_mut(&dest).unwrap();
            s.ungroup_to_side(id, trailing);
            self.group_mode = false;
            self.badge_on = None;
            self.backend.set_group_badge(None);
            self.active = dest.1.clone();
            s.select(id);
            self.action = "drag_reflow";
            self.instant = false;
            self.reveal();
            return;
        }
        // Intra-group sibling reorder.
        if !flung
            && dest == d.key
            && let DragPhase::SiblingSwap { target } = d.phase
        {
            self.strips.get_mut(&dest).unwrap().swap(id, target);
            self.active = dest.1.clone();
            self.strips.get_mut(&dest).unwrap().select(id);
            self.action = "drag_reflow";
            self.instant = false;
            self.reveal();
            return;
        }
        // Cross-monitor transfer (mouse drag or qualifying four-finger fling). Outside group mode a group is one
        // window: every member travels with it and is regrouped in the same order on the other monitor.
        let mut carried: Vec<isize> = Vec::new();
        if dest != d.key {
            let home = self.strips.get(&d.key).unwrap();
            if !self.group_mode
                && let Some((c, _)) = home.locate(id)
                && home.columns[c].members.len() > 1
            {
                carried = home.columns[c].members.clone();
            }
            let all: Vec<isize> = if carried.is_empty() {
                vec![id]
            } else {
                carried.clone()
            };
            let mut mins = Vec::new();
            for &m in &all {
                let (min_w, min_h) = self.backend.minimum_size(m);
                let own = if m == id {
                    d.original
                } else {
                    self.backend.frame(m).unwrap_or(d.original)
                };
                if min_w > area.w || min_h > area.h || !self.transfer_dialogs(m, own, area) {
                    return;
                }
                mins.push(if area.horizontal() { min_w } else { min_h });
            }
            for &m in &all {
                self.strips.get_mut(&d.key).unwrap().remove(m);
            }
            self.strips.get_mut(&d.key).unwrap().fill();
            let s = self
                .strips
                .entry(dest.clone())
                .or_insert_with(|| Strip::new(area));
            s.insert(id, mins[all.iter().position(|m| *m == id).unwrap_or(0)]);
            for &m in all.iter().filter(|m| **m != id) {
                s.group(m, id);
            }
            if all.len() > 1 {
                // Restore the member order the group had at home.
                if let Some((c, _)) = s.locate(id) {
                    s.columns[c].members = all.clone();
                    s.columns[c].active = all.iter().position(|m| *m == id).unwrap_or(0);
                }
            }
            self.instant = true;
            for &m in &all {
                self.mark_cover(m);
            }
        }
        self.active = dest.1.clone();
        let s = self.strips.get_mut(&dest).unwrap();
        match d.phase {
            DragPhase::BeforeQuarter { target } if dest != d.key => {
                // Arriving from another monitor there is no origin slot to return to: tile beside the
                // neighbour on the side the pointer entered from.
                let trailing = d.entry_edge == Some(planor::EntryEdge::Trailing);
                if carried.len() > 1 {
                    s.reorder_column(id, target, trailing);
                } else {
                    s.reorder(id, target, trailing);
                }
            }
            DragPhase::MiddleGroup { target, direction } => {
                // The insertion slot among the group's other members (see `group_slot_in`).
                let others: Vec<isize> = s
                    .locate(target)
                    .map(|(c, _)| {
                        s.columns[c]
                            .members
                            .iter()
                            .copied()
                            .filter(|m| *m != id)
                            .collect()
                    })
                    .unwrap_or_default();
                let slot = d.group_slot_in(&others, target, direction);
                s.group_insert(id, target, slot);
                self.group_mode = false;
                self.badge_on = None;
                self.backend.set_group_badge(None);
            }
            DragPhase::PastThreeQuarters { target, after } => {
                if s.locate(id)
                    .is_some_and(|(c, _)| s.columns[c].members.len() > 1)
                {
                    s.reorder_column(id, target, after);
                } else {
                    s.reorder(id, target, after);
                }
            }
            _ => (),
        }
        s.select(id);
        self.action = "drag_reflow";
        if dest == d.key {
            self.instant = false;
        }
        self.reveal()
    }
    fn transfer_dialogs(&mut self, id: isize, owner: Rect, area: Rect) -> bool {
        let mut moves = vec![];
        for dlg in self.backend.windows() {
            // A hidden owned dialog carries no usable placement (GetWindowPlacement reports SW_HIDE): capturing it
            // would let a later restore act on a window the app hid.
            if self.backend.owner(dlg) == id && self.backend.is_visible(dlg) {
                let Some(r) = self.backend.frame(dlg) else {
                    return false;
                };
                if r.w > area.w || r.h > area.h {
                    return false;
                }
                match self.journal.capture(dlg, &self.backend) {
                    Ok(CaptureOutcome::Captured) => {}
                    Ok(CaptureOutcome::Pending) => return false,
                    Err(e) => {
                        crate::db::record_error(
                            "db_error",
                            "daemon::journal::capture",
                            None,
                            Some(dlg),
                            None,
                            format!("journal capture for owned dialog failed; not moved: {e}"),
                        );
                        return false;
                    }
                }
                moves.push((
                    dlg,
                    Rect {
                        x: (area.x + r.x - owner.x).clamp(area.x, area.x + area.w - r.w),
                        y: (area.y + r.y - owner.y).clamp(area.y, area.y + area.h - r.h),
                        ..r
                    },
                ))
            }
        }
        if moves.is_empty() {
            return true;
        }
        match self.backend.place_async(&moves) {
            Ok(()) => true,
            Err(e) => {
                crate::win32::record_place_error(
                    moves.first().map(|m| m.0),
                    e.as_ref(),
                    "moving owned dialogs with their window failed",
                );
                false
            }
        }
    }
    /// Toggle a tile's maximize: the strip column fills the monitor (neighbours pushed off the edges) and back,
    /// animated by Planor. Used when Windows maximized the window itself (after restoring it) and when the input hooks
    /// pre-empted a user maximize trigger (N-039).
    fn toggle_zoom_with_animation(&mut self, id: isize) {
        let Some(key) = self.owning(id) else { return };
        let entering;
        {
            let Some(s) = self.strips.get_mut(&key) else {
                return;
            };
            s.select(id);
            let len_before = s.locate(id).map(|(c, _)| s.columns[c].length).unwrap_or(0);
            let offset_before = s.offset;
            s.maximize();
            let len_after = s.locate(id).map(|(c, _)| s.columns[c].length).unwrap_or(0);
            entering = len_after > len_before;
            if entering {
                self.zoomed.insert(id);
                self.zoom_offset.insert(id, offset_before);
            } else {
                self.zoomed.remove(&id);
                if let Some(o) = self.zoom_offset.remove(&id) {
                    s.offset = o;
                    s.scroll(0);
                }
            }
        }
        // The title-bar button resizes the window until the strip is filled (and back): animate the column
        // growing, with the neighbours pushed off the edges, instead of snapping.
        let effect = if entering {
            planor::anim::Effect::FullscreenEnter
        } else {
            planor::anim::Effect::FullscreenExit
        };
        self.action = "fullscreen";
        if self.anim_wanted(effect, id) {
            self.suppress_native_animation(effect, id);
            self.anim.request(planor::anim::Request {
                id,
                effect,
                origin: None,
            });
        } else {
            // The switch is off (or reduced motion / per-app opt-out): place the column at once, as the
            // observed full-screen switch does, instead of letting a stale action animate it live.
            self.instant = true;
        }
        self.reveal();
    }
    fn window_state(&mut self, id: isize) {
        if self.drag.is_some() {
            return;
        }
        let Some(key) = self.owning(id) else { return };
        let Some((_, _, bounds)) = self.displays.iter().find(|m| m.0 == key.1) else {
            return;
        };
        if self.backend.is_zoomed(id) {
            self.backend.restore_window(id);
            self.toggle_zoom_with_animation(id);
            return;
        }
        let s = self.strips.get_mut(&key).unwrap();
        let Some(r) = self.backend.frame(id) else {
            return;
        };
        let full = r == *bounds && !self.backend.has_caption(id);
        let existing = s.fullscreen_id() == Some(id);
        if full != existing && (full || self.backend.has_caption(id)) {
            s.select(id);
            if full {
                // Maximize the window's column first, then fullscreen it; leaving fullscreen undoes the maximize.
                let wide = s
                    .locate(id)
                    .is_some_and(|(c, _)| s.columns[c].length >= s.area.length());
                if !wide {
                    s.maximize();
                    self.fs_maximized.insert(id);
                }
            }
            s.fullscreen(full, *bounds);
            if full {
                // Fullscreen sits above everything, topmost.
                self.backend.set_topmost(id, true);
                self.fs_topmost.insert(id);
            } else {
                self.backend.set_topmost(id, false);
                self.fs_topmost.remove(&id);
                if self.fs_maximized.remove(&id) {
                    s.select(id);
                    s.maximize();
                }
            }
            // The app resizes itself to full screen at the same moment; animating the strip as well
            // made the two fight and the transition lag. With the replacement on, Planor animates a snapshot of
            // the window instead and the real window waits until it ends (nothing to fight over).
            let effect = if full {
                planor::anim::Effect::FullscreenEnter
            } else {
                planor::anim::Effect::FullscreenExit
            };
            if self.anim_wanted(effect, id) {
                self.suppress_native_animation(effect, id);
                self.anim.request(planor::anim::Request {
                    id,
                    effect,
                    origin: None,
                });
                self.action = "fullscreen";
            } else {
                self.instant = true;
            }
            self.reveal();
            return;
        }
        self.hold_newborn(id, r)
    }
    pub(crate) fn event(&mut self, e: Event) {
        self.observe_button();
        match e {
            Event::Peek(id) if !self.blocked() => {
                self.action = "scroll";
                self.select(id);
                self.reveal();
                self.activate_window(id)
            }
            // A user maximize trigger the hooks intercepted (maximize button, title-bar double-click, Win+Up) on a
            // managed tile: animate it here instead of letting Windows maximize the window natively (N-039).
            Event::Maximize(id) if !self.blocked() => {
                if self.drag.is_none() && self.owning(id).is_some() {
                    self.select(id);
                    self.activate_window(id);
                    self.toggle_zoom_with_animation(id);
                }
            }
            Event::Rejected(seq, entries) if seq == self.seq && !self.blocked() => {
                let mut grown = false;
                for (id, r) in entries {
                    if let Some(k) = self.owning(id)
                        && self.placed.get(&id).is_some_and(|(n, _)| *n == seq)
                    {
                        // A window still maximized (e.g. maximized during a drag, when `window_state` is skipped)
                        // ignores the tile size and reports its maximized frame: give it back its normal state
                        // instead of growing the column to that frame (2026-12-09 notes #7-#9, #13).
                        if self.backend.is_zoomed(id) {
                            self.backend.restore_window(id);
                            self.force_place = true;
                            self.dirty = true;
                            continue;
                        }
                        let s = self.strips.get_mut(&k).unwrap();
                        let i = s.locate(id).unwrap().0;
                        // The most a window can be is its work area (maximized size): a wider frame is a stale or
                        // maximized one, and a column past the area is clipped, parked and re-placed every frame
                        // (2026-12-09 notes #2-#6: 1932 / 1937 px on a 1920 px area).
                        let length =
                            if s.area.horizontal() { r.w } else { r.h }.min(s.area.length());
                        if length > s.columns[i].length {
                            s.resize(i, length, false);
                            // The renderer verified this refusal against the app's real minimum:
                            // remember it so wheel/border resizes cannot shrink the column below it
                            // again (Win+W 2026-12-16 #4: a Firefox column with a 1 px cached
                            // minimum was wheel-shrunk past 627 px three times and stayed glitched).
                            if length < s.area.length() {
                                s.raise_minimum(i, length);
                            }
                            self.fit_axis.remove(&id);
                            self.force_place = true;
                            self.dirty = true;
                            grown = true;
                        } else if length < s.columns[i].length {
                            // The app stably accepted only a smaller frame (aspect-ratio lock or a
                            // maximum size, e.g. the Android emulator phone window): give the freed
                            // strip length to the neighbour instead of leaving an empty tile. A
                            // single column simply becomes as long as the window really is. Space its
                            // visible owned tool palettes stick out past the frame is reserved in the
                            // column so a neighbour never covers them; the tile rect itself stays the
                            // app's real frame.
                            let extra = self.backend.owned_extent(id, r);
                            let axis_extra = if s.area.horizontal() {
                                extra.0
                            } else {
                                extra.1
                            };
                            let column = (length + axis_extra.max(0)).min(s.area.length());
                            let before = s.columns[i].length;
                            s.adopt_length(i, column);
                            self.fit_axis.insert(id, length);
                            if self.diag.enabled || crate::obs::active() {
                                diag::trace(format!(
                                    "ADOPT {id} column {before} -> {column} (app kept its real frame {length}, palette reserve {axis_extra})"
                                ));
                            }
                            self.force_place = true;
                            self.dirty = true;
                        }
                        // Cross axis (height on a landscape strip, width on a portrait one): an app that
                        // stably accepts a smaller cross extent (the Android emulator's phone window on a
                        // portrait monitor) gets its tile clamped to the real frame.
                        let horizontal = s.area.horizontal();
                        let cross_area = if horizontal { s.area.h } else { s.area.w };
                        let cross_got = if horizontal { r.h } else { r.w };
                        if cross_got >= 1 && cross_got + 1 < cross_area {
                            self.fit_cross.insert(id, cross_got);
                            self.force_place = true;
                            self.dirty = true;
                        } else {
                            self.fit_cross.remove(&id);
                        }
                    }
                }
                // A column that grew while it was the focused one must slide back fully on screen, otherwise
                // it ends up clipped and parked as a thumbnail nobody can click.
                if grown {
                    self.reveal();
                }
            }
            Event::Frame(f) => {
                if self.diag.enabled || crate::obs::active() {
                    self.diag.record(f);
                    if let Some(dir) = self.backend.frames_log_dir() {
                        let _ = diag::append(
                            &dir,
                            &serde_json::to_vec(&f).unwrap_or_default(),
                            diag::FRAMES_LOG_BYTES,
                            diag::FRAMES_LOG_FILES,
                        );
                    }
                }
            }
            Event::Suspend(v) => {
                if self.diag.enabled || crate::obs::active() {
                    diag::trace(format!("CLEAR reason=suspend locked={v}"));
                }
                self.clear_scroll_state();
                let _ = self.clear();
                self.locked = v;
                if !v {
                    self.deadline = Some(Instant::now() + Duration::from_millis(1500))
                }
            }
            Event::Topology => {
                if self.diag.enabled || crate::obs::active() {
                    // #56: display change or TaskbarCreated (explorer restart): the overlay is cleared.
                    diag::trace("CLEAR reason=topology");
                }
                self.clear_scroll_state();
                self.drag = None;
                self.sync_drag_alpha();
                let _ = self.clear();
                self.deadline = Some(Instant::now() + Duration::from_millis(1500))
            }
            Event::Key(k) => {
                self.input = Some(Instant::now());
                self.input_qpc_us = Some(perf::qpc_us());
                self.keypress(&k);
                if !self.dirty {
                    self.input = None;
                    self.input_qpc_us = None;
                }
            }
            Event::Window(EVENT_OBJECT_DESTROY, id) if self.blocked() => {
                self.pending_shows.remove(&id);
                if let Some(k) = self.owning(id) {
                    self.strips.get_mut(&k).unwrap().remove(id);
                }
                self.pinned.remove(&id);
                self.orphans.remove(&id);
                self.skipped.remove(&id);
                self.capture_retry.remove(&id);
                self.covering.remove(&id);
                self.dirty = true;
            }
            Event::Window(e, id) if !self.blocked() => match e {
                EVENT_OBJECT_SHOW | EVENT_OBJECT_UNCLOAKED | EVENT_SYSTEM_MINIMIZEEND => {
                    if self.hot.spawn_on_cursor_monitor && e == EVENT_OBJECT_SHOW {
                        let (px, py) = self.backend.cursor_pos();
                        self.spawn_hint = self
                            .displays
                            .iter()
                            .find(|(_, _, r)| {
                                px >= r.x && px < r.x + r.w && py >= r.y && py < r.y + r.h
                            })
                            .map(|m| m.0.clone());
                    }
                    // An orphan (minimised because its monitor went away) restored from the taskbar is still owned by
                    // the strip of the missing monitor, so `add` ignored it and it stayed a ghost tile (N-024). Drop
                    // the stale ownership first; `homes` keeps it so it returns when its monitor does.
                    if self.orphans.contains(&id) && !self.backend.is_iconic(id) {
                        if let Some(k) = self.owning(id) {
                            self.strips.get_mut(&k).unwrap().remove(id);
                        }
                        self.orphans.remove(&id);
                    }
                    // A restore is not an open: it asks for the Restore effect (its own `minimize` switch),
                    // never the Open effect, so turning `open_close` off keeps restore animated and turning
                    // `minimize` off keeps Windows' native restore animation.
                    let effect = if e == EVENT_SYSTEM_MINIMIZEEND {
                        planor::anim::Effect::Restore
                    } else {
                        planor::anim::Effect::Open
                    };
                    self.add_effect(id, effect);
                    if self.owning(id).is_some() || self.skipped.contains(&id) {
                        self.pending_shows.remove(&id);
                    } else if !self.held_births.contains_key(&id) && self.backend.is_window(id) {
                        self.pending_shows.insert(id, (effect, Instant::now()));
                    }
                    if self.owning(id).is_none()
                        && !self.pinned.contains(&id)
                        && self.backend.overlay_occluder(id)
                    {
                        // An unmanaged flyout/occluder appeared (tray overflow, Start, a floating app): carve it
                        // immediately instead of waiting for the 200 ms hole poll, so no border crosses it.
                        self.holes_stale = true;
                    }
                    self.spawn_hint = None;
                    if e == EVENT_SYSTEM_MINIMIZEEND {
                        // A restore is never covered, animated or not: with reduced motion on (no Restore sprite) the window
                        // appears directly instead of sitting under the dark placeholder card (owner decision 2026-12-14).
                        self.covering.remove(&id);
                    }
                }
                // While a touchpad scroll or drag is in progress it owns the focus; the normal
                // "reveal the focused window" reaction would fight it (and snap the view back).
                EVENT_SYSTEM_FOREGROUND if self.pad_scrolling || self.pad.is_some() => (),
                EVENT_SYSTEM_FOREGROUND => {
                    if id != 0 {
                        self.null_fg_ticks = 0;
                        self.last_foreground = id;
                    }
                    let mut target = self.managed_foreground_id(id);
                    if id != 0 && target.is_none() && !self.skipped.contains(&id) {
                        self.add(id);
                        target = self.managed_foreground_id(id);
                    }
                    if id != 0 && target.is_none() {
                        let cls = self.backend.class_of(id);
                        if cls != "Shell_TrayWnd" && cls != "Progman" && cls != "WorkerW" {
                            self.unmanaged_fg_seen
                                .retain(|_, (t, _)| t.elapsed() < Duration::from_secs(10));
                            self.unmanaged_fg_seen
                                .entry(id)
                                .or_insert_with(|| (Instant::now(), cls));
                        }
                    } else if id != 0 {
                        self.unmanaged_fg_seen.remove(&id);
                    }
                    let was_self = match self.self_activated {
                        Some((a, at)) if at.elapsed() <= Duration::from_millis(250) => {
                            if a == id || target == Some(a) {
                                self.self_activated = None;
                                true
                            } else {
                                false
                            }
                        }
                        Some(_) => {
                            self.self_activated = None;
                            false
                        }
                        None => false,
                    };
                    let mut stale_close_fallback = false;
                    if let Some((want, at)) = self.close_handoff_fg {
                        if at.elapsed() > Duration::from_millis(250)
                            || id == want
                            || target == Some(want)
                        {
                            self.close_handoff_fg = None;
                        } else if target.is_some() {
                            // Windows transiently activated another managed window in MRU order
                            // while our post-close activate_window(want) was in flight (#77).
                            stale_close_fallback = true;
                            self.backend.activate(want);
                        }
                    }
                    if self.diag.enabled || crate::obs::active() {
                        // #56: name unmanaged foreground windows (Shell_TrayWnd = a taskbar click, Progman/WorkerW =
                        // show desktop) so a bundle shows what took focus before tiles went away.
                        let class = if target.is_none() && id != 0 {
                            format!(" class={}", self.backend.class_of(id))
                        } else {
                            String::new()
                        };
                        diag::trace(format!(
                            "FG {id} managed={} external={} pad={}{class}",
                            target.is_some(),
                            self.backend.external(id),
                            self.pad_scrolling
                        ));
                    }
                    let active_id = self
                        .key()
                        .and_then(|k| self.strips.get(&k))
                        .and_then(|s| s.active());
                    let same_as_active = target.is_some() && target == active_id;
                    let scrolling = self.settle.is_some()
                        || self.inertia.is_some()
                        || self.wheel_mode.is_some();
                    // Focus moving to or from an unmanaged window changes the border and the overlay order.
                    self.dirty = true;
                    if !was_self && !stale_close_fallback {
                        // A foreground that goes to an unmanaged window (a popup, a menu, the note box) and comes back to
                        // the held window is not a real change: dropping the hold on the way out made the return reselect
                        // that window and undo the 3-finger scroll (N-028/N-029). The hold survives such a bounce.
                        let held_return = self.scroll_hold_fg.is_some()
                            && (target.is_none() || target == self.scroll_hold_fg);
                        if !same_as_active && !held_return {
                            // A real foreground change to another window after fingers lifted (during
                            // post-scroll settle or momentum) must win instead of letting `pad_settle`
                            // revert focus back. Ignore echoes for the self-activated or already-active
                            // window so active wheel/inertia/settle scrolls are not cancelled.
                            self.clear_scroll_state();
                        }
                        if let Some(managed_id) = target
                            && !(held_return && target == self.scroll_hold_fg)
                        {
                            if active_id != Some(managed_id) {
                                // A window (or its owned dialog) focused by any route must be selected and
                                // visible: otherwise focus lands on a parked window or highlights the wrong tile.
                                self.select(managed_id);
                            }
                            if !(same_as_active && scrolling) {
                                let visible = self
                                    .owning(managed_id)
                                    .and_then(|k| self.strips.get(&k))
                                    .is_some_and(|s| s.in_view(managed_id));
                                if visible || !self.hot.reveal_on_focus {
                                    // Already on screen (or reveal_on_focus is off): only move the border.
                                    self.dirty = true
                                } else {
                                    self.action = "scroll";
                                    self.reveal()
                                }
                            }
                        }
                    }
                }
                // A window that is being closed hides itself a moment before it is destroyed; reacting to the hide
                // (not only the destroy) takes its border away and starts the neighbour sliding in at once.
                EVENT_OBJECT_HIDE
                    if self.backend.is_visible(id)
                        || self.backend.is_iconic(id)
                        || self.owning(id).is_none()
                        || self.is_parked_by_planor(id) =>
                {
                    if (self.diag.enabled || crate::obs::active()) && self.owning(id).is_some() {
                        let why = if self.backend.is_visible(id) {
                            "visible"
                        } else if self.backend.is_iconic(id) {
                            "iconic"
                        } else {
                            "parked"
                        };
                        diag::trace(format!("HIDE {id} kept reason={why}"));
                    }
                }
                EVENT_OBJECT_DESTROY | EVENT_SYSTEM_MINIMIZESTART | EVENT_OBJECT_HIDE => {
                    if self.owning(id).is_none() && !self.pinned.contains(&id) {
                        // A floating occluder hid or closed: drop its hole without waiting for the poll.
                        self.holes_stale = true;
                    }
                    if self.drag.as_ref().is_some_and(|d| d.id == id) {
                        self.drag = None;
                        self.dirty = true;
                    }
                    self.covering.remove(&id);
                    self.born.remove(&id);
                    self.held_births.remove(&id);
                    self.pending_shows.remove(&id);
                    if self.scroll_hold_fg == Some(id) {
                        self.scroll_hold_fg = None;
                    }
                    if !self.orphans.contains(&id) {
                        if let Some(k) = self.owning(id) {
                            if e == EVENT_SYSTEM_MINIMIZESTART {
                                self.min_home.insert(id, k.1.clone());
                            } else {
                                self.min_home.remove(&id);
                            }
                            let effect = if e == EVENT_SYSTEM_MINIMIZESTART {
                                planor::anim::Effect::Minimize
                            } else {
                                planor::anim::Effect::Close
                            };
                            let origin = if effect == planor::anim::Effect::Close {
                                self.strips
                                    .get(&k)
                                    .and_then(|s| Self::close_neighbour(s, id))
                            } else {
                                None
                            };
                            if self.anim_wanted(effect, id) {
                                self.anim
                                    .request(planor::anim::Request { id, effect, origin });
                            }
                            let focused = (self.strips[&k].active() == Some(id)
                                && k.1 == self.active)
                                || self.managed_foreground_id(self.backend.foreground())
                                    == Some(id);
                            self.strips.get_mut(&k).unwrap().remove(id);
                            self.strips.get_mut(&k).unwrap().fill();
                            if self.diag.enabled || crate::obs::active() {
                                // #56: why a tile left the layout, and what held focus at that moment.
                                let why = match e {
                                    EVENT_OBJECT_DESTROY => "destroy",
                                    EVENT_SYSTEM_MINIMIZESTART => "minimize",
                                    _ => "hide",
                                };
                                let fg = self.backend.foreground();
                                let left: usize =
                                    self.strips.values().map(|s| s.columns.len()).sum();
                                diag::trace(format!(
                                    "REMOVE {id} reason={why} focused={focused} fg={fg} fg_class={} columns_left={left}",
                                    self.backend.class_of(fg)
                                ));
                            }
                            if focused {
                                if let Some(next) = self.strips[&k].active() {
                                    self.active = k.1.clone();
                                    self.reveal();
                                    self.activate_window(next);
                                    self.close_handoff_fg = Some((next, Instant::now()));
                                } else if let Some((other_mon, other_next)) =
                                    self.nearest_other_active_monitor(&k)
                                {
                                    self.active = other_mon;
                                    self.reveal();
                                    self.activate_window(other_next);
                                }
                            }
                            if self.fs_topmost.remove(&id) {
                                self.backend.set_topmost(id, false);
                            }
                            self.placed.remove(&id);
                            self.fit_cross.remove(&id);
                            self.fit_axis.remove(&id);
                            self.action = if e == EVENT_SYSTEM_MINIMIZESTART {
                                "minimize"
                            } else {
                                "open_close"
                            };
                            self.reveal()
                        }
                        if e == EVENT_OBJECT_DESTROY {
                            self.skipped.remove(&id);
                            self.pinned.remove(&id);
                            self.min_home.remove(&id);
                        }
                    }
                }
                EVENT_SYSTEM_MOVESIZESTART => self.drag_begin(id),
                EVENT_SYSTEM_MOVESIZEEND => self.drag_end(id),
                EVENT_OBJECT_LOCATIONCHANGE => {
                    if self.owning(id).is_none()
                        && !self.pinned.contains(&id)
                        && !self.holes_stale
                        && self.backend.overlay_occluder(id)
                    {
                        self.holes_stale = true;
                    }
                    self.window_state(id)
                }
                _ => (),
            },
            Event::Wheel {
                delta,
                tilt,
                shift,
                x,
                y,
            } => self.wheel(delta, tilt, shift, (x, y)),
            Event::MiddleClicks(n) if !self.blocked() => self.middle_clicks(n),
            Event::Button { button, down, x, y } => {
                if let Some(rec) = self.gesture_rec.as_mut() {
                    rec.push(serde_json::json!({ "kind": "button", "button": button, "down": down, "x": x, "y": y }));
                }
            }
            Event::Contacts(p) if !self.blocked() && self.hot.three_finger_enabled => {
                self.input = Some(Instant::now());
                self.input_qpc_us = Some(perf::qpc_us());
                self.contacts(p);
                // Only keep input timestamps that actually produced a layout scene; otherwise a
                // deadzone/no-op move would bill its stale age to an unrelated scene tens of ms later.
                if !self.dirty {
                    self.input = None;
                    self.input_qpc_us = None;
                }
            }
            _ => (),
        }
    }
}
/// An isolated test daemon must never raise the owner's real windows above its own test windows: doing so
/// made the open/close neighbour checks flake when a real Explorer window was behind them. A real daemon
/// (empty instance) keeps the no-window-behind-a-tile rule for every unmanaged window.
pub(crate) fn raise_unmanaged_in_front(
    isolated: bool,
    window_pid: Option<u32>,
    own_pid: u32,
) -> bool {
    !isolated || window_pid == Some(own_pid)
}
/// A window carried by a four-finger drag stays on its own monitor: any part of it that would land on another
/// monitor is pushed back (the smallest move that clears that monitor). Only a fling crosses monitors.
pub(crate) fn keep_off_other_monitors(win: Rect, others: &[Rect]) -> (i32, i32) {
    let (mut x, mut y) = (win.x, win.y);
    for o in others {
        let r = Rect { x, y, ..win };
        if clip(r, *o).is_none() {
            continue;
        }
        let left = o.x + o.w - r.x; // move right to clear an `o` on the left
        let right = r.x + r.w - o.x; // move left to clear an `o` on the right
        let up = o.y + o.h - r.y; // move down to clear an `o` above
        let down = r.y + r.h - o.y; // move up to clear an `o` below
        let best = left.min(right).min(up).min(down);
        if best == left {
            x += left
        } else if best == right {
            x -= right
        } else if best == up {
            y += up
        } else {
            y -= down
        }
    }
    (x, y)
}
pub(crate) fn clip(a: Rect, b: Rect) -> Option<Rect> {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let w = (a.x + a.w).min(b.x + b.w) - x;
    let h = (a.y + a.h).min(b.y + b.h) - y;
    (w > 0 && h > 0).then_some(Rect { x, y, w, h })
}
fn contains(r: Rect, p: (i32, i32)) -> bool {
    p.0 >= r.x && p.0 < r.x + r.w && p.1 >= r.y && p.1 < r.y + r.h
}
/// Universal strip-scroll sensitivity: fraction of the active monitor's strip span traversed per
/// inch of physical finger travel at `swipe_scroll_gain = 1.0` (`0.0375 * 4.0 = 15%` of viewport
/// per inch). Derived dynamically from the contact frame's physical DPI (`None` for raw-unit
/// digitizers, which stay independent of `cursor_dpi`) and the active strip's live span.
const STRIP_SCROLL_VIEWPORT_PER_INCH_PER_GAIN: f64 = 0.0375;
/// Universal group-roll sensitivity: deck steps per inch of physical finger travel at
/// `swipe_scroll_gain = 1.0` (`0.138 * 4.0 ≈ 0.552` deck steps/inch, matching the external
/// landscape reference feel across all display resolutions and DPIs).
const GROUP_ROLL_STEPS_PER_INCH_PER_GAIN: f64 = 0.138;

pub(crate) fn strip_scroll_px(signed_delta: f64, area_len: i32, contact_dpi: Option<f64>) -> f64 {
    let inches = signed_delta / contact_dpi.unwrap_or(96.0).max(1.0);
    inches * area_len.max(1) as f64 * STRIP_SCROLL_VIEWPORT_PER_INCH_PER_GAIN
}

pub(crate) fn group_roll_delta(signed_delta: f64, contact_dpi: Option<f64>) -> f64 {
    let inches = signed_delta / contact_dpi.unwrap_or(96.0).max(1.0);
    inches * GROUP_ROLL_STEPS_PER_INCH_PER_GAIN
}

/// Compute touchpad release velocity (finger units/s) from `(age_s, delta)` samples within the
/// recent 100 ms window. Requires at least 2 samples and a recent newest sample (`<= 40 ms`, so a
/// pause before lifting never counts as a fling), excluding the oldest sample's delta so `n - 1`
/// deltas are divided by `n - 1` intervals symmetrically in both directions.
pub(crate) fn scroll_fling_velocity(samples: &[(f64, f64)]) -> f64 {
    if samples.len() < 2 {
        return 0.0;
    }
    let newest = samples
        .iter()
        .map(|&(a, _)| a)
        .fold(f64::INFINITY, f64::min);
    if newest > 0.04 {
        return 0.0;
    }
    let oldest = samples.iter().map(|&(a, _)| a).fold(0.0f64, f64::max);
    let sum: f64 = samples[1..].iter().map(|&(_, d)| d).sum();
    let span = (oldest - newest).clamp(0.03, 0.10);
    sum / span
}

/// Direction (`+1` next, `-1` prev) to advance on lift when a touchpad swipe exceeds both the
/// fling speed threshold and minimum travel, honoring `natural` scroll direction symmetrically.
pub(crate) fn fling_advance_direction(
    speed: f64,
    total_travel: f64,
    natural: bool,
    threshold: f64,
    min_travel: f64,
) -> Option<isize> {
    if speed.abs() < threshold || total_travel.abs() < min_travel {
        return None;
    }
    let signed = if natural { -speed } else { speed };
    Some(if signed > 0.0 { 1 } else { -1 })
}

/// Smooth time-based edge-scroll step during a drag: at most one step per display refresh,
/// advancing at a steady pixel/second velocity with fractional carry and per-tick clamping.
#[cfg(test)]
pub(crate) fn edge_scroll_step(
    elapsed_s: f64,
    refresh_hz: f64,
    dir: i32,
    carry: f64,
) -> Option<(i32, f64)> {
    edge_scroll_step_at(elapsed_s, refresh_hz, dir, carry, 900.0)
}

/// Edge-scroll speed in px/s: eases in over the first 400 ms of holding the pointer in the zone and
/// grows with how deep into the zone it is (`depth` 0..=1), so scrolling accelerates like a trackpad
/// instead of jumping to full speed.
pub(crate) fn edge_scroll_speed(depth: f64, held_s: f64) -> f64 {
    let ramp = (held_s / 0.4).clamp(0.0, 1.0);
    let ramp = ramp * ramp * (3.0 - 2.0 * ramp);
    let depth = depth.clamp(0.0, 1.0);
    1400.0 * (0.25 + 0.75 * depth) * (0.2 + 0.8 * ramp)
}

pub(crate) fn edge_scroll_step_at(
    elapsed_s: f64,
    refresh_hz: f64,
    dir: i32,
    carry: f64,
    px_per_sec: f64,
) -> Option<(i32, f64)> {
    if dir == 0 {
        return None;
    }
    let hz = refresh_hz.clamp(30.0, 240.0);
    // Twice per display frame: stepping every 3rd or 4th fast tick (17 / 23 ms) made the per-frame position
    // alternate (24 / 31 px) and read as jumpy; half-frame steps let each vsync sample an even position.
    let min_dt = 0.5 / hz;
    if elapsed_s + 1e-6 < min_dt {
        return None;
    }
    let dt = elapsed_s.min(0.05);
    let raw = carry + dir as f64 * px_per_sec * dt;
    let px = raw.trunc() as i32;
    Some((px, raw - px as f64))
}

/// True when `current` looks like an edge or corner resize of `original`: width or height changed
/// by more than 2 px while at least one horizontal edge AND at least one vertical edge stayed
/// anchored within 2 px. Rejects cross-DPI moves and drag-restore of snapped windows (where both
/// horizontal edges shift).
pub(crate) fn is_edge_resize(original: Rect, current: Rect) -> bool {
    let changed = |a: i32, b: i32| (a - b).abs() > 2;
    let same = |a: i32, b: i32| (a - b).abs() <= 2;
    let x_anchored =
        same(current.x, original.x) || same(current.x + current.w, original.x + original.w);
    let y_anchored =
        same(current.y, original.y) || same(current.y + current.h, original.y + original.h);
    (changed(current.w, original.w) || changed(current.h, original.h)) && x_anchored && y_anchored
}

/// #204: a resize drag that moves an edge lying on the monitor's outside boundary is ignored. Resizes
/// between neighbouring tiles (both edges inside the monitor) stay allowed.
pub(crate) fn outer_boundary_resize_ignored(
    original: Rect,
    current: Rect,
    area: Rect,
    horizontal: bool,
) -> bool {
    let changed = |a: i32, b: i32| (a - b).abs() > 2;
    if horizontal {
        let left_changed = changed(current.x, original.x);
        let right_changed = changed(current.x + current.w, original.x + original.w);
        (left_changed && original.x <= area.x)
            || (right_changed && original.x + original.w >= area.x + area.w)
    } else {
        let top_changed = changed(current.y, original.y);
        let bottom_changed = changed(current.y + current.h, original.y + original.h);
        (top_changed && original.y <= area.y)
            || (bottom_changed && original.y + original.h >= area.y + area.h)
    }
}

/// Subtract every rectangle in `blockers` from `r`, returning the remaining non-empty
/// non-overlapping pieces. Used for Z-order-aware overlay hole occlusion.
/// What `Engine::topology` did when the set of screens changed.
pub(crate) struct TopologyHandoff<'a> {
    pub generation: u64,
    pub old: &'a [(String, Rect, Rect)],
    pub new: &'a [(String, Rect, Rect)],
    /// Windows minimized because their screen went away.
    pub orphaned: usize,
    /// Windows remembered for a detached screen before and after the change (waiting to go home).
    pub homes_before: usize,
    pub homes_after: usize,
    pub drag_cancelled: bool,
    pub took: Duration,
}

/// The device name of a monitor without the long `\\?\DISPLAY#...#{guid}` decoration: `LEN403A#5&2f1a02ef&0&UID256`.
fn short_device(name: &str) -> &str {
    let name = name.strip_prefix("\\\\?\\").unwrap_or(name);
    name.split("#{").next().unwrap_or(name)
}

fn monitor_list(list: &[(String, Rect, Rect)]) -> String {
    list.iter()
        .map(|(name, work, bounds)| {
            format!(
                "{} {}x{}@{},{} work {}x{}@{},{}",
                short_device(name),
                bounds.w,
                bounds.h,
                bounds.x,
                bounds.y,
                work.w,
                work.h,
                work.x,
                work.y
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// One line for the `TOPOLOGY` mark of a screen change: the screens before and after, the windows the strips
/// orphaned or sent home, whether a drag was cancelled, and how long the daemon thread spent in the handoff.
pub(crate) fn topology_change_summary(h: &TopologyHandoff) -> String {
    let gone: Vec<&str> = h
        .old
        .iter()
        .filter(|o| !h.new.iter().any(|n| n.0 == o.0))
        .map(|o| short_device(&o.0))
        .collect();
    let added: Vec<&str> = h
        .new
        .iter()
        .filter(|n| !h.old.iter().any(|o| o.0 == n.0))
        .map(|n| short_device(&n.0))
        .collect();
    format!(
        "gen={} monitors {}->{} gone=[{}] added=[{}] orphaned={} homes {}->{} drag_cancelled={} took_us={} before=[{}] after=[{}]",
        h.generation,
        h.old.len(),
        h.new.len(),
        gone.join(","),
        added.join(","),
        h.orphaned,
        h.homes_before,
        h.homes_after,
        h.drag_cancelled,
        h.took.as_micros(),
        monitor_list(h.old),
        monitor_list(h.new)
    )
}

pub(crate) fn subtract_rects(r: Rect, blockers: &[Rect]) -> Vec<Rect> {
    if r.w <= 0 || r.h <= 0 {
        return Vec::new();
    }
    let mut pieces = vec![r];
    for &b in blockers {
        if b.w <= 0 || b.h <= 0 {
            continue;
        }
        let mut next = Vec::with_capacity(pieces.len());
        for p in pieces {
            let Some(ov) = clip(p, b) else {
                next.push(p);
                continue;
            };
            // Top strip
            if ov.y > p.y {
                next.push(Rect {
                    x: p.x,
                    y: p.y,
                    w: p.w,
                    h: ov.y - p.y,
                });
            }
            // Bottom strip
            let p_bot = p.y + p.h;
            let ov_bot = ov.y + ov.h;
            if p_bot > ov_bot {
                next.push(Rect {
                    x: p.x,
                    y: ov_bot,
                    w: p.w,
                    h: p_bot - ov_bot,
                });
            }
            // Left middle strip
            if ov.x > p.x {
                next.push(Rect {
                    x: p.x,
                    y: ov.y,
                    w: ov.x - p.x,
                    h: ov.h,
                });
            }
            // Right middle strip
            let p_right = p.x + p.w;
            let ov_right = ov.x + ov.w;
            if p_right > ov_right {
                next.push(Rect {
                    x: ov_right,
                    y: ov.y,
                    w: p_right - ov_right,
                    h: ov.h,
                });
            }
        }
        pieces = next;
        if pieces.is_empty() {
            break;
        }
    }
    pieces
}
/// Fallback stack peek (matches `planor.example.toml`) shared by every consumer.
pub(crate) const DEFAULT_STACK_PEEK: i32 = 96;
/// The visible part of the column holding `id`, full strip depth: the box the ungroup edge zones sit in
/// (#90). Falls back to the whole strip area when the window is not in the strip.
pub(crate) fn group_column_rect(s: &Strip, id: isize, peek: i32) -> Rect {
    s.rects(peek)
        .into_iter()
        .find(|(w, _)| *w == id)
        .map(|(_, r)| {
            if s.area.horizontal() {
                Rect {
                    x: r.x,
                    y: s.area.y,
                    w: r.w,
                    h: s.area.h,
                }
            } else {
                Rect {
                    x: s.area.x,
                    y: r.y,
                    w: s.area.w,
                    h: r.h,
                }
            }
        })
        .and_then(|r| clip(r, s.area))
        .unwrap_or(s.area)
}
impl DragSession {
    /// Group mode: the insertion index (0..=members) of the dragged window among the target group's other members.
    /// Until rolled it is directly above / below the target, by the entry direction (arrows for the mouse).
    fn group_slot_in(&self, members: &[isize], target: isize, direction: i8) -> usize {
        let above = if direction != 0 {
            direction < 0
        } else {
            !self.drop_after
        };
        let at = members.iter().position(|m| *m == target).unwrap_or(0);
        self.group_slot
            .unwrap_or(at + usize::from(!above))
            .min(members.len())
    }
}
/// Log any step of the daemon loop that blocks for noticeable time (finds UI stalls).
fn slow(what: &str, since: Instant) {
    let ms = since.elapsed().as_millis();
    if ms >= 100 {
        diag::trace(format!("SLOW daemon {what}: {ms} ms"));
    }
}
pub fn run() -> Result<()> {
    tracing::info!("starting Planor");
    let _com = unsafe {
        windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_MULTITHREADED,
        )
    };
    let mutex = unsafe {
        CreateMutexW(
            null(),
            0,
            wide(&format!("Local\\Planor.Daemon{}", instance())).as_ptr(),
        )
    };
    if mutex.is_null() || unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return Err("daemon already running or unavailable".into());
    }
    let _mutex = unsafe { File::from_raw_handle(mutex) };
    let backend = Win32Backend;
    let mut server = PipeServer::new(&pipe_name())?;
    crate::db::install_panic_hook();
    let db_path = crate::db::resolve_db_path()?;
    let mut journal = Journal::open(db_path.clone())?;
    if let Err(e) = journal.restore(&backend) {
        // Hung apps keep their recovery entries; the daemon still starts and a later stop/start
        // retries restoration (the journal stays on disk with the recovery cookie attached).
        diag::trace(format!("startup journal restore incomplete: {e}"));
    }
    win32::tweak_system(&db_path);
    let cfg = config()?;
    let diag_cfg = crate::db::DiagnosticsConfig::from_toml(&cfg);
    crate::db::start_live_writer(db_path.clone(), diag_cfg.clone())?;
    // Report-only sweep of legacy hiding-region markers left by a previous process (never clears).
    win32::report_legacy_region_markers_at_startup();
    // Adopt every persisted hiding-region ownership row: compare the window identity and current
    // region rects with the recorded rects; equal rows are cleared asynchronously on the region
    // workers, different rows are dropped (the app changed the region).
    crate::region::adopt_persisted_region_ownership();
    // Startup sweep of unmarked suspicious regions (trace + exception + auto-flagger finding).
    win32::report_damaged_unmarked_regions_at_startup();
    // Learned per-app minimum window sizes: used when an app does not answer WM_GETMINMAXINFO (hung or starting).
    win32::load_learned_min_sizes(crate::db::load_app_min_sizes(&db_path));
    crate::recorder::sync_with_config(&diag_cfg, crate::test_mode());
    crate::tray::spawn();
    let diag = diag::Telemetry::new(diag_cfg.eff_spans());
    perf::init(diag.enabled);
    perf::register_thread("daemon");
    let _watchdog = watchdog::Watchdog::start(diag.enabled, crate::test_mode());
    if diag.enabled && !crate::test_mode() {
        record_input();
    }
    let (tx, events) = crossbeam_channel::unbounded();
    let (reload, rx) = crossbeam_channel::unbounded();
    win32::events(tx, cfg.clone(), rx);
    let desktop = backend.current_desktop();
    let max_refresh_hz = backend.max_refresh_hz();
    let hot = HotCfg::from_toml(&cfg);
    win32::apply_window_shadows(&db_path, hot.disable_window_shadows);
    let mut engine = Engine {
        backend,
        pad: None,
        pad_scrolling: false,
        last_scene_live: false,
        settle: None,
        scroll_frac: 0.,
        renderer: render::start(),
        action: "open_close",
        cfg,
        hot,
        journal,
        diag,
        strips: Default::default(),
        displays: vec![],
        displays_arc: Arc::from([]),
        desktop,
        active: String::new(),
        pinned: Default::default(),
        orphans: Default::default(),
        homes: Default::default(),
        min_home: Default::default(),
        fit_cross: Default::default(),
        fit_axis: Default::default(),
        skipped: Default::default(),
        capture_retry: Default::default(),
        paused: false,
        locked: false,
        deadline: None,
        dirty: false,
        instant: false,
        force_place: false,
        flung: false,
        spawn_hint: None,
        quick: false,
        last_holes: vec![],
        last_holes_arc: Arc::from([]),
        last_tile_geometry: vec![],
        last_cue: None,
        last_drag_border: None,
        drag_gen: 0,
        topology_gen: 0,
        overlay_seq: 0,
        last_foreground: 0,
        null_fg_ticks: 0,
        last_cursor: None,
        anim: AnimState::default(),
        anim_global_applied: false,
        anim_transitions_disabled: HashSet::new(),
        rules_pending: false,
        anim_user_motion: true,
        self_activated: None,
        holes_checked: Instant::now(),
        anim_until: None,
        holes_stale: false,
        monitors_checked: Instant::now(),
        desktop_checked: Instant::now(),
        scroll_samples: Default::default(),
        scroll_start_focus: None,
        scroll_hold_fg: None,
        close_handoff_fg: None,
        fs_topmost: HashSet::new(),
        scroll_dpi: None,
        wheel_mode: None,
        inertia: None,
        v_travel: 0.,
        hopped: false,
        born: HashMap::new(),
        held_births: HashMap::new(),
        pending_shows: HashMap::new(),
        last_button_up: None,
        button_was_down: false,
        unmanaged_fg_seen: HashMap::new(),
        gesture_rec: None,
        gesture: Default::default(),
        seq: 0,
        input: None,
        input_qpc_us: None,
        started: Instant::now(),
        config_version: 1,
        zoomed: Default::default(),
        zoom_offset: Default::default(),
        fs_maximized: Default::default(),
        wheel_fingers: 0,
        group_mode: false,
        badge_on: None,
        fling_badge: None,
        lifted: None,
        last_tap: None,
        tap_start: None,
        wheel_mode_at: Instant::now(),
        wheel_mode_scrolled: false,
        wheel_acc: 0.,
        edge_latch: None,
        edge_frac: 0.,
        drag: None,
        drag_alpha: None,
        drag_alpha_restores: Vec::new(),
        drag_alpha_skip: None,
        last_scan: Instant::now(),
        last_flagger: Instant::now(),
        last_region_check: Instant::now(),
        placed: Default::default(),
        covering: HashMap::new(),
        max_refresh_hz,
    };
    engine.topology();
    if engine.cfg["layout"]["tile_existing_on_startup"].as_bool() == Some(true) {
        engine.scan()
    } else {
        let existing = engine.backend.windows();
        engine.skipped.extend(existing)
    }
    let tick = crossbeam_channel::tick(Duration::from_millis(32));
    // Frame-rate steps while something moves by itself (momentum, edge scroll during a drag); a
    // never-firing channel otherwise, so an idle daemon does not wake unnecessarily.
    let mut fast_ms = planor::pacing::fast_tick_ms(engine.max_refresh_hz);
    let mut fast = crossbeam_channel::tick(Duration::from_millis(fast_ms));
    let never = crossbeam_channel::never::<Instant>();
    let mut _hi_res: Option<win32::HighResTimer> = None;
    let mut last_ipc_poll = Instant::now() - Duration::from_millis(10);
    let result = (|| -> Result<()> {
        loop {
            perf::heartbeat_daemon();
            engine.layout()?;
            let ipc_done = if server.connected
                || server.has_pending_write()
                || server.has_pending_async()
                || last_ipc_poll.elapsed() >= Duration::from_millis(4)
            {
                last_ipc_poll = Instant::now();
                let _ipc_span = perf::SpanGuard::new(perf::SpanKind::DaemonIpc);
                server.poll(|cmd| engine.command(cmd, &reload))?
            } else {
                false
            };
            if ipc_done {
                break;
            }
            if engine.dirty && !server.closing {
                engine.layout()?;
            }
            if server.has_pending_write() {
                while let Ok(e) = events.try_recv() {
                    match e {
                        Event::Stop => return Ok(()),
                        Event::Key(k) if k == "panic_exit" => return Ok(()),
                        e if !server.closing => {
                            let t = Instant::now();
                            let name = e.name();
                            {
                                let _span = perf::SpanGuard::new(perf::SpanKind::DaemonEvent);
                                engine.event(e);
                            }
                            slow(name, t);
                        }
                        _ => (),
                    }
                }
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            let want_ms = planor::pacing::fast_tick_ms(engine.max_refresh_hz);
            if want_ms != fast_ms {
                fast_ms = want_ms;
                fast = crossbeam_channel::tick(Duration::from_millis(fast_ms));
            }
            if engine.wants_fast_tick() {
                if _hi_res.is_none() {
                    _hi_res = Some(win32::HighResTimer::acquire());
                }
            } else {
                _hi_res = None;
            }
            crossbeam_channel::select! {recv(events)->e=>match e?{Event::Stop=>break,Event::Key(k) if k=="panic_exit"=>break,e if !server.closing=>{let t=Instant::now();let name=e.name();if (engine.diag.enabled||crate::obs::active())&&!matches!(name,"frame"|"contacts"){let detail=match &e{Event::Window(k,id)=>format!(" {k:#x} {id}"),Event::Rejected(s,v)=>format!(" seq={s} n={} first={:?}",v.len(),v.first()),Event::Peek(id)=>format!(" {id}"),_=>String::new()};diag::trace(format!("EV {name}{detail}"))}let _span=perf::SpanGuard::new(perf::SpanKind::DaemonEvent);engine.event(e);slow(name,t)},_=>()},recv(tick)->_=>{if !server.closing{let t=Instant::now();let _span=perf::SpanGuard::new(perf::SpanKind::DaemonTick);engine.tick()?;slow("tick",t)}},recv(if engine.wants_fast_tick()||server.has_pending_async(){&fast}else{&never})->_=>{if !server.closing&&engine.wants_fast_tick(){engine.fast_tick()}}}
        }
        Ok(())
    })();
    let (tx, rx) = crossbeam_channel::bounded(1);
    let _ = engine.renderer.send(render::Message::Stop(tx));
    let _ = rx.recv_timeout(RENDERER_ACK_TIMEOUT);
    crate::recorder::stop();
    let restored = engine.journal.restore(&engine.backend);
    let _ =
        crate::region::clear_persisted_region_ownership_for_shutdown(Duration::from_millis(500));
    win32::restore_system(&db_path);
    crate::db::stop_live_writer("clean");
    win32::SHUTDOWN_DONE.store(true, std::sync::atomic::Ordering::Release);
    if let Err(e) = restored {
        // Retained entries are intentional when a window could not be restored (hung app or an
        // unconfirmed region clear): keep them for the next stop/start instead of
        // turning a successful stop into a non-zero exit (#133).
        diag::trace(format!("shutdown journal restore incomplete: {e}"));
    }
    result
}
/// `planor repair-regions [--confirm]`: report or restore drag-window alpha originals left in
/// the recovery journal by a crashed/killed daemon (or a drag interrupted by a crash). Never
/// touches a live daemon's active drag. Only the drag-alpha field is cleared on confirm; the
/// placement journal entry stays for the normal restore/start/stop path.
pub fn repair_journal_drag_alpha(confirm: bool) -> Result<Vec<String>> {
    let db_path = crate::db::resolve_db_path()?;
    if !db_path.exists() {
        return Ok(Vec::new());
    }
    let mut journal = Journal::open(db_path)?;
    repair_journal_drag_alpha_with(
        &mut journal,
        &Win32Backend,
        confirm,
        crate::alpha::daemon_instance_running(),
    )
}

pub(crate) fn repair_journal_drag_alpha_with<B: WindowBackend>(
    journal: &mut Journal,
    backend: &B,
    confirm: bool,
    live_daemon: bool,
) -> Result<Vec<String>> {
    let ids: Vec<isize> = journal
        .entries
        .iter()
        .filter(|(_, s)| s.drag_alpha.is_some())
        .map(|(&id, _)| id)
        .collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    if live_daemon {
        return Ok(vec![format!(
            "SKIPPED {0} drag-opacity journal entr{1}: a Planor daemon is running and owns them",
            ids.len(),
            if ids.len() == 1 { "y" } else { "ies" }
        )]);
    }
    let mut lines = Vec::new();
    for id in ids {
        let Some(saved) = journal.entries.get(&id).cloned() else {
            continue;
        };
        let Some(alpha) = saved.drag_alpha.as_ref() else {
            continue;
        };
        let valid = backend.get_window_pid(id) == Some(saved.pid)
            && backend.get_recovery_cookie(id) == saved.cookie;
        if !valid {
            if confirm {
                journal.set_drag_alpha_record(id, None)?;
                lines.push(format!(
                    "cleared stale drag-opacity record for hwnd={id:#x} (window gone or identity changed)"
                ));
            } else {
                lines.push(format!(
                    "would clear stale drag-opacity record for hwnd={id:#x} (window gone or identity changed)"
                ));
            }
            continue;
        }
        if !confirm {
            lines.push(format!(
                "would restore drag opacity for hwnd={id:#x} ex_style={:#x} layered={}",
                alpha.ex_style,
                alpha.layered.is_some()
            ));
            continue;
        }
        backend.drag_alpha_restore(id, alpha);
        if backend.drag_alpha_restored(id, alpha) {
            journal.set_drag_alpha_record(id, None)?;
            lines.push(format!(
                "restored exact original ex-style/layered attributes for hwnd={id:#x}"
            ));
        } else {
            // A real Win32 restore is asynchronous: wait bounded, then re-check.
            crate::alpha::request_restore(id, alpha.clone());
            if crate::alpha::wait_restored(id, alpha, Duration::from_millis(500)) {
                journal.set_drag_alpha_record(id, None)?;
                lines.push(format!(
                    "restored exact original ex-style/layered attributes for hwnd={id:#x}"
                ));
            } else {
                lines.push(format!(
                    "NOT restored for hwnd={id:#x}: restore was not confirmed within 500 ms (window may be hung); journal record kept"
                ));
            }
        }
    }
    Ok(lines)
}
/// Rescue path for `planor stop` when no daemon is running: restore every window recorded by a
/// previous (crashed or force-killed) session and clear the recovery journal.
pub fn recover() -> Result<usize> {
    let db_path = crate::db::resolve_db_path()?;
    win32::restore_system(&db_path);
    if !db_path.exists() {
        return Ok(0);
    }
    let mut journal = Journal::open(db_path)?;
    let count = journal.entries.len();
    journal.restore(&Win32Backend)?;
    Ok(count)
}
/// Diagnostics: records the cursor position, mouse buttons and non-text keys with the same timestamps as
/// the rest of the trace, so a black screen or flicker can be lined up with exactly what was done.
/// Polled (no extra hook, so it cannot slow input). Keys that type text are only counted, never named:
/// the log must not become a record of what was typed.
fn record_input() {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
    std::thread::spawn(|| {
        let mut down = [false; 256];
        let mut at = (i32::MIN, i32::MIN);
        let mut chars = 0u32;
        loop {
            std::thread::sleep(Duration::from_millis(15));
            let mut p = POINT::default();
            if unsafe { GetCursorPos(&mut p) } != 0 && (p.x, p.y) != at {
                at = (p.x, p.y);
                diag::trace(format!("IN mouse {} {}", p.x, p.y));
            }
            for (vk, slot) in down.iter_mut().enumerate().take(255).skip(1) {
                let now = unsafe { GetAsyncKeyState(vk as i32) } < 0;
                if now == *slot {
                    continue;
                }
                *slot = now;
                let text =
                    matches!(vk, 0x30..=0x5A | 0xBA..=0xC0 | 0xDB..=0xDF | 0x60..=0x6F | 0x20);
                if text {
                    if now {
                        chars += 1;
                    }
                    continue;
                }
                if chars > 0 {
                    diag::trace(format!("IN text-keys x{chars}"));
                    chars = 0;
                }
                let name = match vk {
                    1 => "mouse-left".to_string(),
                    2 => "mouse-right".to_string(),
                    4 => "mouse-middle".to_string(),
                    5 => "mouse-x1".to_string(),
                    6 => "mouse-x2".to_string(),
                    _ => format!("vk{vk:#04x}"),
                };
                diag::trace(format!("IN {} {name}", if now { "down" } else { "up" }));
            }
        }
    });
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_screen_change_is_summarised_for_the_topology_mark() {
        let r = |x, y, w, h| Rect { x, y, w, h };
        let main = (
            "\\\\?\\DISPLAY#LEN403A#5&2f1a02ef&0&UID256#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
                .to_string(),
            r(0, 0, 1920, 1140),
            r(0, 0, 1920, 1200),
        );
        let side = (
            "\\\\?\\DISPLAY#DEL4123#4&1&0&UID1#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}".to_string(),
            r(1920, 0, 2560, 1400),
            r(1920, 0, 2560, 1440),
        );
        let both = [main.clone(), side.clone()];
        let only_main = [main];
        let line = topology_change_summary(&TopologyHandoff {
            generation: 4,
            old: &both,
            new: &only_main,
            orphaned: 2,
            homes_before: 0,
            homes_after: 2,
            drag_cancelled: true,
            took: Duration::from_micros(1500),
        });
        assert!(line.starts_with("gen=4 monitors 2->1 gone=[DISPLAY#DEL4123#4&1&0&UID1] added=[] orphaned=2 homes 0->2 drag_cancelled=true took_us=1500"), "{line}");
        assert!(
            line.contains(
                "before=[DISPLAY#LEN403A#5&2f1a02ef&0&UID256 1920x1200@0,0 work 1920x1140@0,0; "
            ),
            "{line}"
        );
        assert!(
            line.ends_with(
                "after=[DISPLAY#LEN403A#5&2f1a02ef&0&UID256 1920x1200@0,0 work 1920x1140@0,0]"
            ),
            "{line}"
        );
    }

    #[test]
    fn stop_hint_names_repair_regions_for_a_marked_window() {
        let win = crate::win32::test_windows::PumpWindow::spawn_class(
            "STATIC",
            "planor-stop-hint",
            (100, 100, 64, 64),
            Some((0, 0, 8, 8)),
        );
        let tag = crate::region::parked_region_tag();
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::SetPropW(win.id as _, tag.as_ptr(), 1 as _)
        };
        let mut entries = BTreeMap::new();
        entries.insert(
            win.id,
            Saved {
                pid: std::process::id(),
                cookie: 1,
                flags: 0,
                show: 1,
                min: [0, 0],
                max: [0, 0],
                normal: [0, 0, 10, 10],
                rect: [0, 0, 10, 10],
                topmost: false,
                drag_alpha: None,
            },
        );
        let hint = retained_restore_hint(&entries);
        assert!(
            hint.contains("planor repair-regions --confirm"),
            "marked window hint names repair-regions: {hint}"
        );
        assert!(hint.contains("1 marked window"), "{hint}");
        let empty: BTreeMap<isize, Saved> = BTreeMap::new();
        assert!(!retained_restore_hint(&empty).contains("repair-regions"));
    }

    /// N1: stop restore with one busy window retries its owned clear inside the shared deadline
    /// and removes the recovery journal entry only once the clear confirms.
    #[test]
    fn journal_restore_retries_busy_clear_and_removes_entry_once_confirmed() {
        let win = crate::win32::test_windows::PumpWindow::spawn_class(
            "STATIC",
            "planor-journal-restore-retry",
            (450, 320, 64, 64),
            None,
        );
        let id = win.id;
        let token = crate::region::next_region_token();
        crate::region::request_install(
            id,
            token,
            crate::region::RegionShape {
                outer: Rect {
                    x: 0,
                    y: 0,
                    w: 64,
                    h: 64,
                },
                bounds: vec![],
            },
        );
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while crate::region::install_pending(id) || !crate::region::has_parked_region(id) {
            assert!(std::time::Instant::now() < until, "install did not finish");
            std::thread::sleep(Duration::from_millis(2));
        }
        let backend = Win32Backend;
        backend.set_recovery_cookie(id, 1).unwrap();
        let saved = Saved {
            pid: std::process::id(),
            cookie: 1,
            flags: 0,
            show: 1,
            min: [0, 0],
            max: [0, 0],
            normal: [140, 140, 540, 440],
            rect: [140, 140, 340, 340],
            topmost: false,
            drag_alpha: None,
        };
        let path = std::env::temp_dir().join(format!(
            "planor-journal-restore-retry-{}.json",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        let mut journal = Journal {
            path: path.clone(),
            entries: BTreeMap::from([(id, saved.clone())]),
            defer_save: false,
            dirty_save: false,
        };
        crate::region::test_hooks::force_clear_outcome(
            id,
            crate::region::RegionOutcome::ProbeFailed,
        );
        crate::backend::set_restore_deadline_for_test(10_000);
        let res = journal.restore(&backend);
        crate::backend::set_restore_deadline_for_test(0);
        res.expect("busy clear retries and restore succeeds inside the deadline");
        assert!(
            !journal.entries.contains_key(&id),
            "journal entry is removed only after the clear confirms"
        );
        assert_eq!(backend.get_recovery_cookie(id), 0);
        assert!(!crate::region::has_parked_region(id));
        assert_eq!(
            backend.window_rect(id).unwrap(),
            Rect {
                x: 140,
                y: 140,
                w: 200,
                h: 200,
            },
            "placement restored after the retried clear confirms"
        );
        let _ = fs::remove_file(&path);
    }

    /// N1: stop restore keeps the journal entry and cookie when the busy window never confirms
    /// inside the shared deadline.
    #[test]
    fn journal_restore_keeps_entry_when_busy_window_never_confirms() {
        let mut win = crate::win32::test_windows::PumpWindow::spawn_class(
            "STATIC",
            "planor-journal-restore-busy",
            (470, 320, 64, 64),
            None,
        );
        let id = win.id;
        let token = crate::region::next_region_token();
        crate::region::request_install(
            id,
            token,
            crate::region::RegionShape {
                outer: Rect {
                    x: 0,
                    y: 0,
                    w: 64,
                    h: 64,
                },
                bounds: vec![],
            },
        );
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while crate::region::install_pending(id) || !crate::region::has_parked_region(id) {
            assert!(std::time::Instant::now() < until, "install did not finish");
            std::thread::sleep(Duration::from_millis(2));
        }
        // Keep the window genuinely busy while the restore deadline passes, so a late background
        // retry cannot clear the region before the assertion under a loaded machine.
        win.suspend();
        let hung_until = std::time::Instant::now() + Duration::from_secs(10);
        while crate::win32::responds_within(id, 50) {
            assert!(
                std::time::Instant::now() < hung_until,
                "test window did not become hung"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let backend = Win32Backend;
        backend.set_recovery_cookie(id, 1).unwrap();
        let saved = Saved {
            pid: std::process::id(),
            cookie: 1,
            flags: 0,
            show: 1,
            min: [0, 0],
            max: [0, 0],
            normal: [160, 160, 560, 460],
            rect: [160, 160, 360, 360],
            topmost: false,
            drag_alpha: None,
        };
        let path = std::env::temp_dir().join(format!(
            "planor-journal-restore-busy-{}.json",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        let mut journal = Journal {
            path: path.clone(),
            entries: BTreeMap::from([(id, saved.clone())]),
            defer_save: false,
            dirty_save: false,
        };
        for _ in 0..2 {
            crate::region::test_hooks::force_clear_outcome(
                id,
                crate::region::RegionOutcome::ProbeFailed,
            );
        }
        crate::backend::set_restore_deadline_for_test(160);
        let res = journal.restore(&backend);
        crate::backend::set_restore_deadline_for_test(0);
        assert!(
            res.is_err(),
            "unconfirmed busy window keeps restore incomplete"
        );
        assert!(
            journal.entries.contains_key(&id),
            "journal entry stays when the busy clear never confirms"
        );
        assert_eq!(backend.get_recovery_cookie(id), 1);
        assert!(
            crate::region::has_parked_region(id),
            "region marker stays while clear is unconfirmed"
        );
        assert_ne!(
            backend.window_rect(id).unwrap(),
            Rect {
                x: 160,
                y: 160,
                w: 200,
                h: 200,
            },
            "placement not restored while unconfirmed"
        );
        // Let the window answer again, then let the background automatic retry clear the owned
        // region and clean up.
        win.resume();
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while crate::region::has_parked_region(id) {
            assert!(
                std::time::Instant::now() < until,
                "deferred retry did not clear"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn journal_capture_failure_rolls_back_before_any_park_or_cookie() {
        let bad =
            std::env::temp_dir().join(format!("planor-journal-bad-{}.db", std::process::id()));
        let _ = fs::remove_dir_all(&bad);
        fs::create_dir_all(&bad).unwrap();
        let mut j = Journal {
            path: bad.clone(),
            entries: BTreeMap::new(),
            defer_save: false,
            dirty_save: false,
        };
        let win = crate::win32::test_windows::PumpWindow::spawn(None);
        let backend = Win32Backend;
        assert!(
            j.capture(win.id, &backend).is_err(),
            "a persistence failure must be returned, not ignored"
        );
        assert!(
            j.entries.is_empty(),
            "a failed capture rolls back the in-memory journal entry"
        );
        assert_eq!(
            backend.get_recovery_cookie(win.id),
            0,
            "the recovery cookie is not attached when capture was not durable"
        );
        let _ = fs::remove_dir_all(&bad);
    }

    /// Additive journal schema: an old `Saved` JSON row without `drag_alpha` deserializes with None,
    /// and a row with it round-trips the exact original ex-style/layered attributes.
    #[test]
    fn journal_drag_alpha_field_is_additively_migrated() {
        let old = r#"{"pid":123,"cookie":7,"flags":0,"show":1,"min":[0,0],"max":[0,0],"normal":[0,0,10,10],"rect":[0,0,10,10],"topmost":false}"#;
        let saved: Saved = serde_json::from_str(old).expect("old journal row parses");
        assert!(saved.drag_alpha.is_none(), "missing field migrates to None");
        assert!(
            !serde_json::to_string(&saved)
                .unwrap()
                .contains("drag_alpha"),
            "None stays omitted for old-shape rows"
        );
        let with_alpha = Saved {
            drag_alpha: Some(crate::alpha::DragAlphaSaved {
                pid: 123,
                ex_style: 0x0010_0100,
                layered: Some(crate::alpha::LayeredAttributes {
                    flags: 0x2,
                    color_key: 0,
                    alpha: 180,
                }),
            }),
            ..saved
        };
        let raw = serde_json::to_string(&with_alpha).unwrap();
        let back: Saved = serde_json::from_str(&raw).unwrap();
        assert_eq!(back.drag_alpha, with_alpha.drag_alpha);
    }

    #[test]
    fn stale_journal() {
        let path = std::env::temp_dir().join(format!("journal-{}.json", std::process::id()));
        let mut j = Journal::open(path.clone()).unwrap();
        j.entries.insert(
            -1,
            Saved {
                pid: 0,
                cookie: 2,
                flags: 0,
                show: 1,
                min: [0; 2],
                max: [0; 2],
                normal: [0; 4],
                rect: [0; 4],
                topmost: false,
                drag_alpha: None,
            },
        );
        j.save().unwrap();
        Journal::open(path.clone())
            .unwrap()
            .restore(&Win32Backend)
            .unwrap();
        assert!(!path.exists())
    }
}
