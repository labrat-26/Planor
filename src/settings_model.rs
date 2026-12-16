//! Settings model shared by the settings window (and the legacy TUI until it is removed): defaults, help
//! text and sections come from the embedded `planor.example.toml`, values from the user's file. Edits are
//! validated by the daemon's own rule (`crate::valid_value`) and saved with comments preserved (`toml_edit`).
use crate::Result;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use toml_edit::DocumentMut;

#[derive(Clone, Debug)]
pub struct Entry {
    pub section: String,
    pub key: String,
    pub default: toml::Value,
    pub help: String,
}

/// Settings model: defaults and help from the embedded example, values from the user's file.
pub struct Model {
    pub path: PathBuf,
    pub doc: DocumentMut,
    pub sections: Vec<String>,
    pub entries: Vec<Entry>,
    /// Validated values last committed to `planor.db` (or the file), one per entry.
    saved_values: Vec<toml::Value>,
    /// Entries whose working value differs from `saved_values` and waits for the debounced save.
    pending: BTreeSet<usize>,
    rules_dirty: bool,
    /// Hidden or saved changes wait for a write. Equals `rules_dirty || !pending.is_empty()`.
    pub dirty: bool,
}

pub(crate) fn comment_lines(prefix: Option<&str>) -> String {
    prefix
        .unwrap_or("")
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with('#'))
        .map(|l| l.trim_start_matches('#').trim())
        .collect::<Vec<_>>()
        .join(" ")
}

fn to_value(item: &toml_edit::Item) -> Option<toml::Value> {
    let v = item.as_value()?;
    let text = format!("v = {}", v.to_string().trim());
    toml::from_str::<toml::Table>(&text).ok()?.remove("v")
}

fn to_edit(v: &toml::Value) -> toml_edit::Item {
    match v {
        toml::Value::Boolean(b) => toml_edit::value(*b),
        toml::Value::Integer(i) => toml_edit::value(*i),
        toml::Value::Float(f) => toml_edit::value(*f),
        toml::Value::String(s) => toml_edit::value(s.as_str()),
        other => toml_edit::value(other.to_string()),
    }
}

impl Model {
    pub fn load(path: &Path) -> Result<Self> {
        let text = if path.extension().and_then(|e| e.to_str()) == Some("db") {
            let conn = crate::db::open_or_create(path)?;
            let val = crate::db::load_config_toml(&conn)?;
            toml::to_string_pretty(&val)?
        } else {
            std::fs::read_to_string(path).unwrap_or_else(|_| crate::EXAMPLE.to_string())
        };
        Self::from_text(path, &text)
    }

    pub fn from_text(path: &Path, user: &str) -> Result<Self> {
        let example: DocumentMut = crate::EXAMPLE.parse()?;
        let doc: DocumentMut = user.parse()?;
        let (mut sections, mut entries) = (vec![], vec![]);
        for (name, item) in example.iter() {
            let Some(table) = item.as_table() else {
                continue;
            }; // [[rules]] is edited in the file
            sections.push(name.to_string());
            let mut first = true;
            for (key, value) in table.iter() {
                let Some(default) = to_value(value) else {
                    continue;
                };
                let mut help = comment_lines(
                    table
                        .key(key)
                        .and_then(|k| k.leaf_decor().prefix())
                        .and_then(|p| p.as_str()),
                );
                if first && help.is_empty() {
                    help = comment_lines(table.decor().suffix().and_then(|p| p.as_str()));
                }
                first = false;
                entries.push(Entry {
                    section: name.to_string(),
                    key: key.to_string(),
                    default,
                    help,
                });
            }
        }
        let saved_values = entries
            .iter()
            .map(|e| read_value(&doc, e))
            .collect::<Vec<_>>();
        Ok(Self {
            path: path.to_path_buf(),
            doc,
            sections,
            entries,
            saved_values,
            pending: BTreeSet::new(),
            rules_dirty: false,
            dirty: false,
        })
    }

    pub fn in_section(&self, section: &str) -> Vec<usize> {
        (0..self.entries.len())
            .filter(|&i| self.entries[i].section == section)
            .collect()
    }

    /// The working value in effect: the latest valid edit when one waits to save, else the saved value.
    pub fn value(&self, i: usize) -> toml::Value {
        read_value(&self.doc, &self.entries[i])
    }

    /// The value last committed to storage. Saved/default comparisons never use an uncommitted draft.
    pub fn saved_value(&self, i: usize) -> toml::Value {
        self.saved_values[i].clone()
    }

    /// True when the saved (not draft) value differs from the factory default.
    pub fn is_saved_non_default(&self, i: usize) -> bool {
        self.saved_values[i] != self.entries[i].default
    }

    #[cfg(test)]
    pub fn is_pending(&self, i: usize) -> bool {
        self.pending.contains(&i)
    }

    #[cfg(test)]
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    fn refresh_dirty(&mut self) {
        self.dirty = self.rules_dirty || !self.pending.is_empty();
    }

    fn write_value(&mut self, i: usize, v: &toml::Value) -> std::result::Result<(), String> {
        let e = self.entries[i].clone();
        if self
            .doc
            .get(&e.section)
            .and_then(|t| t.as_table())
            .is_none()
        {
            self.doc.insert(&e.section, toml_edit::table());
        }
        let table = self.doc[&e.section].as_table_mut().ok_or("not a table")?;
        // Keep the comment above the key when it already exists.
        match table.get_mut(&e.key).and_then(|it| it.as_value_mut()) {
            Some(slot) => {
                let decor = slot.decor().clone();
                *slot = to_edit(v).into_value().map_err(|_| "bad value")?;
                *slot.decor_mut() = decor;
            }
            None => {
                table.insert(&e.key, to_edit(v));
            }
        }
        Ok(())
    }

    /// Cancel a pending save for one key and put its saved value back in the working document.
    /// Other pending keys keep their edits. Returns true when a pending edit was cancelled.
    pub fn reject_draft(&mut self, i: usize) -> bool {
        if !self.pending.remove(&i) {
            return false;
        }
        let saved = self.saved_values[i].clone();
        let _ = self.write_value(i, &saved);
        self.refresh_dirty();
        true
    }

    /// Discard the draft for one key: restore its last saved value (Esc / Restore).
    pub fn restore_saved(&mut self, i: usize) -> bool {
        self.reject_draft(i)
    }

    pub fn set(&mut self, i: usize, v: toml::Value) -> std::result::Result<(), String> {
        let e = self.entries[i].clone();
        // An integer typed for a decimal setting is fine (2 -> 2.0).
        let v = match (&e.default, v) {
            (toml::Value::Float(_), toml::Value::Integer(n)) => toml::Value::Float(n as f64),
            (_, v) => v,
        };
        if !crate::valid_value(&e.key, &e.default, &v) {
            return Err(match crate::choices(&e.key) {
                Some(c) => format!("Choose one of: {}.", c.join(", ")),
                None if e.key.ends_with("_color") => "Enter a colour like #3B82F6.".to_string(),
                None => match &e.default {
                    toml::Value::Integer(_) => format!(
                        "Enter a whole number from {}.",
                        range_hint(&e).replace(" %", "")
                    ),
                    toml::Value::Float(_) => {
                        format!("Enter a number ({}).", range_hint(&e))
                    }
                    _ => format!("Enter a value ({}).", range_hint(&e)),
                },
            });
        }
        // Going back to the saved value cancels any pending edit for this key without dirtying it.
        if self.saved_values[i] == v {
            if self.pending.remove(&i) {
                self.write_value(i, &v)?;
            } else if self.value(i) != v {
                self.write_value(i, &v)?;
            }
            self.refresh_dirty();
            return Ok(());
        }
        if self.value(i) == v && self.pending.contains(&i) {
            return Ok(());
        }
        self.write_value(i, &v)?;
        self.pending.insert(i);
        self.refresh_dirty();
        Ok(())
    }

    /// Parse typed text for setting `i` (quotes optional for words).
    pub fn parse_input(&self, i: usize, text: &str) -> std::result::Result<toml::Value, String> {
        let t = text.trim();
        Ok(match &self.entries[i].default {
            toml::Value::Boolean(_) => match t.to_ascii_lowercase().as_str() {
                "true" | "yes" | "on" | "1" => toml::Value::Boolean(true),
                "false" | "no" | "off" | "0" => toml::Value::Boolean(false),
                _ => return Err("type yes or no".into()),
            },
            toml::Value::Integer(_) => {
                toml::Value::Integer(t.parse().map_err(|_| "type a whole number")?)
            }
            toml::Value::Float(_) => toml::Value::Float(t.parse().map_err(|_| "type a number")?),
            _ => toml::Value::String(t.trim_matches('"').to_string()),
        })
    }

    /// The value `step` would set: one notch up (+1) or down (-1) for a number, the next word of a choice,
    /// the opposite of a yes/no. Does not change anything.
    pub fn stepped(&self, i: usize, dir: i64) -> std::result::Result<toml::Value, String> {
        let e = &self.entries[i];
        Ok(match (self.value(i), crate::choices(&e.key)) {
            (toml::Value::Boolean(b), _) => toml::Value::Boolean(!b),
            (toml::Value::Integer(n), _) => {
                let unit = if n.abs() >= 1000 {
                    100
                } else if n.abs() >= 100 {
                    10
                } else {
                    1
                };
                let max = crate::int_max(e.key.as_str());
                toml::Value::Integer((n + dir * unit).clamp(0, max))
            }
            (toml::Value::Float(f), _) => {
                let unit = if f <= 1. { 0.05 } else { 0.5 };
                toml::Value::Float((((f + dir as f64 * unit) * 100.).round() / 100.).max(0.05))
            }
            (toml::Value::String(s), Some(c)) => {
                let at = c.iter().position(|x| *x == s).unwrap_or(0) as i64;
                toml::Value::String(c[(at + dir).rem_euclid(c.len() as i64) as usize].to_string())
            }
            _ => return Err("type a new value with Enter".into()),
        })
    }

    pub fn save(&mut self) -> Result<()> {
        if self.path.extension().and_then(|e| e.to_str()) == Some("db") {
            let val: toml::Value = toml::from_str(&self.doc.to_string())?;
            crate::db::save_config_toml(&self.path, &val)?;
        } else {
            if let Some(dir) = self.path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(&self.path, self.doc.to_string())?;
        }
        self.saved_values = (0..self.entries.len()).map(|i| self.value(i)).collect();
        self.pending.clear();
        self.rules_dirty = false;
        self.dirty = false;
        Ok(())
    }
}

/// Reads one entry from a document, falling back to its default when absent or invalid.
fn read_value(doc: &DocumentMut, e: &Entry) -> toml::Value {
    doc.get(&e.section)
        .and_then(|t| t.get(&e.key))
        .and_then(to_value)
        .filter(|v| crate::valid_value(&e.key, &e.default, v))
        .unwrap_or_else(|| e.default.clone())
}

pub(crate) fn range_hint(e: &Entry) -> &'static str {
    match &e.default {
        toml::Value::Integer(_) if e.key == "drag_edge_scroll_percent" => "0 to 40 %",
        toml::Value::Integer(_) if e.key == "hold_preview_ms" => "0 to 10000 ms",
        toml::Value::Integer(_) => "0 to 100000",
        toml::Value::Float(_) if e.key == "default_tile_share" => "above 0, at most 1",
        toml::Value::Float(_) if e.key == "drag_opacity" => "0.2 to 1.0",
        toml::Value::Float(_) => "above 0",
        _ => "text",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleMatch {
    Process,
    Class,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleAction {
    Ignore,
    Float,
    Tile,
}
/// One `[[rules]]` row: a window is matched by process name or window class.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub matcher: RuleMatch,
    pub value: String,
    pub action: RuleAction,
}
impl RuleAction {
    pub const ALL: [RuleAction; 3] = [RuleAction::Ignore, RuleAction::Float, RuleAction::Tile];
    pub fn word(self) -> &'static str {
        match self {
            RuleAction::Ignore => "ignore",
            RuleAction::Float => "float",
            RuleAction::Tile => "tile",
        }
    }
}
impl RuleMatch {
    pub fn key(self) -> &'static str {
        match self {
            RuleMatch::Process => "process",
            RuleMatch::Class => "class",
        }
    }
}

/// Whether `s` is a hotkey the daemon can bind (the grammar of `input::bindings`): any of `Alt`, `Ctrl`,
/// `Shift`, `Win`, plus exactly one key: `Left`, `Up`, `Right`, `Down`, `Backspace`, `[`, `]` or one character.
pub fn hotkey_valid(s: &str) -> bool {
    let mut keys = 0;
    for token in s.split('+') {
        match token.to_ascii_uppercase().as_str() {
            "ALT" | "CTRL" | "SHIFT" | "WIN" => (),
            "LEFT" | "UP" | "RIGHT" | "DOWN" | "BACKSPACE" => keys += 1,
            t if t.chars().count() == 1 && t != "+" => keys += 1,
            _ => return false,
        }
    }
    keys == 1
}

impl Model {
    /// Re-read the file, dropping the in-memory document: a save then starts from what is on disk, so a
    /// hand edit made while the window was open is kept.
    pub fn reload_from_disk(&mut self) -> Result<()> {
        let text = if self.path.extension().and_then(|e| e.to_str()) == Some("db") {
            let conn = crate::db::open_or_create(&self.path)?;
            let val = crate::db::load_config_toml(&conn)?;
            toml::to_string_pretty(&val)?
        } else {
            std::fs::read_to_string(&self.path)?
        };
        self.doc = text.parse()?;
        self.saved_values = self
            .entries
            .iter()
            .map(|e| read_value(&self.doc, e))
            .collect();
        self.pending.clear();
        self.rules_dirty = false;
        self.dirty = false;
        Ok(())
    }

    /// `Some(message)` when the file exists but cannot be opened/parsed.
    pub fn load_error(path: &Path) -> Option<String> {
        if path.extension().and_then(|e| e.to_str()) == Some("db") {
            return crate::db::open_or_create(path).err().map(|e| e.to_string());
        }
        let text = std::fs::read_to_string(path).ok()?;
        text.parse::<DocumentMut>().err().map(|e| e.to_string())
    }

    fn rule_from(t: &toml_edit::Table) -> Option<Rule> {
        let action = match t.get("action")?.as_str()? {
            "ignore" => RuleAction::Ignore,
            "float" => RuleAction::Float,
            "tile" => RuleAction::Tile,
            _ => return None,
        };
        let (matcher, value) = match (
            t.get("process").and_then(|v| v.as_str()),
            t.get("class").and_then(|v| v.as_str()),
        ) {
            (Some(p), _) => (RuleMatch::Process, p),
            (None, Some(c)) => (RuleMatch::Class, c),
            _ => return None,
        };
        Some(Rule {
            matcher,
            value: value.to_string(),
            action,
        })
    }

    /// The rule rows in effect, each with the table it came from. A file with no `rules` key gets the example's
    /// rules (that is what the daemon uses then); `rules = []` means none.
    fn existing_rows(&self) -> Vec<(Rule, toml_edit::Table)> {
        let from = |doc: &DocumentMut| -> Vec<(Rule, toml_edit::Table)> {
            doc.get("rules")
                .and_then(|r| r.as_array_of_tables())
                .map(|rows| {
                    rows.iter()
                        .filter_map(|t| Self::rule_from(t).map(|r| (r, t.clone())))
                        .collect()
                })
                .unwrap_or_default()
        };
        match self.doc.get("rules") {
            Some(_) => from(&self.doc),
            None => crate::EXAMPLE
                .parse::<DocumentMut>()
                .map(|d| from(&d))
                .unwrap_or_default(),
        }
    }

    /// The `[[rules]]` rows the daemon would accept.
    pub fn rules(&self) -> Vec<Rule> {
        self.existing_rows().into_iter().map(|(r, _)| r).collect()
    }

    /// Replace the rules. A row that is still there keeps its table (so a rule matching both a process and a class
    /// keeps both, and comments and other keys survive); no rules at all is written as `rules = []`.
    pub fn set_rules(&mut self, rules: &[Rule]) -> std::result::Result<(), String> {
        if rules.iter().any(|r| r.value.trim().is_empty()) {
            return Err("a rule needs a process or class name".into());
        }
        if self.rules() == rules {
            return Ok(());
        }
        let prefix = self
            .doc
            .get("rules")
            .and_then(|r| r.as_array_of_tables())
            .and_then(|a| a.iter().next())
            .and_then(|t| t.decor().prefix().cloned());
        let mut old: Vec<Option<(Rule, toml_edit::Table)>> =
            self.existing_rows().into_iter().map(Some).collect();
        let mut rows = toml_edit::ArrayOfTables::new();
        for (n, r) in rules.iter().enumerate() {
            let reuse = old.iter().position(|o| {
                o.as_ref()
                    .is_some_and(|(or, _)| or.matcher == r.matcher && or.value == r.value.trim())
            });
            let table = match reuse.and_then(|at| old[at].take()) {
                Some((_, mut t)) => {
                    t["action"] = toml_edit::value(r.action.word());
                    t
                }
                None => {
                    let mut t = toml_edit::Table::new();
                    t.insert(r.matcher.key(), toml_edit::value(r.value.trim()));
                    t.insert("action", toml_edit::value(r.action.word()));
                    if n == 0
                        && let Some(p) = &prefix
                    {
                        t.decor_mut().set_prefix(p.clone());
                    }
                    t
                }
            };
            rows.push(table);
        }
        if rows.is_empty() {
            self.doc.insert(
                "rules",
                toml_edit::Item::Value(toml_edit::Value::Array(toml_edit::Array::new())),
            );
        } else {
            self.doc
                .insert("rules", toml_edit::Item::ArrayOfTables(rows));
        }
        self.rules_dirty = true;
        self.refresh_dirty();
        Ok(())
    }

    /// Search labels and keys across every section. Rules, Notes and Install are dedicated pages,
    /// so only scalar entries appear. With an empty query, Non-default lists every saved change.
    pub fn search(&self, query: &str, non_default: bool) -> Vec<usize> {
        let tokens: Vec<String> = query.split_whitespace().map(|t| t.to_lowercase()).collect();
        (0..self.entries.len())
            .filter(|&i| {
                let e = &self.entries[i];
                if non_default && !self.is_saved_non_default(i) {
                    return false;
                }
                if tokens.is_empty() {
                    return true;
                }
                let label = label_for(&e.key).to_lowercase();
                let key = e.key.to_lowercase();
                tokens.iter().all(|t| label.contains(t) || key.contains(t))
            })
            .collect()
    }
}

/// "gap_px" -> "Gap (px)", "focused_color" -> "Focused color".
pub fn label_for(key: &str) -> String {
    let (base, unit) = [
        ("_px", " (px)"),
        ("_ms", " (ms)"),
        ("_percent", " (%)"),
        ("_mb", " (MB)"),
    ]
    .iter()
    .find_map(|(suffix, unit)| key.strip_suffix(suffix).map(|b| (b, *unit)))
    .unwrap_or((key, ""));
    let mut text = base.replace('_', " ");
    if let Some(first) = text.get(..1) {
        text = first.to_uppercase() + &text[1..];
    }
    text + unit
}

/// Unit suffix shown beside a value in Saved/Default comparisons.
pub fn unit_for(key: &str) -> &'static str {
    if key.ends_with("_percent") {
        "%"
    } else if key.ends_with("_px") {
        " px"
    } else if key.ends_with("_ms") {
        " ms"
    } else if key.ends_with("_mb") {
        " MB"
    } else {
        ""
    }
}

/// Display text for a value in the result list and editor comparisons ("On", "12%", "0.85").
pub fn display_value(key: &str, v: &toml::Value) -> String {
    match v {
        toml::Value::Boolean(b) => if *b { "On" } else { "Off" }.to_string(),
        toml::Value::Integer(n) => format!("{n}{}", unit_for(key)),
        toml::Value::Float(f) => {
            let n = if f.fract() == 0.0 {
                format!("{f:.1}")
            } else {
                format!("{f}")
            };
            format!("{n}{}", unit_for(key))
        }
        toml::Value::String(s) => s.clone(),
        other => format!("{other}{}", unit_for(key)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model() -> Model {
        Model::from_text(Path::new("planor.toml"), crate::EXAMPLE).unwrap()
    }
    fn idx(m: &Model, s: &str, k: &str) -> usize {
        m.entries
            .iter()
            .position(|e| e.section == s && e.key == k)
            .unwrap()
    }
    fn temp(name: &str, text: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("planor-{name}-{}.toml", std::process::id()));
        std::fs::write(&p, text).unwrap();
        p
    }

    #[test]
    fn drag_axis_lock_is_listed_and_on_by_default() {
        let m = model();
        let i = idx(&m, "touchpad", "drag_axis_lock");
        assert_eq!(m.value(i), toml::Value::Boolean(true));
        assert!(!m.entries[i].help.is_empty());
    }

    #[test]
    fn loads_every_section_and_key_of_the_example_with_help() {
        let m = model();
        for s in [
            "layout",
            "borders",
            "animation",
            "touchpad",
            "mouse",
            "diagnostics",
            "hotkeys",
        ] {
            assert!(
                m.sections.contains(&s.to_string()),
                "section {s}: {:?}",
                m.sections
            );
        }
        assert!(
            !m.sections.contains(&"rules".to_string()),
            "[[rules]] has its own editor"
        );
    }

    #[test]
    fn edits_are_validated_like_the_daemon_and_saved_with_comments() {
        let mut m = model();
        let gap = idx(&m, "layout", "gap_px");
        assert!(m.set(gap, toml::Value::Integer(-4)).is_err());
        assert!(m.set(gap, toml::Value::String("wide".into())).is_err());
        m.set(gap, toml::Value::Integer(10)).unwrap();
        let share = idx(&m, "layout", "default_tile_share");
        assert!(
            m.set(share, toml::Value::Float(1.5)).is_err(),
            "share is at most 1"
        );
        let colour = idx(&m, "borders", "focused_color");
        assert!(m.set(colour, toml::Value::String("blue".into())).is_err());
        m.set(colour, toml::Value::String("#112233".into()))
            .unwrap();
        let curve = idx(&m, "animation", "curve");
        let next = m.stepped(curve, 1).unwrap();
        m.set(curve, next).unwrap();
        assert_eq!(m.value(curve), toml::Value::String("spring".into()));
        let inertia = idx(&m, "touchpad", "swipe_inertia");
        let flipped = m.stepped(inertia, 1).unwrap();
        m.set(inertia, flipped).unwrap();
        assert_eq!(m.value(inertia), toml::Value::Boolean(false));
        let gain = idx(&m, "touchpad", "swipe_scroll_gain");
        m.set(gain, toml::Value::Integer(3)).unwrap();
        assert_eq!(
            m.value(gain),
            toml::Value::Float(3.0),
            "an integer typed for a decimal setting"
        );
        assert!(m.dirty);
        let text = m.doc.to_string();
        assert!(text.contains("gap_px = 10"));
        assert!(text.contains("focused_color = \"#112233\""));
        assert!(
            text.contains("# A new window opens on the monitor under the mouse cursor."),
            "comments kept"
        );
        let cfg = crate::parse(&text).unwrap();
        assert_eq!(cfg["layout"]["gap_px"].as_integer(), Some(10));
        assert_eq!(cfg["animation"]["curve"].as_str(), Some("spring"));
        assert_eq!(cfg["touchpad"]["swipe_inertia"].as_bool(), Some(false));
        let default = m.entries[gap].default.clone();
        m.set(gap, default).unwrap();
        assert_eq!(m.value(gap), toml::Value::Integer(6));
    }

    #[test]
    fn a_user_file_with_only_a_few_keys_and_an_invalid_one() {
        let m = Model::from_text(
            Path::new("p.toml"),
            "[layout]\ngap_px = 12\ndrag_edge_scroll_percent = -3\n",
        )
        .unwrap();
        assert_eq!(
            m.value(idx(&m, "layout", "gap_px")),
            toml::Value::Integer(12)
        );
        assert_eq!(
            m.value(idx(&m, "layout", "drag_edge_scroll_percent")),
            toml::Value::Integer(10),
            "invalid -> default"
        );
        assert_eq!(
            m.value(idx(&m, "borders", "width_px")),
            toml::Value::Integer(2),
            "missing -> default"
        );
    }

    #[test]
    fn stepped_previews_without_changing_anything() {
        let m = model();
        let (gap, share, curve) = (
            idx(&m, "layout", "gap_px"),
            idx(&m, "layout", "default_tile_share"),
            idx(&m, "animation", "curve"),
        );
        assert_eq!(m.stepped(gap, 1).unwrap(), toml::Value::Integer(7));
        assert_eq!(m.stepped(gap, -1).unwrap(), toml::Value::Integer(5));
        assert_eq!(m.stepped(share, 1).unwrap(), toml::Value::Float(0.55));
        assert_eq!(
            m.stepped(curve, 1).unwrap(),
            toml::Value::String("spring".into())
        );
        assert_eq!(m.value(gap), toml::Value::Integer(6));
        assert!(!m.dirty);
    }
    #[test]
    fn hotkey_valid_accepts_all_example_hotkeys() {
        let cfg: toml::Value = toml::from_str(crate::EXAMPLE).unwrap();
        for (name, v) in cfg["hotkeys"].as_table().unwrap() {
            assert!(hotkey_valid(v.as_str().unwrap()), "{name} = {v}");
        }
    }

    #[test]
    fn hotkey_valid_rejects() {
        for bad in ["", "Alt+", "Foo+A", "Alt+Left+Right", "Alt", "+A", "Alt++"] {
            assert!(!hotkey_valid(bad), "{bad:?}");
        }
        for good in ["alt+shift+s", "Win+Ctrl+]", "Left", "Ctrl+Alt+Backspace"] {
            assert!(hotkey_valid(good), "{good:?}");
        }
    }

    #[test]
    fn rules_round_trip_preserves_comments() {
        let text = format!("{}\n# my own note\n", crate::EXAMPLE);
        let mut m = Model::from_text(Path::new("planor.toml"), &text).unwrap();
        assert_eq!(
            m.rules(),
            vec![Rule {
                matcher: RuleMatch::Process,
                value: "Taskmgr.exe".into(),
                action: RuleAction::Ignore
            }]
        );
        let mut rules = m.rules();
        rules.push(Rule {
            matcher: RuleMatch::Class,
            value: "Shell_Dialog".into(),
            action: RuleAction::Float,
        });
        m.set_rules(&rules).unwrap();
        let out = m.doc.to_string();
        assert!(out.contains("# A new window opens on the monitor under the mouse cursor."));
        assert!(out.contains("# my own note"));
        let cfg = crate::parse(&out).unwrap();
        let parsed = cfg["rules"].as_array().unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[1]["class"].as_str(), Some("Shell_Dialog"));
        assert_eq!(parsed[1]["action"].as_str(), Some("float"));
        assert!(
            m.set_rules(&[Rule {
                matcher: RuleMatch::Process,
                value: "  ".into(),
                action: RuleAction::Tile
            }])
            .is_err()
        );
    }

    #[test]
    fn rules_with_both_keys_survive_other_edits() {
        let text = "[[rules]]\nprocess = \"Code.exe\"\nclass = \"#32770\"\naction = \"float\"\n";
        let mut m = Model::from_text(Path::new("planor.toml"), text).unwrap();
        let mut rules = m.rules();
        assert_eq!(rules.len(), 1);
        rules.push(Rule {
            matcher: RuleMatch::Process,
            value: "Calc.exe".into(),
            action: RuleAction::Ignore,
        });
        m.set_rules(&rules).unwrap();
        let cfg = crate::parse(&m.doc.to_string()).unwrap();
        let rows = cfg["rules"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0]["class"].as_str(),
            Some("#32770"),
            "the class half of the match is kept: {rows:?}"
        );
        assert_eq!(rows[0]["process"].as_str(), Some("Code.exe"));
        assert_eq!(rows[1]["process"].as_str(), Some("Calc.exe"));
    }

    #[test]
    fn changing_an_action_keeps_the_rows_other_keys_and_comments() {
        let text = "[[rules]]\n# keep me\nprocess = \"Code.exe\"\nclass = \"#32770\"\naction = \"float\"\n";
        let mut m = Model::from_text(Path::new("planor.toml"), text).unwrap();
        let mut rules = m.rules();
        rules[0].action = RuleAction::Tile;
        m.set_rules(&rules).unwrap();
        let out = m.doc.to_string();
        assert!(
            out.contains("# keep me")
                && out.contains("class = \"#32770\"")
                && out.contains("action = \"tile\""),
            "{out}"
        );
    }

    #[test]
    fn removing_every_rule_writes_an_empty_list() {
        let mut m = model();
        assert_eq!(m.rules().len(), 1);
        m.set_rules(&[]).unwrap();
        let out = m.doc.to_string();
        assert!(out.contains("rules = []"), "{out}");
        assert_eq!(
            crate::parse(&out).unwrap()["rules"]
                .as_array()
                .unwrap()
                .len(),
            0,
            "the daemon sees no rules, not the defaults"
        );
        let again = Model::from_text(Path::new("planor.toml"), &out).unwrap();
        assert!(again.rules().is_empty());
    }

    #[test]
    fn a_file_without_rules_shows_the_default_rules_in_effect() {
        let mut m = Model::from_text(Path::new("planor.toml"), "[layout]\ngap_px = 6\n").unwrap();
        assert_eq!(
            m.rules(),
            vec![Rule {
                matcher: RuleMatch::Process,
                value: "Taskmgr.exe".into(),
                action: RuleAction::Ignore
            }]
        );
        let mut rules = m.rules();
        rules.push(Rule {
            matcher: RuleMatch::Class,
            value: "Foo".into(),
            action: RuleAction::Float,
        });
        m.set_rules(&rules).unwrap();
        assert_eq!(
            crate::parse(&m.doc.to_string()).unwrap()["rules"]
                .as_array()
                .unwrap()
                .len(),
            2,
            "the default rule is kept, not silently dropped"
        );
    }
    #[test]
    fn load_error_reports_invalid_toml() {
        let bad = temp("bad", "[layout\ngap_px = ");
        assert!(Model::load_error(&bad).is_some());
        assert!(Model::load(&bad).is_err());
        let good = temp("good", "[layout]\ngap_px = 7\n");
        assert!(Model::load_error(&good).is_none());
        assert!(
            Model::load_error(Path::new("Z:/definitely/missing.toml")).is_none(),
            "missing is not an error"
        );
    }

    #[test]
    fn reload_from_disk_sees_external_edit() {
        let p = temp("reload", "[layout]\ngap_px = 7\n");
        let mut m = Model::load(&p).unwrap();
        let gap = idx(&m, "layout", "gap_px");
        assert_eq!(m.value(gap), toml::Value::Integer(7));
        std::fs::write(&p, "[layout]\ngap_px = 9\n").unwrap();
        m.reload_from_disk().unwrap();
        assert_eq!(m.value(gap), toml::Value::Integer(9));
        assert!(!m.dirty);
    }

    /// Typing "4" then "5" toward invalid 45%: the valid prefix 4 must never commit.
    #[test]
    fn invalid_later_value_cancels_the_pending_valid_prefix_for_that_key_only() {
        let p = temp("draft-guard", "[layout]\ndrag_edge_scroll_percent = 12\n");
        let mut m = Model::load(&p).unwrap();
        let drag = idx(&m, "layout", "drag_edge_scroll_percent");
        let width = idx(&m, "borders", "width_px");
        // "4" parses and waits to save; an unrelated key also waits.
        let v4 = m.parse_input(drag, "4").unwrap();
        m.set(drag, v4).unwrap();
        m.set(width, toml::Value::Integer(4)).unwrap();
        assert!(m.is_pending(drag) && m.is_pending(width));
        assert_eq!(m.pending_count(), 2);
        assert_eq!(m.value(drag), toml::Value::Integer(4));
        assert_eq!(m.saved_value(drag), toml::Value::Integer(12));
        // "45" is invalid: reject_draft cancels drag only, width stays pending.
        assert!(m.set(drag, toml::Value::Integer(45)).is_err());
        assert!(m.reject_draft(drag));
        assert_eq!(m.value(drag), toml::Value::Integer(12));
        assert_eq!(m.saved_value(drag), toml::Value::Integer(12));
        assert!(!m.is_pending(drag));
        assert!(m.is_pending(width), "unrelated key save continues");
        assert!(m.dirty);
        m.save().unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(
            text.contains("drag_edge_scroll_percent = 12"),
            "the invalid draft's valid prefix was not written: {text}"
        );
        assert!(
            text.contains("width_px = 4"),
            "the unrelated key still saved: {text}"
        );
        assert_eq!(m.saved_value(width), toml::Value::Integer(4));
        assert!(!m.dirty);
    }

    #[test]
    fn saved_comparison_ignores_an_uncommitted_draft_and_restore_returns_saved() {
        let p = temp(
            "saved-vs-draft",
            "[layout]\ndrag_edge_scroll_percent = 12\n",
        );
        let mut m = Model::load(&p).unwrap();
        let drag = idx(&m, "layout", "drag_edge_scroll_percent");
        assert!(m.is_saved_non_default(drag));
        m.set(drag, toml::Value::Integer(20)).unwrap();
        assert_eq!(m.saved_value(drag), toml::Value::Integer(12));
        assert!(m.is_saved_non_default(drag));
        assert!(m.restore_saved(drag));
        assert_eq!(m.value(drag), toml::Value::Integer(12));
        assert!(!m.dirty);
        // Reset to the factory default then save: it is no longer non-default.
        m.set(drag, toml::Value::Integer(10)).unwrap();
        m.save().unwrap();
        assert!(!m.is_saved_non_default(drag));
        assert_eq!(m.saved_value(drag), toml::Value::Integer(10));
    }

    #[test]
    fn search_matches_labels_and_keys_across_sections_and_filters_non_default() {
        let m = model();
        let hits = m.search("drag", false);
        let keys: Vec<&str> = hits.iter().map(|&i| m.entries[i].key.as_str()).collect();
        assert_eq!(hits.len(), 7, "example 'drag' matches: {keys:?}");
        for k in [
            "drag_edge_scroll_percent",
            "drag_stack_modifier",
            "drag_reflow",
            "drag_opacity",
            "swipe_drag_gain",
            "drag_axis_lock",
            "swipe_drag_accel",
        ] {
            assert!(keys.contains(&k), "{k} missing from {keys:?}");
        }
        let sections: std::collections::BTreeSet<&str> = hits
            .iter()
            .map(|&i| m.entries[i].section.as_str())
            .collect();
        assert_eq!(sections.len(), 3);
        assert!(
            m.search("gap px", false)
                .iter()
                .any(|&i| m.entries[i].key == "gap_px")
        );
        assert!(m.search("zzzz", false).is_empty());
        // Empty query + Non-default shows only saved changes, never defaults or drafts.
        let p = temp(
            "search-nondefault",
            "[layout]\ngap_px = 8\n\n[animation]\ndrag_opacity = 0.7\n",
        );
        let mut m = Model::load(&p).unwrap();
        let non = m.search("", true);
        let keys: Vec<&str> = non.iter().map(|&i| m.entries[i].key.as_str()).collect();
        assert!(
            keys.contains(&"gap_px") && keys.contains(&"drag_opacity"),
            "{keys:?}"
        );
        assert!(!keys.contains(&"peek_width_px"));
        let opacity = idx(&m, "animation", "drag_opacity");
        m.set(opacity, toml::Value::Float(0.85)).unwrap(); // uncommitted draft back to default
        assert!(
            m.search("", true).iter().any(|&i| i == opacity),
            "saved 0.7 stays non-default until the save commits"
        );
        m.save().unwrap();
        assert!(!m.search("", true).iter().any(|&i| i == opacity));
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn display_values_use_units_and_on_off_words() {
        assert_eq!(display_value("gap_px", &toml::Value::Integer(8)), "8 px");
        assert_eq!(
            display_value("drag_edge_scroll_percent", &toml::Value::Integer(12)),
            "12%"
        );
        assert_eq!(
            display_value("hold_preview_ms", &toml::Value::Integer(0)),
            "0 ms"
        );
        assert_eq!(
            display_value("max_db_mb", &toml::Value::Integer(2048)),
            "2048 MB"
        );
        assert_eq!(
            display_value("drag_opacity", &toml::Value::Float(0.85)),
            "0.85"
        );
        assert_eq!(
            display_value("swipe_drag_gain", &toml::Value::Float(7.0)),
            "7.0"
        );
        assert_eq!(
            display_value("peek_enabled", &toml::Value::Boolean(true)),
            "On"
        );
        assert_eq!(
            display_value("peek_enabled", &toml::Value::Boolean(false)),
            "Off"
        );
        assert_eq!(
            display_value("curve", &toml::Value::String("spring".into())),
            "spring"
        );
        assert_eq!(label_for("gap_px"), "Gap (px)");
        assert_eq!(label_for("focused_color"), "Focused color");
    }

    #[test]
    fn stepped_clamps_numbers_and_wraps_choices() {
        let mut m = model();
        let gap = idx(&m, "layout", "gap_px");
        let hold = idx(&m, "animation", "hold_preview_ms");
        let gain = idx(&m, "touchpad", "swipe_drag_gain");
        let opacity = idx(&m, "animation", "drag_opacity");
        let curve = idx(&m, "animation", "curve");
        let color = idx(&m, "borders", "focused_color");
        // A whole number steps by one below 100, by 10 below 1000 and stays inside 0..=max.
        assert_eq!(m.stepped(gap, 1).unwrap(), toml::Value::Integer(7));
        m.set(gap, toml::Value::Integer(0)).unwrap();
        assert_eq!(
            m.stepped(gap, -1).unwrap(),
            toml::Value::Integer(0),
            "a whole number never steps below zero"
        );
        m.set(hold, toml::Value::Integer(500)).unwrap();
        assert_eq!(
            m.stepped(hold, 1).unwrap(),
            toml::Value::Integer(510),
            "hundreds step by ten"
        );
        m.set(hold, toml::Value::Integer(10000)).unwrap();
        assert_eq!(
            m.stepped(hold, 1).unwrap(),
            toml::Value::Integer(10000),
            "capped at the setting maximum"
        );
        // Decimals step by 0.05 at or below 1 and by 0.5 above 1, never below 0.05.
        assert_eq!(m.stepped(opacity, 1).unwrap(), toml::Value::Float(0.9));
        assert_eq!(m.stepped(gain, 1).unwrap(), toml::Value::Float(7.5));
        assert_eq!(m.stepped(gain, -1).unwrap(), toml::Value::Float(6.5));
        m.set(gain, toml::Value::Float(0.05)).unwrap();
        assert_eq!(
            m.stepped(gain, -1).unwrap(),
            toml::Value::Float(0.05),
            "a decimal stops at 0.05"
        );
        // A choice wraps around in both directions.
        assert_eq!(
            m.stepped(curve, 1).unwrap(),
            toml::Value::String("spring".into())
        );
        assert_eq!(
            m.stepped(curve, 1).unwrap(),
            toml::Value::String("spring".into()),
            "stepping only previews: the value did not move"
        );
        m.set(curve, toml::Value::String("ease_out_cubic".into()))
            .unwrap();
        assert_eq!(
            m.stepped(curve, -1).unwrap(),
            toml::Value::String("spring".into()),
            "the first choice wraps to the last"
        );
        // Free text and colours have no stepper: the field asks for typing instead.
        assert_eq!(
            m.stepped(color, 1),
            Err("type a new value with Enter".to_string())
        );
    }

    #[test]
    fn reject_and_restore_report_false_when_no_draft_waits() {
        let p = temp("restore-none", "[layout]\ngap_px = 12\n");
        let mut m = Model::load(&p).unwrap();
        let gap = idx(&m, "layout", "gap_px");
        assert!(!m.reject_draft(gap));
        assert!(!m.restore_saved(gap));
        assert!(!m.dirty);
        // Esc restores the saved 12, never the factory default 6.
        m.set(gap, toml::Value::Integer(20)).unwrap();
        assert!(m.restore_saved(gap));
        assert_eq!(m.value(gap), toml::Value::Integer(12));
        assert_eq!(m.saved_value(gap), toml::Value::Integer(12));
        assert!(!m.is_pending(gap));
        assert!(!m.dirty);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn set_same_draft_is_a_no_op_and_returning_to_saved_cancels_only_that_key() {
        let p = temp(
            "draft-cancel",
            "[layout]\ngap_px = 12\n[touchpad]\nswipe_drag_gain = 8.0\n",
        );
        let mut m = Model::load(&p).unwrap();
        let gap = idx(&m, "layout", "gap_px");
        let width = idx(&m, "borders", "width_px");
        let gain = idx(&m, "touchpad", "swipe_drag_gain");
        // Setting the same pending value again keeps one pending edit.
        m.set(gap, toml::Value::Integer(20)).unwrap();
        m.set(gap, toml::Value::Integer(20)).unwrap();
        assert!(m.is_pending(gap));
        assert_eq!(m.pending_count(), 1);
        // Typing the saved value back cancels the pending edit of that key only.
        m.set(width, toml::Value::Integer(4)).unwrap();
        m.set(gap, toml::Value::Integer(12)).unwrap();
        assert!(!m.is_pending(gap));
        assert_eq!(m.value(gap), toml::Value::Integer(12));
        assert!(m.is_pending(width), "the other key keeps its pending edit");
        assert!(m.dirty);
        // The last pending edit cancelled leaves nothing dirty.
        m.set(width, toml::Value::Integer(2)).unwrap();
        assert!(!m.is_pending(width));
        assert!(!m.dirty);
        // A whole number typed for a decimal setting that equals the saved value is a no-op.
        m.set(gain, toml::Value::Integer(8)).unwrap();
        assert_eq!(m.value(gain), toml::Value::Float(8.0));
        assert!(!m.is_pending(gain));
        assert!(!m.dirty, "no save is owed for an unchanged value");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn non_finite_and_out_of_range_numbers_are_rejected() {
        let mut m = model();
        let opacity = idx(&m, "animation", "drag_opacity");
        let gain = idx(&m, "touchpad", "swipe_drag_gain");
        let share = idx(&m, "layout", "default_tile_share");
        let hold = idx(&m, "animation", "hold_preview_ms");
        assert!(m.set(opacity, toml::Value::Float(f64::NAN)).is_err());
        assert!(m.set(opacity, toml::Value::Float(f64::INFINITY)).is_err());
        assert!(m.set(opacity, toml::Value::Float(0.1)).is_err());
        assert!(m.set(opacity, toml::Value::Float(1.1)).is_err());
        assert!(m.set(gain, toml::Value::Float(0.0)).is_err());
        assert!(m.set(share, toml::Value::Float(1.5)).is_err());
        assert!(m.set(hold, toml::Value::Integer(10001)).is_err());
        assert!(m.set(hold, toml::Value::Integer(-1)).is_err());
        assert_eq!(
            m.set(opacity, toml::Value::Float(0.1)).unwrap_err(),
            "Enter a number (0.2 to 1.0)."
        );
        let gap = idx(&m, "layout", "gap_px");
        let colour = idx(&m, "borders", "focused_color");
        assert_eq!(
            m.set(gap, toml::Value::Integer(-4)).unwrap_err(),
            "Enter a whole number from 0 to 100000."
        );
        assert_eq!(
            m.set(colour, toml::Value::String("blue".into()))
                .unwrap_err(),
            "Enter a colour like #3B82F6."
        );
        assert!(!m.dirty, "a rejected edit dirties nothing");
    }

    #[test]
    fn search_requires_every_token_case_insensitively_and_labels_units() {
        let m = model();
        let hits = m.search("GAP px", false);
        assert_eq!(hits.len(), 1);
        assert_eq!(m.entries[hits[0]].key, "gap_px");
        assert!(
            m.search("gap zzz", false).is_empty(),
            "every token must match"
        );
        assert_eq!(
            label_for("drag_edge_scroll_percent"),
            "Drag edge scroll (%)"
        );
        assert_eq!(label_for("hold_preview_ms"), "Hold preview (ms)");
        assert_eq!(label_for("max_db_mb"), "Max db (MB)");
        assert_eq!(unit_for("focused_color"), "");
    }

    #[test]
    fn parse_input_accepts_what_the_daemon_accepts_and_explains_bad_text() {
        let m = model();
        let peek = idx(&m, "layout", "peek_enabled");
        let gap = idx(&m, "layout", "gap_px");
        let gain = idx(&m, "touchpad", "swipe_drag_gain");
        let curve = idx(&m, "animation", "curve");
        for (text, want) in [("yes", true), ("NO", false), ("on", true), ("0", false)] {
            assert_eq!(
                m.parse_input(peek, text).unwrap(),
                toml::Value::Boolean(want),
                "{text:?}"
            );
        }
        assert_eq!(m.parse_input(peek, "maybe").unwrap_err(), "type yes or no");
        assert_eq!(
            m.parse_input(gap, " 12 ").unwrap(),
            toml::Value::Integer(12)
        );
        assert_eq!(
            m.parse_input(gap, "wide").unwrap_err(),
            "type a whole number"
        );
        assert_eq!(m.parse_input(gain, "7.5").unwrap(), toml::Value::Float(7.5));
        assert_eq!(m.parse_input(gain, "x").unwrap_err(), "type a number");
        assert_eq!(
            m.parse_input(curve, "\"spring\"").unwrap(),
            toml::Value::String("spring".into()),
            "quotes are optional for words"
        );
    }
}
