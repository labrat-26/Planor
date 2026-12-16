//! Pure view state for the settings window: cross-section search, non-default filter, narrow
//! results → editor → Back navigation, draft text, save/reload status and diagnostics video
//! warnings. Kept free of Win32 so the behaviour is tested without a desktop.
use crate::settings_model::{Model, display_value};
use std::collections::{BTreeMap, BTreeSet};

/// Below 900 logical pixels the rail is replaced by a menu and results/editor are separate views.
pub const NARROW_LOGICAL_WIDTH: i32 = 900;

pub fn logical_width(physical: i32, dpi: u32) -> i32 {
    if dpi == 0 {
        physical
    } else {
        (physical as i64 * 96 / dpi as i64) as i32
    }
}

pub fn is_narrow_logical_width(logical: i32) -> bool {
    logical < NARROW_LOGICAL_WIDTH
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewMode {
    Sections,
    Results,
    Editor,
}

/// Search, filter, selection, scroll and draft state shared by desktop and narrow layouts.
#[derive(Clone, Debug)]
pub struct BrowserState {
    pub query: String,
    pub non_default: bool,
    pub mode: ViewMode,
    pub results: Vec<usize>,
    pub selected: Option<usize>,
    pub editing: Option<usize>,
    pub page_before_results: usize,
    pub saved_results_scroll: i32,
    pub drafts: BTreeMap<usize, String>,
    pub errors: BTreeMap<usize, String>,
}
impl Default for BrowserState {
    fn default() -> Self {
        Self {
            query: String::new(),
            non_default: false,
            mode: ViewMode::Sections,
            results: Vec::new(),
            selected: None,
            editing: None,
            page_before_results: 0,
            saved_results_scroll: 0,
            drafts: BTreeMap::new(),
            errors: BTreeMap::new(),
        }
    }
}
impl BrowserState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn refresh_results(&mut self, model: &Model) {
        self.results = model.search(&self.query, self.non_default);
        if let Some(sel) = self.selected
            && !self.results.contains(&sel)
        {
            self.selected = None;
        }
        if self.selected.is_none() {
            self.selected = self.results.first().copied();
        }
    }

    /// Typing in search: an empty query with All returns to the section page; anything else shows
    /// cross-section results and remembers the section to return to.
    pub fn set_query(&mut self, model: &Model, query: String, current_page: usize) {
        let was_sections = self.mode == ViewMode::Sections;
        self.query = query;
        self.refresh_results(model);
        if self.query.trim().is_empty() && !self.non_default {
            self.mode = ViewMode::Sections;
            self.editing = None;
        } else {
            if was_sections {
                self.page_before_results = current_page;
            }
            if self.mode != ViewMode::Editor {
                self.mode = ViewMode::Results;
            }
            self.editing = None;
        }
    }

    pub fn set_filter(&mut self, model: &Model, non_default: bool, current_page: usize) {
        let was_sections = self.mode == ViewMode::Sections;
        self.non_default = non_default;
        self.refresh_results(model);
        if self.query.trim().is_empty() && !self.non_default {
            self.mode = ViewMode::Sections;
            self.editing = None;
        } else {
            if was_sections {
                self.page_before_results = current_page;
            }
            if self.mode != ViewMode::Editor {
                self.mode = ViewMode::Results;
            }
        }
    }

    /// After a save commits, recompute results from saved values. A row that left the
    /// Non-default filter selects the nearest remaining result, or none when no result remains.
    pub fn refresh_results_after_commit(&mut self, model: &Model) {
        let old_results = self.results.clone();
        let old_selected = self.selected;
        let new_results = model.search(&self.query, self.non_default);
        let mut selected = old_selected.filter(|s| new_results.contains(s));
        if selected.is_none() {
            selected = old_selected
                .and_then(|s| old_results.iter().position(|&e| e == s))
                .and_then(|idx| {
                    if new_results.is_empty() {
                        None
                    } else {
                        Some(new_results[idx.min(new_results.len() - 1)])
                    }
                })
                .or_else(|| new_results.first().copied());
        }
        self.results = new_results;
        self.selected = selected;
        if self.mode == ViewMode::Results
            && let Some(editing) = self.editing
            && !self.results.contains(&editing)
        {
            self.editing = None;
        }
    }

    /// Move the selection by `delta` within the current results. Returns true when it changed.
    pub fn select_delta(&mut self, delta: i32) -> bool {
        if self.results.is_empty() {
            return false;
        }
        let at = self
            .selected
            .and_then(|s| self.results.iter().position(|&i| i == s))
            .unwrap_or(0) as i32;
        let next = (at + delta).clamp(0, self.results.len() as i32 - 1) as usize;
        let entry = self.results[next];
        let changed = self.selected != Some(entry);
        self.selected = Some(entry);
        changed
    }

    pub fn select_entry(&mut self, entry: usize) -> bool {
        if self.selected == Some(entry) {
            return false;
        }
        self.selected = Some(entry);
        true
    }

    /// Open the editor for an entry. Narrow layouts show the editor alone and remember the results
    /// scroll position; desktop keeps the list beside the editor. Returns the new scroll offset.
    pub fn enter_editor(&mut self, entry: usize, narrow: bool, scroll: i32) -> i32 {
        self.selected = Some(entry);
        self.editing = Some(entry);
        if narrow {
            self.saved_results_scroll = scroll;
            self.mode = ViewMode::Editor;
            0
        } else {
            self.mode = ViewMode::Results;
            scroll
        }
    }

    /// Leave the editor. Narrow returns to results at the remembered scroll position; desktop keeps
    /// the current list scroll and shows the selected setting preview.
    pub fn back_to_results(&mut self, narrow: bool, current_scroll: i32) -> i32 {
        self.editing = None;
        self.mode = ViewMode::Results;
        if narrow {
            let at = self.saved_results_scroll;
            self.saved_results_scroll = 0;
            at
        } else {
            current_scroll
        }
    }

    /// The arrow beside Results: clear the query and filter, return to the section page.
    pub fn back_to_sections(&mut self) -> usize {
        self.query.clear();
        self.non_default = false;
        self.editing = None;
        self.mode = ViewMode::Sections;
        self.page_before_results
    }

    pub fn record_draft(&mut self, entry: usize, text: String) {
        self.drafts.insert(entry, text);
    }

    pub fn clear_draft(&mut self, entry: usize) {
        self.drafts.remove(&entry);
    }

    pub fn clear_error(&mut self, entry: usize) {
        self.errors.remove(&entry);
    }

    pub fn unsaved_field_count(&self, entry_count: usize) -> usize {
        self.errors.keys().filter(|&&k| k < entry_count).count()
    }

    pub fn has_draft_diff(&self, model: &Model, entry: usize) -> bool {
        let Some(text) = self.drafts.get(&entry) else {
            return false;
        };
        text.trim() != input_text(&model.saved_value(entry)).trim()
    }
}

/// Text shown in an editable field for a stored value (no unit suffix; booleans use a switch).
pub fn input_text(v: &toml::Value) -> String {
    match v {
        toml::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Count text for the results toolbar.
pub fn results_summary(model: &Model, query: &str, non_default: bool, results: &[usize]) -> String {
    if results.is_empty() {
        return "0 results".into();
    }
    if query.trim().is_empty() && non_default {
        return format!(
            "{} saved {}",
            results.len(),
            if results.len() == 1 {
                "change"
            } else {
                "changes"
            }
        );
    }
    let total = model.search(query, false).len();
    if non_default && total != results.len() {
        return format!("{} of {} matches", results.len(), total);
    }
    let sections: BTreeSet<&str> = results
        .iter()
        .map(|&i| model.entries[i].section.as_str())
        .collect();
    format!(
        "{} {} in {} {}",
        results.len(),
        if results.len() == 1 {
            "result"
        } else {
            "results"
        },
        sections.len(),
        if sections.len() == 1 {
            "section"
        } else {
            "sections"
        }
    )
}

// ---- save, reload and video warnings -------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReloadState {
    Idle,
    Reloading,
    Reloaded,
    Unavailable(String),
}
impl ReloadState {
    pub fn after_commit_attempt(result: std::result::Result<(), String>) -> Self {
        match result {
            Ok(()) => ReloadState::Reloaded,
            Err(e) => ReloadState::Unavailable(e),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SavePhase {
    Saved,
    Saving,
    Unsaved(usize),
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveStatus {
    pub phase: SavePhase,
    pub main: String,
    pub detail: String,
}
impl SaveStatus {
    pub fn is_error(&self) -> bool {
        matches!(self.phase, SavePhase::Unsaved(_) | SavePhase::Failed)
    }
    #[cfg(test)]
    pub fn is_busy(&self) -> bool {
        matches!(self.phase, SavePhase::Saving | SavePhase::Unsaved(_))
    }
}

/// Accurate save status: the database commit and the daemon reload are separate facts.
pub fn save_status(
    unsaved_fields: usize,
    saving: bool,
    last_error: Option<&str>,
    reload: &ReloadState,
) -> SaveStatus {
    if let Some(e) = last_error {
        return SaveStatus {
            phase: SavePhase::Failed,
            main: "Not saved".into(),
            detail: format!("Could not save planor.db: {e}"),
        };
    }
    if unsaved_fields > 0 {
        return SaveStatus {
            phase: SavePhase::Unsaved(unsaved_fields),
            main: if unsaved_fields == 1 {
                "1 unsaved field".into()
            } else {
                format!("{unsaved_fields} unsaved fields")
            },
            detail: if saving {
                "Saving other fields…".into()
            } else {
                String::new()
            },
        };
    }
    if saving {
        return SaveStatus {
            phase: SavePhase::Saving,
            main: "Saving…".into(),
            detail: String::new(),
        };
    }
    let detail = match reload {
        ReloadState::Idle => String::new(),
        ReloadState::Reloading => "Reloading Planor…".into(),
        ReloadState::Reloaded => "Planor reloaded".into(),
        ReloadState::Unavailable(e) => format!("Planor not reloaded: {e}"),
    };
    SaveStatus {
        phase: SavePhase::Saved,
        main: "Saved to planor.db".into(),
        detail,
    }
}

/// Persistent warning shown on the Diagnostics page for desktop video recording.
pub fn diagnostics_video_banner(model: &Model, transient: Option<&str>) -> Option<String> {
    if let Some(t) = transient
        && !t.is_empty()
    {
        return Some(t.to_string());
    }
    let master = model_bool_opt(model, "diagnostics", "enabled").unwrap_or(true);
    let video = model_bool_opt(model, "diagnostics", "video_recorder_enabled").unwrap_or(false);
    if video && master {
        Some(
            "Desktop video recording is on: frames of your screen are being saved in planor.db. \
             Frames can contain private information."
                .into(),
        )
    } else if video && !master {
        Some(
            "Desktop video recording is paused while Enable diagnostics is off. Turning it back on \
             resumes recording frames of your screen into planor.db."
                .into(),
        )
    } else {
        None
    }
}

/// Warning after an immediate desktop-video or master switch change (no confirmation dialog).
/// `new_value` is the value being saved for entry `i`.
pub fn video_warning_for_change(
    model: &Model,
    i: usize,
    new_value: &toml::Value,
) -> Option<String> {
    let e = &model.entries[i];
    if e.section != "diagnostics" {
        return None;
    }
    let on = new_value.as_bool() == Some(true);
    match e.key.as_str() {
        "video_recorder_enabled" if on => Some(
            "Desktop video recording is on: Planor now saves frames of your screen in planor.db. \
             Frames can contain private information."
                .into(),
        ),
        "enabled" if on => {
            let video_saved =
                model_bool_opt(model, "diagnostics", "video_recorder_enabled").unwrap_or(false);
            video_saved.then(|| {
                "Enabling diagnostics resumed desktop video recording because the saved video \
                 preference is On. Frames of your screen are saved in planor.db."
                    .to_string()
            })
        }
        _ => None,
    }
}

pub fn model_bool_opt(model: &Model, section: &str, key: &str) -> Option<bool> {
    let i = model
        .entries
        .iter()
        .position(|e| e.section == section && e.key == key)?;
    model.value(i).as_bool()
}

/// Text for a row's Saved column: saved value, never an uncommitted draft.
pub fn saved_column(model: &Model, i: usize) -> String {
    display_value(&model.entries[i].key, &model.saved_value(i))
}

pub fn default_column(model: &Model, i: usize) -> String {
    display_value(&model.entries[i].key, &model.entries[i].default)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings_model::Model as SettingsModel;
    use std::path::Path;

    fn model(text: &str) -> SettingsModel {
        SettingsModel::from_text(Path::new("planor.db"), text).unwrap()
    }
    fn example() -> SettingsModel {
        SettingsModel::from_text(Path::new("planor.db"), crate::EXAMPLE).unwrap()
    }
    fn idx(m: &SettingsModel, section: &str, key: &str) -> usize {
        m.entries
            .iter()
            .position(|e| e.section == section && e.key == key)
            .unwrap()
    }

    #[test]
    fn narrow_is_below_900_logical_pixels() {
        assert!(is_narrow_logical_width(390));
        assert!(is_narrow_logical_width(899));
        assert!(!is_narrow_logical_width(900));
        assert!(!is_narrow_logical_width(1120));
        assert_eq!(logical_width(780, 192), 390);
        assert_eq!(logical_width(1120, 96), 1120);
    }

    #[test]
    fn cross_section_search_and_non_default_filter_summary() {
        let m = model("[layout]\ndrag_edge_scroll_percent = 12\n");
        let mut b = BrowserState::new();
        b.set_query(&m, "drag".into(), 0);
        assert_eq!(b.mode, ViewMode::Results);
        assert_eq!(b.results.len(), 7);
        assert_eq!(b.page_before_results, 0);
        assert_eq!(
            results_summary(&m, &b.query, b.non_default, &b.results),
            "7 results in 3 sections"
        );
        // Select the edge scroll entry and filter to saved non-default changes.
        let drag = idx(&m, "layout", "drag_edge_scroll_percent");
        b.selected = Some(drag);
        b.set_filter(&m, true, 0);
        assert_eq!(b.selected, Some(drag));
        assert_eq!(
            b.results,
            vec![drag],
            "only saved changes among the matches"
        );
        assert_eq!(
            results_summary(&m, &b.query, b.non_default, &b.results),
            "1 of 7 matches"
        );
        // Clearing the query keeps Non-default and lists all saved changes across sections.
        b.set_query(&m, String::new(), 0);
        assert_eq!(b.mode, ViewMode::Results);
        assert_eq!(b.results, vec![drag]);
        assert_eq!(b.selected, Some(drag));
        b.set_filter(&m, false, 0);
        assert_eq!(
            b.mode,
            ViewMode::Sections,
            "empty query + All returns to the section"
        );
    }

    #[test]
    fn empty_query_non_default_lists_saved_changes_not_drafts() {
        let m = model("[layout]\ngap_px = 8\n");
        let mut b = BrowserState::new();
        b.set_filter(&m, true, 0);
        let gap = idx(&m, "layout", "gap_px");
        assert_eq!(b.mode, ViewMode::Results);
        assert_eq!(b.results, vec![gap]);
        assert_eq!(saved_column(&m, gap), "8 px");
        assert_eq!(default_column(&m, gap), "6 px");
    }

    #[test]
    fn narrow_editor_back_restores_query_filter_selection_scroll_and_draft() {
        let m = model("[layout]\ndrag_edge_scroll_percent = 12\n");
        let mut b = BrowserState::new();
        b.set_query(&m, "drag".into(), 1);
        let drag = idx(&m, "layout", "drag_edge_scroll_percent");
        b.selected = Some(drag);
        b.set_filter(&m, true, 1);
        assert_eq!(b.results, vec![drag]);
        assert_eq!(b.selected, Some(drag));
        // Scroll results down, open the editor, type an invalid draft.
        let results_scroll = 240;
        let editor_scroll = b.enter_editor(drag, true, results_scroll);
        assert_eq!(editor_scroll, 0);
        assert_eq!(b.mode, ViewMode::Editor);
        assert_eq!(b.editing, Some(drag));
        b.record_draft(drag, "45".into());
        b.errors.insert(drag, "range".into());
        // Back to results: everything comes back, the draft is still there and not saved.
        let back = b.back_to_results(true, 0);
        assert_eq!(back, results_scroll);
        assert_eq!(b.mode, ViewMode::Results);
        assert_eq!(b.query, "drag");
        assert!(b.non_default);
        assert_eq!(b.selected, Some(drag));
        assert_eq!(b.results, vec![drag]);
        assert_eq!(b.drafts.get(&drag).map(String::as_str), Some("45"));
        assert_eq!(b.unsaved_field_count(m.entries.len()), 1);
        // Reopening the row keeps the same draft text.
        let editor_scroll = b.enter_editor(drag, true, back);
        assert_eq!(editor_scroll, 0);
        assert_eq!(b.drafts.get(&drag).map(String::as_str), Some("45"));
    }

    #[test]
    fn arrow_beside_results_clears_query_and_returns_to_previous_section() {
        let m = example();
        let mut b = BrowserState::new();
        b.set_query(&m, "drag".into(), 2);
        let page = b.back_to_sections();
        assert_eq!(page, 2);
        assert_eq!(b.mode, ViewMode::Sections);
        assert!(b.query.is_empty());
        assert!(!b.non_default);
    }

    #[test]
    fn selection_steps_and_clamps_within_results() {
        let m = example();
        let mut b = BrowserState::new();
        b.set_query(&m, "drag".into(), 0);
        assert_eq!(b.selected, Some(b.results[0]));
        assert!(b.select_delta(1));
        assert_eq!(b.selected, Some(b.results[1]));
        assert!(b.select_delta(-10), "jumps to the first result");
        assert_eq!(b.selected, Some(b.results[0]));
        assert!(b.select_delta(100), "jumps to the last result");
        assert_eq!(b.selected, Some(*b.results.last().unwrap()));
        assert!(!b.select_delta(1), "clamped at the last result");
    }

    #[test]
    fn draft_diff_compares_against_saved_not_default() {
        let m = model("[layout]\ndrag_edge_scroll_percent = 12\n");
        let drag = idx(&m, "layout", "drag_edge_scroll_percent");
        let mut b = BrowserState::new();
        assert!(!b.has_draft_diff(&m, drag));
        b.record_draft(drag, "12".into());
        assert!(!b.has_draft_diff(&m, drag));
        b.record_draft(drag, "45".into());
        assert!(b.has_draft_diff(&m, drag));
        assert_eq!(input_text(&m.saved_value(drag)), "12");
    }

    #[test]
    fn save_status_separates_db_commit_from_daemon_reload() {
        let saved = save_status(0, false, None, &ReloadState::Idle);
        assert_eq!(saved.phase, SavePhase::Saved);
        assert_eq!(saved.main, "Saved to planor.db");
        assert_eq!(saved.detail, "");

        let saving = save_status(0, true, None, &ReloadState::Idle);
        assert_eq!(saving.phase, SavePhase::Saving);
        assert_eq!(saving.main, "Saving…");
        assert!(saving.is_busy());

        let unsaved = save_status(1, false, None, &ReloadState::Reloaded);
        assert_eq!(unsaved.phase, SavePhase::Unsaved(1));
        assert_eq!(unsaved.main, "1 unsaved field");
        assert!(unsaved.is_error());
        let two = save_status(2, true, None, &ReloadState::Idle);
        assert_eq!(two.main, "2 unsaved fields");
        assert_eq!(two.detail, "Saving other fields…");

        let failed = save_status(0, false, Some("disk full"), &ReloadState::Idle);
        assert_eq!(failed.phase, SavePhase::Failed);
        assert_eq!(failed.main, "Not saved");
        assert!(failed.detail.contains("disk full"));

        // A committed DB write is not a daemon acknowledgement.
        let committed = save_status(0, false, None, &ReloadState::Reloading);
        assert_eq!(committed.main, "Saved to planor.db");
        assert_eq!(committed.detail, "Reloading Planor…");
        let reloaded = save_status(0, false, None, &ReloadState::Reloaded);
        assert_eq!(reloaded.detail, "Planor reloaded");
        let unreachable = save_status(
            0,
            false,
            None,
            &ReloadState::Unavailable("pipe closed".into()),
        );
        assert_eq!(unreachable.main, "Saved to planor.db");
        assert_eq!(unreachable.detail, "Planor not reloaded: pipe closed");
        assert_eq!(
            ReloadState::after_commit_attempt(Ok(())),
            ReloadState::Reloaded
        );
        assert_eq!(
            ReloadState::after_commit_attempt(Err("no daemon".into())),
            ReloadState::Unavailable("no daemon".into())
        );
    }

    #[test]
    fn successful_reset_removes_row_from_non_default_and_selects_nearest_or_none() {
        let p = std::env::temp_dir().join(format!("planor-view-reset-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let _ = crate::db::open_or_create(&p).unwrap();
        crate::db::set_setting(&p, "animation", "drag_opacity", &toml::Value::Float(0.7)).unwrap();
        crate::db::set_setting(&p, "touchpad", "swipe_drag_gain", &toml::Value::Float(8.0))
            .unwrap();
        crate::db::set_setting(
            &p,
            "layout",
            "drag_edge_scroll_percent",
            &toml::Value::Integer(12),
        )
        .unwrap();
        let mut m = SettingsModel::load(&p).expect("temp planor.db");
        let drag = idx(&m, "layout", "drag_edge_scroll_percent");
        let opacity = idx(&m, "animation", "drag_opacity");
        let gain = idx(&m, "touchpad", "swipe_drag_gain");
        let mut b = BrowserState::new();
        b.set_query(&m, "drag".into(), 0);
        b.set_filter(&m, true, 0);
        assert_eq!(b.results, vec![drag, opacity, gain]);
        b.selected = Some(opacity);
        b.editing = Some(opacity);
        // Reset drag_opacity to its 0.85 default and commit it.
        m.set(opacity, toml::Value::Float(0.85)).unwrap();
        m.save().unwrap();
        b.refresh_results_after_commit(&m);
        assert_eq!(
            b.results,
            vec![drag, gain],
            "the reset row left Non-default"
        );
        assert_eq!(
            b.selected,
            Some(gain),
            "nearest remaining result after the removed index"
        );
        assert_eq!(
            b.editing, None,
            "desktop editor closed with the removed row"
        );
        // Removing the last two rows leaves no result and no selection.
        m.set(drag, toml::Value::Integer(10)).unwrap();
        m.save().unwrap();
        b.refresh_results_after_commit(&m);
        assert_eq!(b.results, vec![gain]);
        m.set(gain, toml::Value::Float(7.0)).unwrap();
        m.save().unwrap();
        b.refresh_results_after_commit(&m);
        assert!(b.results.is_empty());
        assert_eq!(b.selected, None);
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(format!("{}-wal", p.display()));
        let _ = std::fs::remove_file(format!("{}-shm", p.display()));
    }

    #[test]
    fn video_toggle_warns_immediately_including_when_master_resumes_saved_video() {
        // Saved video preference is on, master is off.
        let m = model("[diagnostics]\nenabled = false\nvideo_recorder_enabled = true\n");
        let video = idx(&m, "diagnostics", "video_recorder_enabled");
        let master = idx(&m, "diagnostics", "enabled");
        // Turning master on resumes the saved video preference: warning must say so.
        let warn = video_warning_for_change(&m, master, &toml::Value::Boolean(true))
            .expect("resume warning");
        assert!(warn.contains("resumed desktop video recording"), "{warn}");
        assert!(warn.contains("saved video preference"), "{warn}");
        assert!(warn.contains("planor.db"), "{warn}");
        // Master off gives no resume warning.
        assert!(video_warning_for_change(&m, master, &toml::Value::Boolean(false)).is_none());
        // Turning video itself on warns too, and it is immediate (no confirmation function).
        let vwarn = video_warning_for_change(&m, video, &toml::Value::Boolean(true))
            .expect("video warning");
        assert!(vwarn.contains("saves frames of your screen"), "{vwarn}");
        assert!(video_warning_for_change(&m, video, &toml::Value::Boolean(false)).is_none());
        // A non-diagnostics setting never warns.
        let gap = idx(&m, "layout", "gap_px");
        assert!(video_warning_for_change(&m, gap, &toml::Value::Integer(8)).is_none());
        // Persistent page banner reflects paused/active recording and transient warnings.
        let banner = diagnostics_video_banner(&m, None).expect("paused banner");
        assert!(
            banner.contains("paused while Enable diagnostics is off"),
            "{banner}"
        );
        assert_eq!(
            diagnostics_video_banner(&m, Some("transient")),
            Some("transient".into())
        );
        let active = model("[diagnostics]\nenabled = true\nvideo_recorder_enabled = true\n");
        let banner = diagnostics_video_banner(&active, None).expect("active banner");
        assert!(banner.contains("recording is on"), "{banner}");
        assert!(diagnostics_video_banner(&example(), None).is_none());
    }

    #[test]
    fn results_summary_counts_saved_changes_results_and_sections() {
        let m = model("[layout]\ngap_px = 8\npeek_width_px = 60\n");
        assert_eq!(results_summary(&m, "zzzz", false, &[]), "0 results");
        let peek = m.search("peek_enabled", false);
        assert_eq!(peek.len(), 1);
        assert_eq!(
            results_summary(&m, "peek_enabled", false, &peek),
            "1 result in 1 section"
        );
        let peek_all = m.search("peek", false);
        assert_eq!(peek_all.len(), 3, "peek matches 3 layout settings");
        assert_eq!(
            results_summary(&m, "peek", false, &peek_all),
            "3 results in 1 section"
        );
        // Empty query with Non-default lists every saved change.
        let saved = m.search("", true);
        assert_eq!(saved.len(), 2);
        assert_eq!(results_summary(&m, "", true, &saved), "2 saved changes");
        let one = model("[layout]\ngap_px = 8\n");
        let saved = one.search("", true);
        assert_eq!(results_summary(&one, "", true, &saved), "1 saved change");
        // Non-default with a query: report how many of the matches are saved changes. Only when
        // every match is a saved change does it become a plain section summary.
        let mixed = model("[layout]\ngap_px = 8\n");
        let non = mixed.search("peek", true);
        assert_eq!(non.len(), 0);
        let two_of_three = model("[layout]\npeek_enabled = false\npeek_width_px = 60\n");
        let non = two_of_three.search("peek", true);
        assert_eq!(non.len(), 2);
        assert_eq!(
            results_summary(&two_of_three, "peek", true, &non),
            "2 of 3 matches"
        );
        let all_matches = model("[layout]\ngap_px = 8\n");
        let non = all_matches.search("gap", true);
        let total = all_matches.search("gap", false);
        assert_eq!((non.len(), total.len()), (1, 1));
        assert_eq!(
            results_summary(&all_matches, "gap", true, &non),
            "1 result in 1 section",
            "one match and it is non-default: still one result in one section"
        );
    }

    #[test]
    fn save_status_failure_wins_over_unsaved_fields_saving_and_reload() {
        let failed = save_status(2, true, Some("disk full"), &ReloadState::Reloaded);
        assert_eq!(failed.phase, SavePhase::Failed);
        assert_eq!(failed.main, "Not saved");
        assert_eq!(failed.detail, "Could not save planor.db: disk full");
        assert!(failed.is_error());
        assert!(!failed.is_busy(), "a failed write is not still saving");
        // One key is invalid while another key saves: the status stays an unsaved-field error.
        let one = save_status(1, true, None, &ReloadState::Reloading);
        assert_eq!(one.phase, SavePhase::Unsaved(1));
        assert_eq!(one.main, "1 unsaved field");
        assert_eq!(one.detail, "Saving other fields…");
        assert!(one.is_error() && one.is_busy());
        // Saved, committed and idle: neither busy nor an error, whatever the reload state.
        let saved = save_status(0, false, None, &ReloadState::Reloaded);
        assert_eq!(saved.phase, SavePhase::Saved);
        assert_eq!(saved.detail, "Planor reloaded");
        assert!(!saved.is_error() && !saved.is_busy());
    }

    #[test]
    fn select_entry_drafts_and_errors_report_only_their_own_changes() {
        let m = model("[layout]\ngap_px = 8\n");
        let gap = idx(&m, "layout", "gap_px");
        let mut b = BrowserState::new();
        assert!(b.select_entry(gap), "selecting a new entry changes it");
        assert!(
            !b.select_entry(gap),
            "selecting the same entry is no change"
        );
        b.record_draft(gap, "9".into());
        b.errors.insert(gap, "range".into());
        assert_eq!(b.unsaved_field_count(m.entries.len()), 1);
        // A key that is not an entry (for example the rule editor's error slot) is not counted.
        b.errors.insert(m.entries.len() + 7, "rule error".into());
        assert_eq!(b.unsaved_field_count(m.entries.len()), 1);
        b.clear_draft(gap);
        b.clear_error(gap);
        b.clear_error(m.entries.len() + 7);
        assert!(b.drafts.is_empty() && b.errors.is_empty());
        assert_eq!(b.unsaved_field_count(m.entries.len()), 0);
    }

    #[test]
    fn draft_diff_trims_text_against_the_saved_value_never_the_default() {
        let m = model("[layout]\npeek_enabled = false\ngap_px = 8\n");
        let peek = idx(&m, "layout", "peek_enabled");
        let gap = idx(&m, "layout", "gap_px");
        let mut b = BrowserState::new();
        assert!(
            !b.has_draft_diff(&m, peek),
            "no draft is no diff, even when the saved value differs from the default"
        );
        assert_eq!(input_text(&m.saved_value(peek)), "false");
        b.record_draft(peek, " false ".into());
        assert!(!b.has_draft_diff(&m, peek), "whitespace is trimmed");
        b.record_draft(peek, "true".into());
        assert!(
            b.has_draft_diff(&m, peek),
            "the factory default true is a diff from the saved false"
        );
        b.record_draft(gap, " 8 ".into());
        assert!(!b.has_draft_diff(&m, gap));
        assert_eq!(input_text(&toml::Value::Boolean(true)), "true");
        assert_eq!(input_text(&toml::Value::Integer(8)), "8");
        assert_eq!(input_text(&toml::Value::Float(0.85)), "0.85");
        assert_eq!(input_text(&toml::Value::String("spring".into())), "spring");
    }

    #[test]
    fn desktop_editor_keeps_the_sidebar_and_narrow_back_uses_the_remembered_scroll_once() {
        let m = model("[layout]\ngap_px = 8\n");
        let gap = idx(&m, "layout", "gap_px");
        let mut b = BrowserState::new();
        b.set_query(&m, "gap".into(), 0);
        assert_eq!(b.selected, Some(gap), "the first result is selected");
        // Desktop: the list stays beside the editor at its current scroll offset.
        assert_eq!(b.enter_editor(gap, false, 120), 120);
        assert_eq!(b.mode, ViewMode::Results);
        assert_eq!(b.editing, Some(gap));
        assert_eq!(b.saved_results_scroll, 0);
        assert_eq!(b.back_to_results(false, 150), 150);
        assert_eq!(b.mode, ViewMode::Results);
        assert_eq!(b.editing, None);
        // Narrow: the editor is alone, and Back returns the remembered scroll offset once.
        assert_eq!(b.enter_editor(gap, true, 240), 0);
        assert_eq!(b.mode, ViewMode::Editor);
        assert_eq!(b.saved_results_scroll, 240);
        assert_eq!(b.back_to_results(true, 999), 240);
        assert_eq!(b.mode, ViewMode::Results);
        assert_eq!(b.saved_results_scroll, 0);
        assert_eq!(
            b.back_to_results(true, 999),
            0,
            "the saved scroll offset is consumed by the first Back"
        );
        assert_eq!(b.query, "gap");
        assert_eq!(b.selected, Some(gap));
    }

    #[test]
    fn refresh_results_drops_a_selection_that_left_the_results() {
        let m = model("[layout]\ngap_px = 8\ndrag_edge_scroll_percent = 12\n");
        let gap = idx(&m, "layout", "gap_px");
        let drag = idx(&m, "layout", "drag_edge_scroll_percent");
        let mut b = BrowserState::new();
        b.set_query(&m, "drag".into(), 0);
        b.selected = Some(drag);
        // A new query that no longer contains the selected entry selects its first result.
        b.set_query(&m, "gap".into(), 0);
        assert_eq!(b.results, vec![gap]);
        assert_eq!(b.selected, Some(gap));
        // A selection that is still in the results survives a refresh (filter toggle).
        b.set_filter(&m, true, 0);
        assert_eq!(b.results, vec![gap]);
        assert_eq!(b.selected, Some(gap));
    }

    #[test]
    fn refresh_results_after_commit_keeps_a_selection_that_stays_and_closes_a_gone_editor() {
        let p =
            std::env::temp_dir().join(format!("planor-view-commit-{}.toml", std::process::id()));
        std::fs::write(&p, "[layout]\ngap_px = 8\npeek_width_px = 60\n").unwrap();
        let mut m = SettingsModel::load(&p).unwrap();
        let gap = idx(&m, "layout", "gap_px");
        let peek = idx(&m, "layout", "peek_width_px");
        let mut b = BrowserState::new();
        b.set_filter(&m, true, 0);
        assert_eq!(b.results, vec![gap, peek]);
        b.selected = Some(gap);
        b.editing = Some(peek);
        // Reset peek_width_px to its default 48 and commit: the row leaves Non-default.
        m.set(peek, toml::Value::Integer(48)).unwrap();
        m.save().unwrap();
        b.refresh_results_after_commit(&m);
        assert_eq!(b.results, vec![gap]);
        assert_eq!(b.selected, Some(gap), "the kept selection does not move");
        assert_eq!(b.editing, None, "the editor of the removed row closes");
        // An editor on a row that stays open stays attached.
        b.editing = Some(gap);
        b.refresh_results_after_commit(&m);
        assert_eq!(b.selected, Some(gap));
        assert_eq!(b.editing, Some(gap));
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn video_helpers_default_the_master_to_on_and_ignore_empty_notes() {
        // Saved video preference is off: turning the master on resumes nothing, so no warning.
        let off = model("[diagnostics]\nenabled = true\nvideo_recorder_enabled = false\n");
        let master = idx(&off, "diagnostics", "enabled");
        assert_eq!(
            video_warning_for_change(&off, master, &toml::Value::Boolean(true)),
            None
        );
        // Without an `enabled` key the master defaults to On: the banner reports active recording.
        let video_only = model("[diagnostics]\nvideo_recorder_enabled = true\n");
        let banner = diagnostics_video_banner(&video_only, None).expect("recording banner");
        assert!(banner.contains("recording is on"), "{banner}");
        // An empty transient note falls through to the persistent state.
        let paused = model("[diagnostics]\nenabled = false\nvideo_recorder_enabled = true\n");
        assert!(
            diagnostics_video_banner(&paused, Some(""))
                .expect("paused banner")
                .contains("paused")
        );
        // model_bool_opt reads the working value and returns None for missing or non-boolean keys.
        assert_eq!(model_bool_opt(&off, "diagnostics", "enabled"), Some(true));
        assert_eq!(model_bool_opt(&off, "diagnostics", "missing"), None);
        assert_eq!(model_bool_opt(&off, "missing", "enabled"), None);
        assert_eq!(model_bool_opt(&off, "layout", "gap_px"), None);
    }
}
