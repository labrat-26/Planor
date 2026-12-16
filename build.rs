use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "src/build_info.rs"]
mod build_info;

/// Run git in the crate directory. Returns `None` when git is missing or the command fails, so a
/// build without git still succeeds.
fn git_output(crate_dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .current_dir(crate_dir)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Resolve a git path (worktree-aware) to an absolute path on disk.
fn git_path(crate_dir: &Path, spec: &str) -> Option<PathBuf> {
    let raw = git_output(crate_dir, &["rev-parse", "--git-path", spec])?;
    if raw.is_empty() {
        return None;
    }
    let p = Path::new(&raw);
    Some(if p.is_absolute() {
        p.to_path_buf()
    } else {
        crate_dir.join(p)
    })
}

/// Build the embedded commit string and register the git files that change it as build inputs, so
/// a commit, checkout or branch switch refreshes the embedded value without a clean build.
fn build_commit(crate_dir: &Path) -> String {
    let head = git_output(crate_dir, &["rev-parse", "--short", "HEAD"]);
    // Tracked changes only: untracked files do not make a build dirty.
    let dirty = git_output(
        crate_dir,
        &["status", "--porcelain", "--untracked-files=no"],
    )
    .is_some_and(|s| !s.is_empty());
    if let Some(head_file) = git_path(crate_dir, "HEAD")
        && head_file.is_file()
    {
        println!("cargo:rerun-if-changed={}", head_file.display());
        if let Ok(text) = std::fs::read_to_string(&head_file)
            && let Some(refname) = text.lines().next().and_then(|l| l.strip_prefix("ref:"))
            && let Some(ref_file) = git_path(crate_dir, refname.trim())
            && ref_file.is_file()
        {
            println!("cargo:rerun-if-changed={}", ref_file.display());
        }
    }
    if let Some(packed) = git_path(crate_dir, "packed-refs")
        && packed.is_file()
    {
        println!("cargo:rerun-if-changed={}", packed.display());
    }
    build_info::format_build_commit(head.as_deref(), dirty)
}

fn main() {
    println!("cargo:rerun-if-changed=planor.manifest");
    println!("cargo:rerun-if-changed=planor.rc");
    println!("cargo:rerun-if-changed=assets/planor.ico");
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    println!(
        "cargo:rustc-env=PLANOR_BUILD_COMMIT={}",
        build_commit(crate_dir)
    );
    println!("cargo:rustc-link-arg-bin=planor=/MANIFEST:EMBED");
    println!(
        "cargo:rustc-link-arg-bin=planor=/MANIFESTINPUT:{}",
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("planor.manifest")
            .display()
    );
    // App icon (resource id 1) for the tray, the settings window and Explorer.
    embed_resource::compile_for("planor.rc", ["planor"], embed_resource::NONE)
        .manifest_required()
        .expect("compile planor.rc (needs the Windows SDK resource compiler)");
}
