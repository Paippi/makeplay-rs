//! Puts the git commit into `makeplay --version`, so you can tell which build runs where.

use std::path::Path;
use std::process::Command;

fn main() {
    let git = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    let version = env!("CARGO_PKG_VERSION");
    let full = match git(&["rev-parse", "--short", "HEAD"]) {
        Some(commit) => {
            let dirty = git(&["status", "--porcelain", "--untracked-files=no"])
                .is_some_and(|s| !s.is_empty());
            let dirty = if dirty { ", modified" } else { "" };
            format!("{version} ({commit}{dirty})")
        }
        // not built from a git checkout (e.g. a source archive)
        None => version.to_string(),
    };
    println!("cargo:rustc-env=MAKEPLAY_VERSION={full}");

    // Build again when the commit changes. The index changes with most edits too, which
    // keeps ", modified" honest without rebuilding on every file save.
    if let Some(dir) = git(&["rev-parse", "--git-dir"]) {
        let dir = Path::new(&dir);
        for f in ["HEAD", "index", "packed-refs"] {
            println!("cargo:rerun-if-changed={}", dir.join(f).display());
        }
        if let Some(head) = git(&["symbolic-ref", "-q", "HEAD"]) {
            println!("cargo:rerun-if-changed={}", dir.join(head).display());
        }
    }
    println!("cargo:rerun-if-changed=build.rs");
}
