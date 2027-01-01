//! Conversion jobs: an FFmpeg command with placeholders, runnable here or on a worker
//! (ADR-0012).
//!
//! Arguments equal to `@input<n>` stand for the job's inputs (the source video and a
//! subtitle sidecar), `@output` for the output file. Before the conversion, the job's
//! [`Step`]s prepare subtitles to burn and fonts in the working directory, FFmpeg's
//! current directory, where the conversion refers to them by relative paths.

use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Version of the coordinator/worker protocol; both sides must agree.
pub const PROTOCOL: u32 = 2;

/// Preparation before the conversion, run in the working directory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    /// Run FFmpeg with these arguments (placeholders as in [`JobSpec::args`]), e.g. to
    /// extract a subtitle track.
    Ffmpeg(Vec<String>),
    /// Extract the fonts attached to an input into `dir`, each as `<position>-<name>`.
    Fonts { input: usize, dir: String },
}

/// What a worker receives.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobSpec {
    /// FFmpeg arguments, without the program name.
    pub args: Vec<String>,
    /// File names of the inputs (`@input<n>`), for URLs and messages.
    pub inputs: Vec<String>,
    /// Files to put in the working directory before running, relative to it.
    pub files: Vec<String>,
    /// Steps to run before the conversion.
    #[serde(default)]
    pub prepare: Vec<Step>,
    /// Extension of the output file, e.g. `mp4`.
    pub output_ext: String,
    /// What's being converted, for messages: `path/in/library.mkv: profile`.
    pub label: String,
    /// The source's duration in seconds, for progress.
    #[serde(default)]
    pub duration: Option<f64>,
}

/// How far a job has got.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    /// Still preparing subtitles and fonts.
    pub preparing: bool,
    /// Seconds of the video converted so far.
    pub done_secs: Option<f64>,
}

/// A job's progress as it's reported, with the first measurement for estimating speed.
#[derive(Debug, Clone, Copy, Default)]
pub struct Live {
    pub progress: Progress,
    first: Option<(Instant, f64)>,
    last: Option<(Instant, f64)>,
}

impl Live {
    pub fn report(&mut self, p: Progress) {
        self.progress = p;
        if let Some(d) = p.done_secs {
            let now = Instant::now();
            if self.first.is_none() {
                self.first = Some((now, d));
            }
            self.last = Some((now, d));
        }
    }

    /// Percent done and seconds left, for a video of `duration` seconds. The time left
    /// needs 20 s of measurements.
    pub fn estimate(&self, duration: Option<f64>) -> (Option<f64>, Option<f64>) {
        let (Some(total), Some((_, done))) = (duration.filter(|d| *d > 0.0), self.last) else {
            return (None, None);
        };
        let percent = (done / total * 100.0).clamp(0.0, 100.0);
        let left = match (self.first, self.last) {
            (Some((t0, d0)), Some((t1, d1))) if (t1 - t0).as_secs() >= 20 && d1 > d0 => {
                let speed = (d1 - d0) / (t1 - t0).as_secs_f64();
                Some(((total - done).max(0.0) / speed).max(0.0))
            }
            _ => None,
        };
        (Some(percent), left)
    }
}

pub type SharedLive = Arc<Mutex<Live>>;

/// Options making FFmpeg write its progress to stdout every few seconds.
pub const PROGRESS_ARGS: [&str; 4] = ["-progress", "pipe:1", "-stats_period", "5"];

/// Read FFmpeg's `-progress pipe:1` output from `child` in the background, reporting
/// it to `live`.
pub fn read_progress(child: &mut Child, live: SharedLive) {
    let Some(stdout) = child.stdout.take() else {
        return;
    };
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(us) = line
                .strip_prefix("out_time_us=")
                .and_then(|v| v.trim().parse::<f64>().ok())
                && us >= 0.0
            {
                let mut l = live.lock().unwrap_or_else(|e| e.into_inner());
                l.report(Progress {
                    preparing: false,
                    done_secs: Some(us / 1e6),
                });
            }
        }
    });
}

impl JobSpec {
    /// Check that the job's files stay inside the working directory.
    pub fn validate(&self) -> Result<(), String> {
        let fonts = self.prepare.iter().filter_map(|s| match s {
            Step::Fonts { dir, .. } => Some(dir),
            Step::Ffmpeg(_) => None,
        });
        for f in self.files.iter().chain(fonts) {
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
    /// How to finish the job if its result arrives after a restart, when nobody's waiting
    /// for it (ADR-0012).
    pub finish: Option<Finish>,
}

/// Putting a finished output in place and recording it, as a run would have.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Finish {
    /// The final output, which the partial file is renamed to.
    pub output: PathBuf,
    /// The state file to write, and its contents.
    pub state_file: PathBuf,
    pub state: String,
    /// The history file and the entry to add, completed with when, where and how long.
    #[serde(default)]
    pub history: Option<(PathBuf, crate::history::Entry)>,
}

impl Finish {
    pub fn apply(&self, partial: &Path) -> Result<(), String> {
        std::fs::rename(partial, &self.output)
            .map_err(|e| format!("can't create {}: {e}", self.output.display()))?;
        if let Some(dir) = self.state_file.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        std::fs::write(&self.state_file, &self.state)
            .map_err(|e| format!("can't save state {}: {e}", self.state_file.display()))
    }
}

impl Job {
    /// What makes two jobs the same: the command, the inputs, and the source's identity
    /// and result (in `finish`). A job matching one restored after a restart can take
    /// over its worker's conversion.
    pub fn key(&self) -> String {
        serde_json::to_string(&(&self.spec, &self.inputs, &self.finish)).expect("serializes")
    }

    /// Whether `other` does the same work as this job: the same video (as recorded in the
    /// state it would write) converted with the same plan into the same output. What the
    /// job is given may differ between runs (fonts from the store, which keeps learning,
    /// and their order), so the command and files aren't compared. Jobs without a
    /// recorded source compare by [`Job::key`].
    pub fn same_work(&self, other: &Job) -> bool {
        let essence = |f: &Finish| {
            let v: serde_json::Value = serde_json::from_str(&f.state).ok()?;
            let source = v.get("source").filter(|s| !s.is_null())?.clone();
            Some((source, v.get("plan_key").cloned()))
        };
        match (&self.finish, &other.finish) {
            (Some(a), Some(b)) => match (essence(a), essence(b)) {
                (Some(x), Some(y)) => {
                    self.spec.label == other.spec.label
                        && a.output == b.output
                        && a.state_file == b.state_file
                        && x == y
                }
                _ => self.key() == other.key(),
            },
            _ => self.key() == other.key(),
        }
    }

    /// Run the job on this machine. Returns warnings about the result (fonts that were
    /// replaced).
    pub fn run_here(&self, live: &SharedLive) -> Result<Vec<String>, String> {
        let report = |p: Progress| live.lock().unwrap_or_else(|e| e.into_inner()).report(p);
        report(Progress {
            preparing: true,
            done_secs: None,
        });
        // FFmpeg runs in the working directory, so relative paths (a library given
        // relative to the config file) must be made absolute.
        let absolute = |p: &Path| {
            std::path::absolute(p)
                .unwrap_or_else(|_| p.to_path_buf())
                .to_string_lossy()
                .into_owned()
        };
        let inputs = Inputs {
            path: &|n| self.inputs.get(n).map(|p| absolute(p)).unwrap_or_default(),
            options: &[],
        };
        for step in &self.spec.prepare {
            match step {
                Step::Ffmpeg(args) => {
                    let out = ffmpeg(&resolve(args, &inputs, ""), &self.work)
                        .output()
                        .map_err(|e| format!("can't run ffmpeg: {e}"))?;
                    if !out.status.success() {
                        return Err(format!(
                            "can't prepare subtitles: {}",
                            last_lines(&out.stderr)
                        ));
                    }
                }
                Step::Fonts { input, dir } => {
                    dump_fonts(&(inputs.path)(*input), &[], &self.work.join(dir))?;
                }
            }
        }
        report(Progress::default());
        let mut args: Vec<String> = PROGRESS_ARGS.map(String::from).to_vec();
        args.extend(resolve(&self.spec.args, &inputs, &absolute(&self.output)));
        let mut child = ffmpeg(&args, &self.work)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("can't run ffmpeg: {e}"))?;
        read_progress(&mut child, Arc::clone(live));
        let mut stderr = Vec::new();
        if let Some(mut e) = child.stderr.take() {
            let _ = e.read_to_end(&mut stderr);
        }
        let status = child.wait().map_err(|e| format!("can't run ffmpeg: {e}"))?;
        let out = std::process::Output {
            status,
            stdout: Vec::new(),
            stderr,
        };
        if out.status.success() {
            Ok(crate::fonts::substitutions(
                &String::from_utf8_lossy(&out.stderr),
                &self.work.join("fonts"),
            ))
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

/// How a job's inputs are reached: their paths or URLs, and options FFmpeg needs before
/// each (for URLs: the token, reconnecting).
pub struct Inputs<'a> {
    pub path: &'a dyn Fn(usize) -> String,
    pub options: &'a [String],
}

/// `args` with `@input<n>` and `@output` replaced, and the input options put before each
/// input.
pub fn resolve(args: &[String], inputs: &Inputs, output: &str) -> Vec<String> {
    let input = |a: &str| {
        a.strip_prefix("@input")
            .and_then(|n| n.parse::<usize>().ok())
    };
    let mut out = Vec::with_capacity(args.len() + 8);
    for (i, a) in args.iter().enumerate() {
        if a == "-i" && args.get(i + 1).is_some_and(|n| input(n).is_some()) {
            out.extend(inputs.options.iter().cloned());
        }
        if a == "@output" {
            out.push(output.to_owned());
        } else if let Some(n) = input(a) {
            out.push((inputs.path)(n));
        } else {
            out.push(a.clone());
        }
    }
    out
}

/// An FFmpeg command running in `dir`, without stdin and stdout.
pub fn ffmpeg(args: &[String], dir: &Path) -> Command {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    cmd
}

/// Extract the attachments (fonts) of `input`, a path or URL read with `options`, into
/// `dir`. Files often attach two fonts under the same filename; extracting by name would
/// stop at the duplicate (or, with -y, overwrite one with the other), so each is saved as
/// `<position>-<filename>`. The directory is created even if there are none.
pub fn dump_fonts(input: &str, options: &[String], dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("can't create {}: {e}", dir.display()))?;
    let out = Command::new("ffprobe")
        .args(["-v", "error"])
        .args(options)
        .args(["-select_streams", "t"])
        .args(["-show_entries", "stream_tags=filename", "-of", "csv=p=0"])
        .arg(input)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("can't run ffprobe: {e}"))?;
    if !out.status.success() {
        return Err(format!("can't list the fonts: {}", last_lines(&out.stderr)));
    }
    let names: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim().replace('/', "_"))
        .collect();
    if names.is_empty() {
        return Ok(());
    }
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-nostdin", "-y", "-v", "quiet"]);
    for (i, name) in names.iter().enumerate() {
        let name = if name.is_empty() { "font" } else { name };
        cmd.arg(format!("-dump_attachment:t:{i}"))
            .arg(dir.join(format!("{i}-{name}")));
    }
    // FFmpeg exits with an error after dumping (there's no output); the files are what
    // counts.
    let _ = cmd
        .args(options)
        .arg("-i")
        .arg(input)
        .args(["-t", "0", "-f", "null", "-"])
        .stdin(Stdio::null())
        .output();
    Ok(())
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
/// With `-loglevel level+...`, only warnings and errors count, without their level tag.
pub fn last_lines(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let tagged = text.contains("[info] ") || text.contains("[verbose] ");
    let lines: Vec<String> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| {
            if !tagged {
                return Some(l.to_owned());
            }
            ["[warning] ", "[error] ", "[fatal] ", "[panic] "]
                .iter()
                .find(|tag| l.contains(**tag))
                .map(|tag| l.replacen(tag, "", 1))
        })
        .collect();
    lines[lines.len().saturating_sub(3)..].join(" / ")
}

/// For jobs that burn in subtitles: log at info level with level tags (and no progress
/// lines), so libass's font choices can be checked afterwards.
pub fn log_font_choices(args: &mut Vec<String>) {
    if !args.iter().any(|a| a.contains("subtitles=")) {
        return;
    }
    if let Some(i) = args.iter().position(|a| a == "-loglevel") {
        if let Some(level) = args.get_mut(i + 1) {
            *level = "level+info".into();
        }
        args.insert(i, "-nostats".into());
    }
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
            prepare: vec![],
            output_ext: "mp4".into(),
            label: "a.mkv: pi".into(),
            duration: None,
        }
    }

    #[test]
    fn placeholders_are_replaced() {
        let s = spec(&[]);
        let local = Inputs {
            path: &|n| format!("/v/{n}"),
            options: &[],
        };
        assert_eq!(
            resolve(&s.args, &local, "out.mp4"),
            [
                "-i",
                "/v/0",
                "-i",
                "/v/1",
                "-vf",
                "subtitles=s.ass",
                "out.mp4"
            ]
        );
        let opts = ["-headers".to_string(), "x".to_string()];
        let remote = Inputs {
            path: &|n| format!("http://x/{n}"),
            options: &opts,
        };
        assert_eq!(
            resolve(&s.args, &remote, "out.mp4"),
            [
                "-headers",
                "x",
                "-i",
                "http://x/0",
                "-headers",
                "x",
                "-i",
                "http://x/1",
                "-vf",
                "subtitles=s.ass",
                "out.mp4"
            ]
        );
    }

    #[test]
    fn tagged_logs_keep_only_problems() {
        let log = b"[info] Input #0\n[Parsed_subtitles_0 @ 0x1] [info] fontselect: x\n\
[h264 @ 0x2] [error] bad thing\n[info] frame= 1\n[fatal] Conversion failed!\n[info] bye\n";
        assert_eq!(
            last_lines(log),
            "[h264 @ 0x2] bad thing / Conversion failed!"
        );
        assert_eq!(last_lines(b"a\nb\nc\nd\n"), "b / c / d");
        let mut args: Vec<String> = ["-loglevel", "warning", "-vf", "subtitles=filename=s.ass"]
            .map(String::from)
            .to_vec();
        log_font_choices(&mut args);
        assert_eq!(
            args,
            [
                "-nostats",
                "-loglevel",
                "level+info",
                "-vf",
                "subtitles=filename=s.ass"
            ]
        );
        let mut plain: Vec<String> = ["-loglevel", "warning"].map(String::from).to_vec();
        log_font_choices(&mut plain);
        assert_eq!(plain, ["-loglevel", "warning"]);
    }

    #[test]
    fn progress_estimates() {
        let mut live = Live::default();
        assert_eq!(live.estimate(Some(100.0)), (None, None));
        let t0 = Instant::now();
        live.first = Some((t0, 10.0));
        live.last = Some((t0 + std::time::Duration::from_secs(10), 15.0));
        // too early for a speed
        assert_eq!(live.estimate(Some(100.0)), (Some(15.0), None));
        live.last = Some((t0 + std::time::Duration::from_secs(40), 30.0));
        // 20 s of video in 40 s: 0.5x, 70 s of video left: 140 s
        let (percent, left) = live.estimate(Some(100.0));
        assert_eq!(percent, Some(30.0));
        assert!((left.unwrap() - 140.0).abs() < 0.01);
        assert_eq!(live.estimate(None), (None, None));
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
        let mut s = spec(&[]);
        s.prepare = vec![Step::Fonts {
            input: 0,
            dir: "../fonts".into(),
        }];
        assert!(s.validate().is_err());
    }
}

#[cfg(test)]
mod font_tests {
    use super::dump_fonts;
    use std::process::Command;

    #[test]
    fn every_attachment_is_extracted() {
        let Ok(out) = Command::new("ffmpeg").arg("-version").output() else {
            return;
        };
        if !out.status.success() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("makeplay-fonts-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("fonts")).unwrap();
        // stand-in "fonts": the content doesn't matter for extraction; "a2" is a different
        // font attached under the same name as "a"
        for name in ["a.ttf", "b.ttf", "c.ttf"] {
            std::fs::write(dir.join(name), name).unwrap();
        }
        std::fs::create_dir_all(dir.join("other")).unwrap();
        std::fs::write(dir.join("other/a.ttf"), "a2").unwrap();
        let video = dir.join("v.mkv");
        let ok = Command::new("ffmpeg")
            .current_dir(&dir)
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=d=1:s=64x64",
            ])
            .args([
                "-attach",
                "a.ttf",
                "-attach",
                "b.ttf",
                "-attach",
                "other/a.ttf",
                "-attach",
                "c.ttf",
            ])
            .args(["-metadata:s:t", "mimetype=font/ttf", "-c:v", "mpeg4"])
            .arg(&video)
            .status()
            .unwrap()
            .success();
        assert!(ok);
        dump_fonts(&video.to_string_lossy(), &[], &dir.join("fonts")).unwrap();
        let mut found: Vec<(String, String)> = std::fs::read_dir(dir.join("fonts"))
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (
                    e.file_name().to_string_lossy().into_owned(),
                    std::fs::read_to_string(e.path()).unwrap(),
                )
            })
            .collect();
        found.sort();
        let expected = [
            ("0-a.ttf", "a.ttf"),
            ("1-b.ttf", "b.ttf"),
            ("2-a.ttf", "a2"),
            ("3-c.ttf", "c.ttf"),
        ];
        assert_eq!(found, expected.map(|(n, c)| (n.to_string(), c.to_string())));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
