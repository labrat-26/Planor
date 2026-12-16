//! Build identity formatting shared by `build.rs` and the unit tests.
//!
//! `build.rs` includes this file through `#[path = "src/build_info.rs"]`, so the same string logic
//! that is embedded in the binary is covered by `cargo test --bin planor`. Keep this file free of
//! crate dependencies and of environment reads that a build script cannot resolve.

/// Format the embedded commit from the short git hash (`None` when git or the repository is
/// unavailable) and whether tracked files had uncommitted changes. A missing hash always falls
/// back to `unknown`, never to a dirty suffix.
pub fn format_build_commit(head: Option<&str>, dirty: bool) -> String {
    match head.map(str::trim).filter(|h| !h.is_empty()) {
        Some(h) if dirty => format!("{h}-dirty"),
        Some(h) => h.to_string(),
        None => "unknown".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_git_or_hash_falls_back_to_unknown() {
        assert_eq!(format_build_commit(None, false), "unknown");
        assert_eq!(format_build_commit(None, true), "unknown");
        assert_eq!(format_build_commit(Some(""), false), "unknown");
        assert_eq!(format_build_commit(Some("  "), true), "unknown");
    }

    #[test]
    fn clean_and_dirty_commits_are_formatted() {
        assert_eq!(format_build_commit(Some("abc1234"), false), "abc1234");
        assert_eq!(
            format_build_commit(Some("abc1234\n"), false),
            "abc1234",
            "git output is trimmed"
        );
        assert_eq!(format_build_commit(Some("abc1234"), true), "abc1234-dirty");
        assert_eq!(
            format_build_commit(Some(" abc1234 "), true),
            "abc1234-dirty"
        );
    }
}
