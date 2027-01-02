//! Switching to a new version of makeplay by itself (ADR-0019).
//!
//! A long-running makeplay (`watch`, `worker`) remembers the program file it was started
//! from. When that file is replaced (`cargo install`, or a copy renamed into place) and
//! has stayed unchanged for a moment, it replaces itself with the new program: the same
//! process, command line and environment, only the new code. A worker does it between
//! jobs, the coordinator when no upload is in progress.

use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

static FINISHING: AtomicUsize = AtomicUsize::new(0);

/// Held by a run from when its conversion's result arrives until it's recorded: the
/// coordinator doesn't switch meanwhile, or the result could be lost.
pub struct Finishing(());

impl Finishing {
    pub fn new() -> Self {
        FINISHING.fetch_add(1, Ordering::SeqCst);
        Self(())
    }
}

impl Default for Finishing {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Finishing {
    fn drop(&mut self) {
        FINISHING.fetch_sub(1, Ordering::SeqCst);
    }
}

impl std::fmt::Debug for Finishing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Finishing")
    }
}

impl PartialEq for Finishing {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// Results being recorded right now.
pub fn finishing() -> usize {
    FINISHING.load(Ordering::SeqCst)
}

/// This build's version, with the commit it was built from.
pub const VERSION: &str = env!("MAKEPLAY_VERSION");

/// A new program file must be this old before it's used, so a copy still being written
/// isn't.
const SETTLED: Duration = Duration::from_secs(3);

/// What identifies a program file: its inode, size and modification time.
type FileId = (u64, u64, i64, i64);

fn file_id(m: &std::fs::Metadata) -> FileId {
    (m.ino(), m.size(), m.mtime(), m.mtime_nsec())
}

/// The program file this process was started from.
pub struct Program {
    path: PathBuf,
    started: FileId,
    /// A replacement that didn't start: not tried again.
    refused: Option<FileId>,
    /// A replacement that starts: not tried again while waiting to switch.
    works: Option<FileId>,
}

impl Program {
    /// This process's program file, if it can be found (it can't after it's been
    /// replaced, so call this at startup).
    pub fn current() -> Option<Self> {
        let path = std::env::current_exe().ok()?;
        let started = file_id(&std::fs::metadata(&path).ok()?);
        Some(Self {
            path,
            started,
            refused: None,
            works: None,
        })
    }

    /// The program file has been replaced, and the new one is complete and starts.
    pub fn replaced(&mut self) -> bool {
        let Ok(m) = std::fs::metadata(&self.path) else {
            return false; // mid-rename, or removed
        };
        let now = file_id(&m);
        if now == self.started || Some(now) == self.refused {
            return false;
        }
        let settled = m
            .modified()
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age >= SETTLED);
        if !settled {
            return false;
        }
        if Some(now) == self.works {
            return true;
        }
        // a broken build isn't switched to
        let works = std::process::Command::new(&self.path)
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !works {
            eprintln!(
                "{} was replaced, but the new one doesn't start; carrying on with {VERSION}",
                self.path.display()
            );
            self.refused = Some(now);
        } else {
            self.works = Some(now);
        }
        works
    }

    /// Replace this process with the new program. Returns only if that fails.
    pub fn switch(&mut self) -> std::io::Error {
        use std::io::Write;
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        let error = std::process::Command::new(&self.path)
            .args(std::env::args_os().skip(1))
            .exec();
        eprintln!("can't switch to the new {}: {error}", self.path.display());
        if let Ok(m) = std::fs::metadata(&self.path) {
            self.refused = Some(file_id(&m));
        }
        error
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replaced_file_counts_once_settled() {
        let d = std::env::temp_dir().join(format!("makeplay-selfupdate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let path = d.join("prog");
        let script = |v: &str| format!("#!/bin/sh\necho {v}\n");
        let install = |v: &str, age_secs: u64| {
            use std::os::unix::fs::PermissionsExt;
            let tmp = d.join("prog.new");
            std::fs::write(&tmp, script(v)).unwrap();
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
            let t = SystemTime::now() - Duration::from_secs(age_secs);
            std::fs::File::options()
                .write(true)
                .open(&tmp)
                .unwrap()
                .set_modified(t)
                .unwrap();
            std::fs::rename(&tmp, &path).unwrap();
        };
        install("1", 60);
        let mut p = Program {
            path: path.clone(),
            started: file_id(&std::fs::metadata(&path).unwrap()),
            refused: None,
            works: None,
        };
        assert!(!p.replaced(), "the same file");
        install("2", 0);
        assert!(!p.replaced(), "just written");
        install("2", 60);
        assert!(p.replaced());

        // a replacement that doesn't start isn't switched to, and isn't tried again
        std::fs::write(d.join("broken"), "#!/bin/sh\nexit 1\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(d.join("broken"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
            let t = SystemTime::now() - Duration::from_secs(60);
            std::fs::File::options()
                .write(true)
                .open(d.join("broken"))
                .unwrap()
                .set_modified(t)
                .unwrap();
        }
        std::fs::rename(d.join("broken"), &path).unwrap();
        assert!(!p.replaced());
        assert!(p.refused.is_some());
        let _ = std::fs::remove_dir_all(&d);
    }
}
