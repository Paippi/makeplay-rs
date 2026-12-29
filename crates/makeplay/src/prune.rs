//! Removing outputs whose video is gone from the library (ADR-0013).
//!
//! Each profile's state files (`<output_dir>/.makeplay/<path in library>.json`) say which
//! video an output was made from. When that video no longer exists (deleted, or replaced
//! by an upgrade under another name), its output, the subtitle file linked next to it and
//! the state file are removed, and folders left empty go too. Only files makeplay
//! recorded are touched, and only inside the profile's output folder.

use crate::config::Config;
use crate::run::load_state;
use std::path::{Path, PathBuf};

/// Outputs of a video that's gone.
#[derive(Debug, Clone, PartialEq)]
pub struct Orphan {
    pub profile: String,
    /// The video they were made from, which no longer exists.
    pub source: PathBuf,
    /// The output and the subtitle file next to it, if they still exist.
    pub files: Vec<PathBuf>,
    pub state: PathBuf,
}

/// More orphans than this share of all records means something's wrong (the library
/// isn't mounted, say) rather than that videos were deleted.
const MAX_SHARE: f64 = 0.5;
/// ... unless there are only a few.
const ALWAYS_OK: usize = 20;

/// Outputs whose video is gone, among the videos at or under `under` (a file or folder in
/// the library). Also returns how many records were looked at.
pub fn orphans(config: &Config, under: &Path) -> (Vec<Orphan>, usize) {
    let Ok(rel) = under.strip_prefix(&config.library) else {
        return (Vec::new(), 0);
    };
    let (mut found, mut seen) = (Vec::new(), 0);
    for profile in &config.profiles {
        let records = profile.output_dir.join(".makeplay");
        let mut file = records.join(rel).into_os_string();
        file.push(".json");
        let mut states = vec![PathBuf::from(file)];
        states.extend(json_files(&records.join(rel)));
        for state in states.into_iter().filter(|s| s.is_file()) {
            seen += 1;
            let Some(source) = state
                .strip_prefix(&records)
                .ok()
                .and_then(|r| r.to_str())
                .and_then(|r| r.strip_suffix(".json"))
                .map(|r| config.library.join(r))
            else {
                continue;
            };
            if source.symlink_metadata().is_ok() {
                continue;
            }
            let recorded = load_state(&state);
            let files = recorded
                .iter()
                .flat_map(|s| [s.output.clone(), s.subtitles.clone()])
                .flatten()
                .filter(|f| f.starts_with(&profile.output_dir) && *f != source)
                .filter(|f| f.symlink_metadata().is_ok())
                .collect();
            found.push(Orphan {
                profile: profile.name.clone(),
                source,
                files,
                state,
            });
        }
    }
    (found, seen)
}

/// `.json` files under `dir`, recursively.
fn json_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(d) = dirs.pop() {
        for entry in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() => dirs.push(path),
                Ok(_) if path.extension().is_some_and(|e| e == "json") => out.push(path),
                _ => {}
            }
        }
    }
    out
}

/// Remove an orphan's files and record, and the folders they leave empty.
pub fn remove(config: &Config, orphan: &Orphan) -> Result<(), String> {
    for f in &orphan.files {
        std::fs::remove_file(f).map_err(|e| format!("can't remove {}: {e}", f.display()))?;
    }
    std::fs::remove_file(&orphan.state)
        .map_err(|e| format!("can't remove {}: {e}", orphan.state.display()))?;
    let profile = config.profiles.iter().find(|p| p.name == orphan.profile);
    if let Some(p) = profile {
        for f in orphan.files.iter().chain([&orphan.state]) {
            remove_empty_parents(f, &p.output_dir);
        }
    }
    Ok(())
}

/// Remove `file`'s folder and its parents while they're empty, stopping at `root`.
fn remove_empty_parents(file: &Path, root: &Path) {
    let mut dir = file.parent();
    while let Some(d) = dir {
        if d == root || !d.starts_with(root) || std::fs::remove_dir(d).is_err() {
            break;
        }
        dir = d.parent();
    }
}

/// Why pruning was refused.
#[derive(Debug, PartialEq)]
pub enum Refused {
    /// The library folder is missing or empty: probably not mounted.
    NoLibrary,
    /// Too many outputs at once would go.
    TooMany { orphans: usize, records: usize },
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refused::NoLibrary => write!(
                f,
                "not removing outputs: the library is missing or empty (not mounted?)"
            ),
            Refused::TooMany { orphans, records } => write!(
                f,
                "not removing outputs: the videos of {orphans} of {records} outputs are gone, \
                 which looks like a problem with the library rather than deleted videos; \
                 check it, then run `makeplay prune --force`"
            ),
        }
    }
}

/// The orphans under `under`, if removing them looks safe.
pub fn check(config: &Config, under: &Path, force: bool) -> Result<Vec<Orphan>, Refused> {
    let library_ok = std::fs::read_dir(&config.library).is_ok_and(|mut d| d.next().is_some());
    if !library_ok {
        return Err(Refused::NoLibrary);
    }
    let (orphans, _) = orphans(config, under);
    // compared with everything makeplay made, so deleting one big show is fine
    let records: usize = config
        .profiles
        .iter()
        .map(|p| json_files(&p.output_dir.join(".makeplay")).len())
        .sum();
    let too_many = orphans.len() > ALWAYS_OK && orphans.len() as f64 > records as f64 * MAX_SHARE;
    if too_many && !force {
        return Err(Refused::TooMany {
            orphans: orphans.len(),
            records,
        });
    }
    Ok(orphans)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(p: &Path, text: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn state(output: &Path, subtitles: Option<&Path>) -> String {
        serde_json::json!({
            "source": {"ino": 1, "size": 1, "mtime_ns": 1, "sidecars": []},
            "output": output,
            "error": null,
            "subtitles": subtitles,
        })
        .to_string()
    }

    #[test]
    fn outputs_of_gone_videos_are_removed() {
        let root = std::env::temp_dir().join(format!("makeplay-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let config = Config::parse(
            "library = \".\"\n[profiles.pi]\ndevice = \"raspberry-pi-3+kodi\"\noutput_dir = \"rp3\"",
            &root,
        )
        .unwrap();
        let out = root.join("rp3");
        let rec = out.join(".makeplay");

        // still there
        write(&root.join("tv/A/S01/a1 720p.mkv"), "v");
        write(&out.join("tv/A/S01/a1 720p.mp4"), "o");
        write(
            &rec.join("tv/A/S01/a1 720p.mkv.json"),
            &state(&out.join("tv/A/S01/a1 720p.mp4"), None),
        );
        // upgraded: the 720p file is gone, the 1080p one is new
        write(&root.join("tv/A/S01/a2 1080p.mkv"), "v");
        write(&out.join("tv/A/S01/a2 720p.mp4"), "o");
        write(&out.join("tv/A/S01/a2 720p.en.srt"), "s");
        write(
            &rec.join("tv/A/S01/a2 720p.mkv.json"),
            &state(
                &out.join("tv/A/S01/a2 720p.mp4"),
                Some(&out.join("tv/A/S01/a2 720p.en.srt")),
            ),
        );
        // a whole show deleted, including one that failed (no output)
        write(&out.join("tv/B/b1.mp4"), "o");
        write(
            &rec.join("tv/B/b1.mkv.json"),
            &state(&out.join("tv/B/b1.mp4"), None),
        );
        write(&rec.join("tv/B/b2.mkv.json"), "{\"broken");
        // a record pointing outside the output folder is never followed
        write(&root.join("keep.txt"), "k");
        write(
            &rec.join("gone.mkv.json"),
            &state(&root.join("keep.txt"), None),
        );

        let (mut found, seen) = orphans(&config, &root);
        found.sort_by(|a, b| a.source.cmp(&b.source));
        assert_eq!(seen, 5);
        let sources: Vec<_> = found
            .iter()
            .map(|o| o.source.strip_prefix(&root).unwrap().to_owned())
            .collect();
        assert_eq!(
            sources,
            [
                PathBuf::from("gone.mkv"),
                "tv/A/S01/a2 720p.mkv".into(),
                "tv/B/b1.mkv".into(),
                "tv/B/b2.mkv".into()
            ]
        );
        assert!(found[0].files.is_empty());
        assert_eq!(found[1].files.len(), 2);

        // limited to a file or folder
        assert_eq!(orphans(&config, &root.join("tv/B")).0.len(), 2);
        assert_eq!(
            orphans(&config, &root.join("tv/A/S01/a2 720p.mkv")).0.len(),
            1
        );
        assert_eq!(
            orphans(&config, &root.join("tv/A/S01/a1 720p.mkv")).0.len(),
            0
        );

        for o in &found {
            remove(&config, o).unwrap();
        }
        assert!(root.join("keep.txt").exists());
        assert!(out.join("tv/A/S01/a1 720p.mp4").exists());
        assert!(!out.join("tv/A/S01/a2 720p.mp4").exists());
        assert!(!out.join("tv/A/S01/a2 720p.en.srt").exists());
        assert!(!out.join("tv/B").exists(), "empty folders go");
        assert!(!rec.join("tv/B").exists());
        assert!(out.exists() && rec.exists());
        assert_eq!(orphans(&config, &root).0.len(), 0);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn refuses_when_the_library_looks_broken() {
        let root = std::env::temp_dir().join(format!("makeplay-prune-g-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let lib = root.join("lib");
        let config = Config::parse(
            "library = \"lib\"\n[profiles.pi]\ndevice = \"raspberry-pi-3+kodi\"\noutput_dir = \"../rp3\"",
            &root,
        )
        .unwrap();
        for i in 0..30 {
            let out = root.join(format!("rp3/v{i}.mp4"));
            write(&out, "o");
            write(
                &root.join(format!("rp3/.makeplay/v{i}.mkv.json")),
                &state(&out, None),
            );
        }
        // not mounted
        assert_eq!(check(&config, &lib, false), Err(Refused::NoLibrary));
        std::fs::create_dir_all(&lib).unwrap();
        assert_eq!(check(&config, &lib, false), Err(Refused::NoLibrary));
        // mounted, but all 30 videos gone
        write(&lib.join("other.mkv"), "v");
        assert_eq!(
            check(&config, &lib, false),
            Err(Refused::TooMany {
                orphans: 30,
                records: 30
            })
        );
        assert_eq!(check(&config, &lib, true).unwrap().len(), 30);
        // a few are fine
        for i in 0..25 {
            write(&lib.join(format!("v{i}.mkv")), "v");
        }
        assert_eq!(check(&config, &lib, false).unwrap().len(), 5);
        // deleting a whole show: judged against all records, not just the show's
        for i in 0..25 {
            let out = root.join(format!("rp3/show/e{i}.mp4"));
            write(&out, "o");
            write(
                &root.join(format!("rp3/.makeplay/show/e{i}.mkv.json")),
                &state(&out, None),
            );
        }
        assert_eq!(check(&config, &lib.join("show"), false).unwrap().len(), 25);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
