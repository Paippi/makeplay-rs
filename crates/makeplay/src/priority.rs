//! Videos `makeplay prioritize` asked for, kept until they're done (ADR-0017).
//!
//! `makeplay prioritize` appends paths to `prioritize` (the inbox). The watch takes the
//! inbox by renaming it first, so lines appended meanwhile land in a new inbox rather
//! than being lost, and moves the videos into `prioritized`, which it owns. A video
//! leaves `prioritized` only when its run has finished (the output is in place and
//! recorded, or it failed), not when a worker gets it: a worker that stops or a
//! coordinator restart doesn't lose its place. At startup, `prioritized` goes to the
//! front of the queue before anything else.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

pub struct Priorities {
    inbox: PathBuf,
    state: PathBuf,
    pending: Mutex<Vec<PathBuf>>,
}

impl Priorities {
    /// The files in `dir` (next to the configuration). Reads what's still pending.
    pub fn open(dir: &Path) -> Self {
        let state = dir.join("prioritized");
        let pending = read_lines(&state);
        Self {
            inbox: inbox(dir),
            state,
            pending: Mutex::new(pending),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Vec<PathBuf>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Videos still to be done, in order.
    pub fn pending(&self) -> Vec<PathBuf> {
        self.lock().clone()
    }

    /// Take what `makeplay prioritize` left in the inbox, with folders expanded by
    /// `expand` (which also drops what isn't a video in the library). Returns the videos
    /// to put at the front, in order; they're pending until `finished`.
    pub fn take_inbox(&self, expand: impl Fn(PathBuf) -> Vec<PathBuf>) -> Vec<PathBuf> {
        let taking = self.inbox.with_extension("taking");
        if std::fs::rename(&self.inbox, &taking).is_err() {
            return Vec::new();
        }
        let asked: Vec<PathBuf> = read_lines(&taking).into_iter().flat_map(expand).collect();
        let _ = std::fs::remove_file(&taking);
        if asked.is_empty() {
            return asked;
        }
        let mut pending = self.lock();
        // asked again: moves to the front, like in the queue
        pending.retain(|p| !asked.contains(p));
        let mut all = asked.clone();
        all.append(&mut pending);
        *pending = all;
        self.save(&pending);
        asked
    }

    /// `video`'s run has finished: it's no longer a priority.
    pub fn finished(&self, video: &Path) {
        let mut pending = self.lock();
        let before = pending.len();
        pending.retain(|p| p != video);
        if pending.len() != before {
            self.save(&pending);
        }
    }

    /// Forget videos `keep` says no (e.g. gone from the library).
    pub fn retain(&self, keep: impl Fn(&Path) -> bool) {
        let mut pending = self.lock();
        let before = pending.len();
        pending.retain(|p| keep(p));
        if pending.len() != before {
            self.save(&pending);
        }
    }

    fn save(&self, pending: &[PathBuf]) {
        if pending.is_empty() {
            let _ = std::fs::remove_file(&self.state);
            return;
        }
        let text: String = pending
            .iter()
            .map(|p| format!("{}\n", p.display()))
            .collect();
        let tmp = self.state.with_extension("tmp");
        let written = std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, &self.state));
        if let Err(e) = written {
            eprintln!("can't save {}: {e}", self.state.display());
        }
    }
}

/// Where `makeplay prioritize` appends, in `dir` (next to the configuration).
pub fn inbox(dir: &Path) -> PathBuf {
    dir.join("prioritize")
}

fn read_lines(file: &Path) -> Vec<PathBuf> {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.is_empty())
        .map(PathBuf::from)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kept_until_finished_and_across_restarts() {
        let dir = std::env::temp_dir().join(format!("makeplay-priorities-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let add = |lines: &str| {
            use std::io::Write;
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(inbox(&dir))
                .unwrap()
                .write_all(lines.as_bytes())
                .unwrap();
        };
        let p = |s: &str| PathBuf::from(s);
        // a "folder" expands to two videos; "bad" isn't a video
        let expand = |x: PathBuf| match x.to_str() {
            Some("/lib/season") => vec![p("/lib/season/e1.mkv"), p("/lib/season/e2.mkv")],
            Some("bad") => vec![],
            _ => vec![x],
        };

        let pr = Priorities::open(&dir);
        assert!(pr.take_inbox(expand).is_empty(), "nothing asked");
        add("/lib/season\nbad\n");
        assert_eq!(
            pr.take_inbox(expand),
            [p("/lib/season/e1.mkv"), p("/lib/season/e2.mkv")]
        );
        assert!(!inbox(&dir).exists(), "taken");

        // asked again: to the front
        add("/lib/season/e2.mkv\n");
        assert_eq!(pr.take_inbox(expand), [p("/lib/season/e2.mkv")]);
        assert_eq!(
            pr.pending(),
            [p("/lib/season/e2.mkv"), p("/lib/season/e1.mkv")]
        );

        // handed to a worker means nothing; finishing does. A restart keeps the rest.
        pr.finished(Path::new("/lib/season/e2.mkv"));
        drop(pr);
        let pr = Priorities::open(&dir);
        assert_eq!(pr.pending(), [p("/lib/season/e1.mkv")]);
        pr.retain(|v| v != Path::new("/lib/season/e1.mkv"));
        assert!(pr.pending().is_empty());
        assert!(!dir.join("prioritized").exists(), "removed when empty");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
