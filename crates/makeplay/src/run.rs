//! Carrying out decisions: linking, converting, and remembering what's done.
//!
//! Each profile keeps a small state file per video in `<output_dir>/.makeplay/`, recording
//! the source it was made from (inode, size, modification time, and its subtitle sidecars),
//! the output and whether it failed. A video is redone only when that identity changes, so
//! replacing a file (even with rsync, which keeps the old modification time) or adding a
//! sidecar triggers a redo, while linking it for another profile doesn't.

use crate::analyze::{Analysis, VideoAnalysis, analyze};
use crate::config::{Config, Profile};
use crate::library;
use canplay::find_sidecars;
use makeplay_plan::args::{Prepared, ffmpeg_args};
use makeplay_plan::{Burn, Decision, Plan, SubtitleRef, VideoPlan};
use serde::{Deserialize, Serialize};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// What happened for one profile.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Done before, and the source hasn't changed.
    UpToDate,
    /// Failed before, and the source hasn't changed (use `--retry-failed`).
    FailedBefore(String),
    Linked(PathBuf),
    Converted {
        output: PathBuf,
        elapsed: Duration,
    },
    Failed(String),
}

/// Identity of a source and its sidecars: changes when either is replaced or edited.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceId {
    ino: u64,
    size: u64,
    mtime_ns: i128,
    sidecars: Vec<(String, u64, i128)>,
}

impl SourceId {
    pub fn of(video: &Path) -> std::io::Result<Self> {
        let m = std::fs::metadata(video)?;
        let name = video
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let dir = video.parent().unwrap_or(Path::new("."));
        let siblings = library::siblings(video);
        let mut sidecars: Vec<_> = find_sidecars(name, siblings.iter().map(String::as_str))
            .into_iter()
            .filter_map(|s| {
                let m = std::fs::metadata(dir.join(&s.file_name)).ok()?;
                Some((s.file_name, m.size(), mtime_ns(&m)))
            })
            .collect();
        sidecars.sort();
        Ok(Self {
            ino: m.ino(),
            size: m.size(),
            mtime_ns: mtime_ns(&m),
            sidecars,
        })
    }
}

fn mtime_ns(m: &std::fs::Metadata) -> i128 {
    i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec())
}

/// What a profile last did for a video.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct State {
    source: SourceId,
    output: Option<PathBuf>,
    error: Option<String>,
}

fn state_path(config: &Config, profile: &Profile, video: &Path) -> PathBuf {
    let rel = video.strip_prefix(&config.library).unwrap_or(video);
    let mut name = rel.as_os_str().to_owned();
    name.push(".json");
    profile.output_dir.join(".makeplay").join(name)
}

fn load_state(path: &Path) -> Option<State> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

fn save_state(path: &Path, state: &State) -> std::io::Result<()> {
    std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))?;
    std::fs::write(
        path,
        serde_json::to_string_pretty(state).expect("state serializes"),
    )
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RunOptions {
    /// Retry videos that failed before even if they haven't changed.
    pub retry_failed: bool,
}

/// Bring every profile's output for `video` up to date. `on_start` is called before each
/// conversion, so callers can show progress.
pub fn run_video<'a>(
    config: &'a Config,
    video: &Path,
    opts: RunOptions,
    mut on_start: impl FnMut(&Analysis<'a>),
) -> Result<Vec<(&'a str, Outcome)>, String> {
    let id = SourceId::of(video).map_err(|e| format!("can't read {}: {e}", video.display()))?;

    // Skip the probe entirely when every profile is up to date.
    let mut outcomes: Vec<(&str, Option<Outcome>)> = config
        .profiles
        .iter()
        .map(|p| {
            let state = load_state(&state_path(config, p, video)).filter(|s| s.source == id);
            let done = match state {
                Some(State { error: Some(e), .. }) if !opts.retry_failed => {
                    Some(Outcome::FailedBefore(e))
                }
                Some(State {
                    error: None,
                    output: Some(o),
                    ..
                }) if o.exists() => Some(Outcome::UpToDate),
                _ => None,
            };
            (p.name.as_str(), done)
        })
        .collect();
    if outcomes.iter().all(|(_, o)| o.is_some()) {
        return Ok(outcomes.into_iter().map(|(n, o)| (n, o.unwrap())).collect());
    }

    let analysis = analyze(config, video).map_err(|e| format!("can't probe: {e}"))?;
    for ((_, outcome), a) in outcomes.iter_mut().zip(&analysis.profiles) {
        if outcome.is_some() {
            continue;
        }
        let state_file = state_path(config, a.profile, video);
        if let Some(old) = load_state(&state_file).and_then(|s| s.output) {
            // A previous output under another name (e.g. .mkv, now .mp4) would be stale.
            if old != a.output {
                let _ = std::fs::remove_file(old);
            }
        }
        let result = match &a.decision {
            Err(e) => Err(e.to_string()),
            Ok(Decision::Link) => {
                link(video, &a.output).map(|()| Outcome::Linked(a.output.clone()))
            }
            Ok(Decision::Convert(plan)) => {
                on_start(a);
                let started = Instant::now();
                convert(&analysis, plan, &a.output).map(|()| Outcome::Converted {
                    output: a.output.clone(),
                    elapsed: started.elapsed(),
                })
            }
        };
        let (state, done) = match result {
            Ok(o) => (
                State {
                    source: id.clone(),
                    output: Some(a.output.clone()),
                    error: None,
                },
                o,
            ),
            Err(e) => (
                State {
                    source: id.clone(),
                    output: None,
                    error: Some(e.clone()),
                },
                Outcome::Failed(e),
            ),
        };
        save_state(&state_file, &state)
            .map_err(|e| format!("can't save state {}: {e}", state_file.display()))?;
        *outcome = Some(done);
    }
    Ok(outcomes
        .into_iter()
        .map(|(n, o)| (n, o.expect("every profile handled")))
        .collect())
}

/// Hard link `source` at `output`, replacing whatever is there. Falls back to a relative
/// symlink when the output is on another file system.
fn link(source: &Path, output: &Path) -> Result<(), String> {
    let dir = output.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| format!("can't create {}: {e}", dir.display()))?;
    let tmp = partial_path(output);
    let _ = std::fs::remove_file(&tmp);
    if std::fs::hard_link(source, &tmp).is_err() {
        std::os::unix::fs::symlink(relative_path(dir, source), &tmp)
            .map_err(|e| format!("can't link {}: {e}", output.display()))?;
    }
    std::fs::rename(&tmp, output).map_err(|e| format!("can't create {}: {e}", output.display()))
}

/// Run FFmpeg for `plan`, writing to a hidden partial file renamed into place on success.
fn convert(v: &VideoAnalysis, plan: &Plan, output: &Path) -> Result<(), String> {
    let dir = output.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| format!("can't create {}: {e}", dir.display()))?;
    let work = TempDir::new().map_err(|e| format!("can't create a temporary directory: {e}"))?;
    let prepared = prepare(v, plan, &work.0)?;

    let partial = partial_path(output);
    let args = ffmpeg_args(plan, &v.video, &prepared, &partial).map_err(|e| e.to_string())?;
    let result = Command::new("ffmpeg")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .output();
    match result {
        Ok(out) if out.status.success() => std::fs::rename(&partial, output)
            .map_err(|e| format!("can't create {}: {e}", output.display())),
        Ok(out) => {
            let _ = std::fs::remove_file(&partial);
            Err(format!("ffmpeg failed: {}", last_lines(&out.stderr)))
        }
        Err(e) => Err(format!("can't run ffmpeg: {e}")),
    }
}

/// Extract or convert subtitles to burn, and the source's fonts, into `work`.
fn prepare(v: &VideoAnalysis, plan: &Plan, work: &Path) -> Result<Prepared, String> {
    let dir = v.video.parent().unwrap_or(Path::new("."));
    let mut prepared = Prepared::default();
    if let Some(s) = &plan.subtitle
        && let SubtitleRef::External { file_name } = &s.source
    {
        prepared.sidecar = Some(dir.join(file_name));
    }

    let VideoPlan::Encode(e) = &plan.video else {
        return Ok(prepared);
    };
    let Some(Burn::Text { source }) = &e.burn else {
        return Ok(prepared);
    };
    let file = work.join("subtitles.ass");
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-nostdin", "-v", "error", "-y"]);
    match source {
        SubtitleRef::Embedded { index } => {
            cmd.arg("-i")
                .arg(&v.video)
                .arg("-map")
                .arg(format!("0:{index}"));
            // Styled ASS subtitles may rely on fonts attached to the file.
            let fonts = work.join("fonts");
            std::fs::create_dir_all(&fonts).map_err(|e| e.to_string())?;
            let _ = Command::new("ffmpeg")
                .args(["-nostdin", "-v", "quiet", "-dump_attachment:t", "", "-i"])
                .arg(&v.video)
                .args(["-t", "0", "-f", "null", "-"])
                .current_dir(&fonts)
                .status();
            prepared.fonts_dir = Some(fonts);
        }
        SubtitleRef::External { file_name } => {
            cmd.arg("-i").arg(dir.join(file_name));
        }
    }
    let out = cmd
        .args(["-c:s", "ass"])
        .arg(&file)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!(
            "can't prepare subtitles: {}",
            last_lines(&out.stderr)
        ));
    }
    prepared.burn_file = Some(file);
    Ok(prepared)
}

/// `dir/.name.partial` for `dir/name`: hidden, so scans and players ignore it.
fn partial_path(output: &Path) -> PathBuf {
    let name = output
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    output.with_file_name(format!(".{name}.partial"))
}

/// `target` relative to `from`, for symlinks that survive moving the whole tree.
fn relative_path(from: &Path, target: &Path) -> PathBuf {
    let (from, target) = (
        from.components().collect::<Vec<_>>(),
        target.components().collect::<Vec<_>>(),
    );
    let common = from.iter().zip(&target).take_while(|(a, b)| a == b).count();
    let mut rel = PathBuf::new();
    for _ in common..from.len() {
        rel.push("..");
    }
    target[common..].iter().for_each(|c| rel.push(c));
    rel
}

fn last_lines(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let lines: Vec<_> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(3)..].join(" / ")
}

/// A temporary directory removed on drop. Its path is simple enough for FFmpeg filter graphs.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> std::io::Result<Self> {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("makeplay-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_paths() {
        assert_eq!(
            relative_path(Path::new("/v/rp3/a"), Path::new("/v/a/x.mkv")),
            Path::new("../../a/x.mkv")
        );
        assert_eq!(
            relative_path(Path::new("/v"), Path::new("/v/x.mkv")),
            Path::new("x.mkv")
        );
    }

    #[test]
    fn partial_files_are_hidden() {
        assert_eq!(
            partial_path(Path::new("/o/a/x.mp4")),
            Path::new("/o/a/.x.mp4.partial")
        );
    }
}
