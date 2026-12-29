//! Conversion jobs: an FFmpeg command with placeholders, runnable here or on a worker
//! (ADR-0012).
//!
//! Arguments equal to `@input<n>` stand for the job's inputs (the source video and a
//! subtitle sidecar), `@output` for the output file. Prepared files (subtitles to burn,
//! fonts) are named relative to the working directory, FFmpeg's current directory.

use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

/// Version of the coordinator/worker protocol; both sides must agree.
pub const PROTOCOL: u32 = 1;

/// What a worker receives.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobSpec {
    /// FFmpeg arguments, without the program name.
    pub args: Vec<String>,
    /// File names of the inputs (`@input<n>`), for URLs and messages.
    pub inputs: Vec<String>,
    /// Files to put in the working directory before running, relative to it.
    pub files: Vec<String>,
    /// Extension of the output file, e.g. `mp4`.
    pub output_ext: String,
    /// What's being converted, for messages: `path/in/library.mkv: profile`.
    pub label: String,
}

impl JobSpec {
    /// The arguments with `@input<n>` and `@output` replaced.
    pub fn resolve(&self, input: impl Fn(usize) -> String, output: &str) -> Vec<String> {
        self.args
            .iter()
            .map(|a| {
                if a == "@output" {
                    output.to_owned()
                } else if let Some(n) = a.strip_prefix("@input").and_then(|n| n.parse().ok()) {
                    input(n)
                } else {
                    a.clone()
                }
            })
            .collect()
    }

    /// Check that the job's files stay inside the working directory.
    pub fn validate(&self) -> Result<(), String> {
        for f in &self.files {
            let p = Path::new(f);
            let inside = !f.is_empty() && p.components().all(|c| matches!(c, Component::Normal(_)));
            if !inside {
                return Err(format!("job file {f:?} is outside the working directory"));
            }
        }
        if !self.output_ext.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(format!("bad output extension {:?}", self.output_ext));
        }
        Ok(())
    }
}

/// A job on the coordinator: the spec plus where its files are here.
#[derive(Debug)]
pub struct Job {
    pub spec: JobSpec,
    /// Paths of `@input<n>`.
    pub inputs: Vec<PathBuf>,
    /// The working directory holding `spec.files`.
    pub work: PathBuf,
    /// Where the output goes (the hidden partial file).
    pub output: PathBuf,
}

impl Job {
    /// Run the job on this machine.
    pub fn run_here(&self) -> Result<(), String> {
        // FFmpeg runs in the working directory, so relative paths (a library given
        // relative to the config file) must be made absolute.
        let absolute = |p: &Path| {
            std::path::absolute(p)
                .unwrap_or_else(|_| p.to_path_buf())
                .to_string_lossy()
                .into_owned()
        };
        let args = self
            .spec
            .resolve(|n| absolute(&self.inputs[n]), &absolute(&self.output));
        let out = Command::new("ffmpeg")
            .args(&args)
            .current_dir(&self.work)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .output()
            .map_err(|e| format!("can't run ffmpeg: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            let _ = std::fs::remove_file(&self.output);
            Err(format!("ffmpeg failed: {}", last_lines(&out.stderr)))
        }
    }

    /// The path of one of `spec.files`.
    pub fn file(&self, n: usize) -> Option<PathBuf> {
        self.spec.files.get(n).map(|f| self.work.join(f))
    }
}

/// Every file under `dir`, relative to it, sorted.
pub fn files_in(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(d) = dirs.pop() {
        for entry in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else if let Ok(rel) = path.strip_prefix(dir) {
                out.push(rel.to_string_lossy().into_owned());
            }
        }
    }
    out.sort();
    out
}

/// The last few non-empty lines of FFmpeg's error output, joined.
pub fn last_lines(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let lines: Vec<_> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(3)..].join(" / ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(files: &[&str]) -> JobSpec {
        JobSpec {
            args: [
                "-i",
                "@input0",
                "-i",
                "@input1",
                "-vf",
                "subtitles=s.ass",
                "@output",
            ]
            .map(String::from)
            .to_vec(),
            inputs: vec!["a.mkv".into(), "a.en.srt".into()],
            files: files.iter().map(|f| f.to_string()).collect(),
            output_ext: "mp4".into(),
            label: "a.mkv: pi".into(),
        }
    }

    #[test]
    fn placeholders_are_replaced() {
        let s = spec(&[]);
        assert_eq!(
            s.resolve(|n| format!("http://x/{n}"), "out.mp4"),
            [
                "-i",
                "http://x/0",
                "-i",
                "http://x/1",
                "-vf",
                "subtitles=s.ass",
                "out.mp4"
            ]
        );
    }

    #[test]
    fn files_stay_inside() {
        assert!(spec(&["s.ass", "fonts/0-a b.ttf"]).validate().is_ok());
        for bad in ["../x", "/etc/passwd", "fonts/../../x", ""] {
            assert!(spec(&[bad]).validate().is_err(), "{bad}");
        }
        let mut s = spec(&[]);
        s.output_ext = "mp4/../x".into();
        assert!(s.validate().is_err());
    }
}
