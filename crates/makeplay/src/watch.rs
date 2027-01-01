//! Watching the library: process videos as they arrive or change.
//!
//! File system events mark videos as pending. A pending video is processed once it has had
//! no events for the settle time and its size hasn't changed between two checks, so copies
//! still in progress (scp, rsync, Samba) are never picked up half-written. A new or changed
//! subtitle sidecar marks its video. A periodic full rescan catches anything the events
//! missed, such as changes made while makeplay wasn't running.

use crate::config::Config;
use crate::library;
use crate::priority::Priorities;
use crate::queue::Queue;
use crate::run::{Record, record};
use canplay::parse_sidecar;
use notify::{EventKind, RecursiveMode, Watcher};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy)]
pub struct WatchOptions {
    /// Quiet time before a changed video is checked.
    pub settle: Duration,
    /// How often to rescan the whole library.
    pub rescan: Duration,
}

impl Default for WatchOptions {
    fn default() -> Self {
        Self {
            settle: Duration::from_secs(10),
            rescan: Duration::from_secs(3600),
        }
    }
}

/// Videos waiting for their files to settle.
#[derive(Debug, Default)]
pub struct Pending {
    /// Last event time, and the size at the last check.
    videos: BTreeMap<PathBuf, (Instant, Option<u64>)>,
}

impl Pending {
    pub fn mark(&mut self, video: PathBuf, now: Instant) {
        self.videos.insert(video, (now, None));
    }

    pub fn is_empty(&self) -> bool {
        self.videos.is_empty()
    }

    /// Videos ready to process: quiet for `settle`, with the same size as at the previous
    /// check. `size` returns `None` for paths that are gone, which are returned separately
    /// (as `(ready, gone)`).
    pub fn ready(
        &mut self,
        now: Instant,
        settle: Duration,
        size: impl Fn(&Path) -> Option<u64>,
    ) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let (mut ready, mut gone) = (Vec::new(), Vec::new());
        self.videos.retain(|path, (last, checked)| {
            if now.duration_since(*last) < settle {
                return true;
            }
            match size(path) {
                None => {
                    gone.push(path.clone());
                    false
                }
                Some(s) if *checked == Some(s) => {
                    ready.push(path.clone());
                    false
                }
                Some(s) => {
                    *checked = Some(s);
                    *last = now;
                    true
                }
            }
        });
        (ready, gone)
    }
}

/// The videos an event at `path` concerns: the video itself, every video in a folder that
/// appeared, or the video a subtitle sidecar belongs to.
pub fn affected(config: &Config, path: &Path) -> Vec<PathBuf> {
    if ignored(config, path) {
        return Vec::new();
    }
    if path.is_dir() {
        return library::scan(path, &output_dirs(config)).unwrap_or_default();
    }
    if library::is_video(path) {
        return vec![path.to_path_buf()];
    }
    // A sidecar: find its video among the files next to it.
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };
    let dir = path.parent().unwrap_or(Path::new("."));
    library::siblings(path)
        .into_iter()
        .filter(|v| library::is_video(Path::new(v)) && parse_sidecar(v, name).is_some())
        .map(|v| dir.join(v))
        .collect()
}

/// Outside the library, inside an output folder, or hidden (partial files, state).
fn ignored(config: &Config, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(&config.library) else {
        return true;
    };
    config
        .profiles
        .iter()
        .any(|p| path.starts_with(&p.output_dir))
        || rel
            .components()
            .any(|c| c.as_os_str().to_string_lossy().starts_with('.'))
}

fn output_dirs(config: &Config) -> Vec<PathBuf> {
    config
        .profiles
        .iter()
        .map(|p| p.output_dir.clone())
        .collect()
}

/// Remove partial outputs left by an interrupted run, except those in `keep` (uploads of
/// jobs workers carry on with).
pub fn remove_partials(config: &Config, keep: &[PathBuf]) -> usize {
    let mut removed = 0;
    let mut dirs: Vec<PathBuf> = output_dirs(config);
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            match entry.file_type() {
                Ok(t) if t.is_dir() && name != ".makeplay" => dirs.push(path),
                Ok(t)
                    if !t.is_dir()
                        && name.starts_with('.')
                        && name.ends_with(".partial")
                        && !keep.contains(&path)
                        && std::fs::remove_file(&path).is_ok() =>
                {
                    removed += 1;
                }
                _ => {}
            }
        }
    }
    removed
}

/// How urgently a video needs a look, from its records (no probing): 0 its output is gone
/// (it was watchable and isn't), 1 new, 2 changed (its output is still there), 3 up to
/// date or failed.
fn need(config: &Config, video: &Path) -> u8 {
    config
        .profiles
        .iter()
        .map(|p| match record(config, p, video) {
            Record::Todo("output missing") => 0,
            Record::Todo("changed") => 2,
            Record::Todo(_) => 1,
            _ => 3,
        })
        .min()
        .unwrap_or(3)
}

/// `files` in the order to look at them: most needed first, path order within each group
/// (so a season comes out episode by episode), each with whether it needs work.
pub fn by_need(config: &Config, files: Vec<PathBuf>) -> Vec<(PathBuf, bool)> {
    let mut ranked: Vec<(u8, PathBuf)> = files.into_iter().map(|f| (need(config, &f), f)).collect();
    ranked.sort();
    ranked.into_iter().map(|(n, f)| (f, n < 3)).collect()
}

/// The folder of makeplay's own files next to the configuration (history, priorities).
pub fn state_dir(config: &Config) -> PathBuf {
    config
        .history
        .parent()
        .unwrap_or(Path::new("."))
        .to_path_buf()
}

/// Videos for `path` from `makeplay prioritize`: itself, or those in a folder; nothing
/// outside the library or that isn't a video.
fn prioritized_videos(config: &Config, path: PathBuf) -> Vec<PathBuf> {
    let videos = if path.is_dir() {
        library::scan(&path, &output_dirs(config)).unwrap_or_default()
    } else {
        vec![path]
    };
    videos
        .into_iter()
        .filter(|p| in_library(config, p))
        .collect()
}

fn in_library(config: &Config, p: &Path) -> bool {
    p.starts_with(&config.library) && library::is_video(p) && p.is_file()
}

/// The videos whose output `deleted` was, if they're still in the library: those with the
/// same name (apart from the extension) in the matching library folder.
fn sources_of_output(config: &Config, deleted: &Path) -> Vec<PathBuf> {
    let Some(profile) = config
        .profiles
        .iter()
        .find(|p| deleted.starts_with(&p.output_dir))
    else {
        return Vec::new();
    };
    let Ok(rel) = deleted.strip_prefix(&profile.output_dir) else {
        return Vec::new();
    };
    let hidden = rel
        .components()
        .any(|c| c.as_os_str().to_string_lossy().starts_with('.'));
    let Some(stem) = rel.file_stem() else {
        return Vec::new();
    };
    if hidden || !library::is_video(deleted) {
        return Vec::new();
    }
    let dir = config.library.join(rel.parent().unwrap_or(Path::new("")));
    library::siblings(&dir.join("x"))
        .into_iter()
        .map(|n| dir.join(n))
        .filter(|p| library::is_video(p) && p.file_stem() == Some(stem) && p.is_file())
        .collect()
}

/// Watch the library forever, filling `queue` with videos that need a look: everything at
/// startup and at each rescan (most needed first), settled videos after changes, and at
/// the front, videos whose output was deleted and those `makeplay prioritize` names (kept
/// in `priorities` until done, so they come first again after a restart).
/// `gone` is called with files and folders that disappeared from the library (deleted,
/// renamed or moved away), and with the whole library before each full scan, so their
/// outputs can be removed.
pub fn watch(
    config: &Config,
    opts: WatchOptions,
    queue: &Queue,
    priorities: &Priorities,
    mut gone: impl FnMut(&[PathBuf]),
) -> Result<(), String> {
    // priorities first, before the dispatcher has anything else to take
    priorities.retain(|p| in_library(config, p));
    queue.push_front(priorities.pending());
    queue.push_front(priorities.take_inbox(|p| prioritized_videos(config, p)));

    let (tx, rx) = mpsc::channel();
    let mut watcher =
        notify::recommended_watcher(tx).map_err(|e| format!("can't watch files: {e}"))?;
    watcher
        .watch(&config.library, RecursiveMode::Recursive)
        .map_err(|e| format!("can't watch {}: {e}", config.library.display()))?;
    // outputs outside the library: their deletion means their video needs redoing
    for dir in output_dirs(config) {
        if dir.starts_with(&config.library) {
            continue;
        }
        let _ = std::fs::create_dir_all(&dir);
        watcher
            .watch(&dir, RecursiveMode::Recursive)
            .map_err(|e| format!("can't watch {}: {e}", dir.display()))?;
    }

    let scan = || {
        library::scan(&config.library, &output_dirs(config))
            .map(|f| by_need(config, f))
            .map_err(|e| format!("can't scan: {e}"))
    };
    gone(std::slice::from_ref(&config.library));
    queue.push_back(scan()?);
    let mut last_scan = Instant::now();
    let mut pending = Pending::default();

    loop {
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(Ok(event)) => {
                let now = Instant::now();
                if matches!(event.kind, EventKind::Remove(_)) {
                    // an output deleted while its video is still there: redo it first
                    let redo: Vec<PathBuf> = event
                        .paths
                        .iter()
                        .flat_map(|p| sources_of_output(config, p))
                        .collect();
                    if !redo.is_empty() {
                        queue.push_front(redo);
                    }
                }
                let relevant = matches!(
                    event.kind,
                    EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
                );
                if relevant {
                    for path in &event.paths {
                        for video in affected(config, path) {
                            pending.mark(video, now);
                        }
                        // deleted or renamed away: checked again once things settle
                        if !ignored(config, path) && path.symlink_metadata().is_err() {
                            pending.mark(path.clone(), now);
                        }
                    }
                }
            }
            Ok(Err(e)) => eprintln!("watch error: {e}"),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err("file watcher stopped".into()),
        }

        let asked = priorities.take_inbox(|p| prioritized_videos(config, p));
        if !asked.is_empty() {
            queue.push_front(asked);
        }
        if !pending.is_empty() {
            let (ready, removed) = pending.ready(Instant::now(), opts.settle, |p| {
                std::fs::metadata(p).ok().map(|m| m.len())
            });
            if !removed.is_empty() {
                gone(&removed);
            }
            if !ready.is_empty() {
                queue.push_back(by_need(config, ready));
            }
        }
        if last_scan.elapsed() >= opts.rescan {
            gone(std::slice::from_ref(&config.library));
            queue.push_back(scan()?);
            last_scan = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    #[test]
    fn deleted_outputs_map_to_their_videos() {
        let root = std::env::temp_dir().join(format!("makeplay-sources-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("lib/show")).unwrap();
        for f in ["e1.mkv", "e1.en.srt", "e2.avi", "e10.mkv"] {
            std::fs::write(root.join("lib/show").join(f), "").unwrap();
        }
        let config = Config::parse(
            "library = \"lib\"\n[profiles.rp3]\noutput_dir = \"/out/rp3\"\ndevice = \"raspberry-pi-3+kodi\"\n",
            &root,
        )
        .unwrap();
        let sources = |p: &str| sources_of_output(&config, Path::new(p));
        assert_eq!(
            sources("/out/rp3/show/e1.mp4"),
            [root.join("lib/show/e1.mkv")]
        );
        assert_eq!(
            sources("/out/rp3/show/e2.mp4"),
            [root.join("lib/show/e2.avi")]
        );
        assert!(sources("/out/rp3/show/e1.en.srt").is_empty(), "not a video");
        assert!(
            sources("/out/rp3/show/.e1.mp4.part.mp4").is_empty(),
            "hidden"
        );
        assert!(sources("/out/rp3/show/e3.mp4").is_empty(), "video gone");
        assert!(sources("/out/rp3/other/e1.mp4").is_empty(), "other folder");
        assert!(
            sources("/elsewhere/show/e1.mp4").is_empty(),
            "not an output"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn waits_until_size_is_stable() {
        let settle = Duration::from_secs(10);
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let sizes = RefCell::new(HashMap::from([(PathBuf::from("a.mkv"), 100u64)]));
        let size = |p: &Path| sizes.borrow().get(p).copied();

        let mut pending = Pending::default();
        pending.mark("a.mkv".into(), at(0));
        assert!(
            pending.ready(at(5), settle, size).0.is_empty(),
            "not quiet long enough"
        );
        assert!(
            pending.ready(at(10), settle, size).0.is_empty(),
            "first size check"
        );

        // still growing at the next check: wait another settle period
        sizes.borrow_mut().insert("a.mkv".into(), 200);
        assert!(pending.ready(at(20), settle, size).0.is_empty());
        assert!(
            pending.ready(at(25), settle, size).0.is_empty(),
            "quiet since the last check only 5 s"
        );
        assert_eq!(
            pending.ready(at(30), settle, size).0,
            [PathBuf::from("a.mkv")]
        );
        assert!(pending.is_empty());

        // a new event restarts the wait
        pending.mark("a.mkv".into(), at(40));
        assert!(pending.ready(at(50), settle, size).0.is_empty());
        pending.mark("a.mkv".into(), at(55));
        assert!(pending.ready(at(60), settle, size).0.is_empty());
        assert!(pending.ready(at(65), settle, size).0.is_empty());
        assert_eq!(pending.ready(at(75), settle, size).0.len(), 1);

        // deleted files are reported as gone
        pending.mark("gone.mkv".into(), at(80));
        assert_eq!(
            pending.ready(at(90), settle, size),
            (vec![], vec![PathBuf::from("gone.mkv")])
        );
        assert!(pending.is_empty());
    }

    #[test]
    fn events_map_to_videos() {
        let root = std::env::temp_dir().join(format!("makeplay-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for f in [
            "shows/a.mkv",
            "shows/a.en.srt",
            "shows/b.mkv",
            "rp3/shows/a.mp4",
            "new/c.mp4",
            "new/d.avi",
        ] {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"").unwrap();
        }
        let config = Config::parse(
            "library = \".\"\n[profiles.p]\ndevice = \"raspberry-pi-3+kodi\"\noutput_dir = \"rp3\"",
            &root,
        )
        .unwrap();
        let rel = |v: Vec<PathBuf>| {
            v.into_iter()
                .map(|p| p.strip_prefix(&root).unwrap().to_owned())
                .collect::<Vec<_>>()
        };

        assert_eq!(
            rel(affected(&config, &root.join("shows/b.mkv"))),
            [Path::new("shows/b.mkv")]
        );
        assert_eq!(
            rel(affected(&config, &root.join("shows/a.en.srt"))),
            [Path::new("shows/a.mkv")]
        );
        assert_eq!(
            rel(affected(&config, &root.join("new"))),
            [Path::new("new/c.mp4"), Path::new("new/d.avi")]
        );
        // our own outputs, partial files and other files are ignored
        assert!(affected(&config, &root.join("rp3/shows/a.mp4")).is_empty());
        assert!(affected(&config, &root.join("shows/.a.mkv.partial")).is_empty());
        assert!(affected(&config, &root.join("shows/notes.txt")).is_empty());
        assert!(affected(&config, Path::new("/elsewhere/x.mkv")).is_empty());

        // leftovers of an interrupted conversion
        std::fs::write(root.join("rp3/shows/.b.mp4.partial"), b"").unwrap();
        assert_eq!(remove_partials(&config, &[]), 1);
        assert!(root.join("rp3/shows/a.mp4").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
