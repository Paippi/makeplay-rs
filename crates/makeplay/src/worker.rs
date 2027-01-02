//! `makeplay worker`: convert jobs for a coordinator while this machine is on (ADR-0012).
//!
//! The worker asks the coordinator for a job, downloads the prepared files, runs FFmpeg
//! with the source read over HTTP, and uploads the result. It sends a heartbeat every 10
//! seconds; when stopped (SIGTERM, Ctrl-C) it kills FFmpeg and gives the job back.

use crate::coordinator::{Hello, POLL};
use crate::fonts::{self, Problem};
use crate::job::{
    Inputs, JobSpec, PROGRESS_ARGS, PROTOCOL, Progress, SharedLive, Step, dump_fonts, ffmpeg,
    last_lines, read_progress, resolve,
};
use crate::pool::Offer;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use ureq::Agent;

const HEARTBEAT: Duration = Duration::from_secs(10);
/// How long to carry on while the coordinator can't be reached (it's restarting, say).
/// It remembers handed-out jobs across restarts, so the work isn't lost.
const OUTAGE: Duration = Duration::from_secs(300);

static STOP: AtomicBool = AtomicBool::new(false);
/// Built-in workers (ADR-0018) leave the telling to the coordinator's log.
static QUIET: AtomicBool = AtomicBool::new(false);

/// `println!`, unless this is a built-in worker.
macro_rules! say {
    ($($arg:tt)*) => {
        if !QUIET.load(Ordering::Relaxed) {
            println!($($arg)*);
        }
    };
}

fn stopping() -> bool {
    STOP.load(Ordering::Relaxed)
}

/// Sleep up to `d`, waking early when stopping.
fn nap(d: Duration) {
    let until = Instant::now() + d;
    while !stopping() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(200));
    }
}

pub struct WorkerOptions {
    /// The coordinator, e.g. `http://192.168.0.2:8740`.
    pub server: String,
    pub token: String,
    /// This worker's name in the coordinator's log.
    pub name: String,
    /// Switch to a new version of makeplay between jobs when its program file is
    /// replaced (ADR-0019).
    pub switch: bool,
}

enum AskError {
    /// Wrong token or version: retrying won't help.
    Fatal(String),
    Again(String),
}

struct Client {
    agent: Agent,
    server: String,
    auth: String,
    /// What this machine lacks, told to the coordinator with every request for a job.
    problems: Vec<Problem>,
}

impl Client {
    fn url(&self, path: &str) -> String {
        format!("{}/v1/{path}", self.server)
    }

    fn post(&self, path: &str, body: &str) -> Result<u16, String> {
        self.agent
            .post(self.url(path))
            .header("Authorization", &self.auth)
            .send(body)
            .map(|r| r.status().as_u16())
            .map_err(|e| e.to_string())
    }

    fn ask(&self, name: &str) -> Result<Option<Offer>, AskError> {
        let hello = Hello {
            protocol: PROTOCOL,
            worker: name.to_owned(),
            lacks: self.problems.iter().map(|p| p.lack).collect(),
            problems: self.problems.iter().map(|p| p.message.clone()).collect(),
            version: crate::selfupdate::VERSION.to_owned(),
        };
        let mut response = self
            .agent
            .post(self.url("next"))
            .header("Authorization", &self.auth)
            .send_json(&hello)
            .map_err(|e| AskError::Again(e.to_string()))?;
        match response.status().as_u16() {
            200 => response
                .body_mut()
                .read_json()
                .map(Some)
                .map_err(|e| AskError::Again(format!("bad job: {e}"))),
            204 => Ok(None),
            401 => Err(AskError::Fatal("the coordinator rejected the token".into())),
            409 => Err(AskError::Fatal(
                response
                    .body_mut()
                    .read_to_string()
                    .unwrap_or_else(|_| "protocol mismatch".into()),
            )),
            s => Err(AskError::Again(format!("HTTP {s}"))),
        }
    }

    fn download(&self, path: &str, to: &Path) -> Result<(), String> {
        let mut response = self
            .agent
            .get(self.url(path))
            .header("Authorization", &self.auth)
            .call()
            .map_err(|e| e.to_string())?;
        if response.status() != 200 {
            return Err(format!("HTTP {}", response.status()));
        }
        if let Some(dir) = to.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let mut file = File::create(to).map_err(|e| e.to_string())?;
        std::io::copy(&mut response.body_mut().as_reader(), &mut file)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Upload the output. `Ok(false)`: the job isn't ours any more.
    fn upload(&self, lease: u64, file: &Path) -> Result<bool, String> {
        let f = File::open(file).map_err(|e| e.to_string())?;
        let size = f.metadata().map_err(|e| e.to_string())?.len();
        let mut response = self
            .agent
            .put(self.url(&format!("leases/{lease}/output")))
            .header("Authorization", &self.auth)
            .header("X-Makeplay-Size", size.to_string())
            .send(f)
            .map_err(|e| e.to_string())?;
        match response.status().as_u16() {
            200 => Ok(true),
            410 => Ok(false),
            s => Err(format!(
                "HTTP {s}: {}",
                response.body_mut().read_to_string().unwrap_or_default()
            )),
        }
    }
}

/// Ask for and convert jobs until stopped (SIGTERM, Ctrl-C): `makeplay worker`.
pub fn run(opts: WorkerOptions) -> Result<(), String> {
    ctrlc::set_handler(|| STOP.store(true, Ordering::Relaxed))
        .map_err(|e| format!("can't handle signals: {e}"))?;
    serve(opts)
}

/// A worker built into a coordinator's process (ADR-0018): the same worker, reaching the
/// coordinator over HTTP on this machine, in the background until the process ends.
pub fn start_builtin(opts: WorkerOptions) {
    QUIET.store(true, Ordering::Relaxed);
    std::thread::spawn(move || {
        if let Err(e) = serve(opts) {
            eprintln!("built-in worker stopped: {e}");
        }
    });
}

fn serve(opts: WorkerOptions) -> Result<(), String> {
    let config = Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_per_read(Some(POLL + Duration::from_secs(35)))
        .timeout_per_write(Some(Duration::from_secs(60)))
        .build();
    let client = Arc::new(Client {
        agent: Agent::new_with_config(config),
        server: opts.server.trim_end_matches('/').to_owned(),
        auth: format!("Bearer {}", opts.token),
        problems: fonts::check(),
    });
    for p in &client.problems {
        say!("problem: {}", p.message);
    }

    say!(
        "worker {} (makeplay {}): taking jobs from {}",
        opts.name,
        crate::selfupdate::VERSION,
        client.server
    );
    let bye = serde_json::to_string(&Hello {
        protocol: PROTOCOL,
        worker: opts.name.clone(),
        lacks: vec![],
        problems: vec![],
        version: crate::selfupdate::VERSION.to_owned(),
    })
    .expect("serializes");
    // between jobs, a replaced program file means a new version to switch to (ADR-0019)
    let mut program = if opts.switch {
        crate::selfupdate::Program::current()
    } else {
        None
    };
    let mut failures = 0u32;
    while !stopping() {
        if let Some(p) = program.as_mut()
            && p.replaced()
        {
            say!("makeplay was updated; switching to the new version");
            let _ = client.post("bye", &bye);
            // returns only if it failed (and said so): carry on as we are
            let _ = p.switch();
        }
        // Ask in the background, so stopping doesn't wait for the long poll to end.
        let (tx, rx) = std::sync::mpsc::channel();
        let (c, name) = (Arc::clone(&client), opts.name.clone());
        std::thread::spawn(move || {
            let _ = tx.send(c.ask(&name));
        });
        let answer = loop {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(a) => break Some(a),
                Err(_) if stopping() => break None,
                Err(_) => {}
            }
        };
        let Some(answer) = answer else { break };
        match answer {
            Ok(offer) => {
                if failures > 0 {
                    say!("connected to the coordinator again");
                }
                failures = 0;
                if let Some(offer) = offer {
                    // the coordinator may have offered a job just as we were stopped
                    if stopping() {
                        let _ = client.post(&format!("leases/{}/release", offer.lease), "");
                        break;
                    }
                    work(&client, offer);
                }
            }
            Err(AskError::Fatal(e)) => return Err(e),
            Err(AskError::Again(e)) => {
                if failures == 0 {
                    say!("can't reach the coordinator ({e}); retrying");
                }
                failures += 1;
                nap(Duration::from_secs((5 * u64::from(failures)).min(60)));
            }
        }
    }
    let _ = client.post("bye", &bye);
    say!("stopped");
    Ok(())
}

/// Percent-encode a file name for a URL path.
fn encode(name: &str) -> String {
    name.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The URL of a job's input on the coordinator.
fn input_url(spec: &JobSpec, client: &Client, lease: u64, n: usize) -> String {
    let name = spec.inputs.get(n).map(String::as_str).unwrap_or("input");
    client.url(&format!("leases/{lease}/inputs/{n}/{}", encode(name)))
}

/// Options for FFmpeg reading from the coordinator: the token, and reconnecting after
/// network errors.
fn input_options(client: &Client) -> Vec<String> {
    [
        "-headers",
        &format!("Authorization: {}\r\n", client.auth),
        "-reconnect",
        "1",
        "-reconnect_on_network_error",
        "1",
        // waits of 1, 2, 4 ... 128 s: over four minutes in all, enough for a restart
        "-reconnect_delay_max",
        "128",
    ]
    .map(String::from)
    .to_vec()
}

/// A working directory removed on drop.
struct WorkDir(PathBuf);

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn work(client: &Client, offer: Offer) {
    let Offer { lease, job } = offer;
    let started = Instant::now();
    say!("converting {}", job.label);
    match convert(client, lease, &job) {
        Ok(true) => say!(
            "done in {}: {}",
            crate::report::duration(started.elapsed()),
            job.label
        ),
        Ok(false) => say!("the coordinator took {} back", job.label),
        Err(e) if stopping() => {
            let _ = client.post(&format!("leases/{lease}/release"), "");
            say!("stopping: gave {} back ({e})", job.label);
        }
        Err(e) => {
            say!("FAILED {}: {e}", job.label);
            let _ = client.post(&format!("leases/{lease}/fail"), &e);
        }
    }
}

/// How a supervised FFmpeg run ended.
enum Ended {
    /// With libass's font choices from the log.
    Done(String),
    Failed(String),
    /// The coordinator took the job back.
    TakenBack,
}

/// Run `cmd`, sending heartbeats for `lease` meanwhile. Kills it when stopping, when the
/// coordinator takes the job back, or when the coordinator has been unreachable for
/// longer than a lease.
fn supervise(
    client: &Client,
    lease: u64,
    mut cmd: Command,
    beats: &mut Heartbeats,
) -> Result<Ended, String> {
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("can't run ffmpeg: {e}"))?;
    let stderr = collect(&mut child);
    read_progress(&mut child, Arc::clone(&beats.live));
    let kill = |child: &mut Child| {
        let _ = child.kill();
        let _ = child.wait();
    };
    loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            // let the reader thread finish
            std::thread::sleep(Duration::from_millis(100));
            let log = stderr.lock().unwrap_or_else(|e| e.into_inner());
            if status.success() {
                return Ok(Ended::Done(log.fonts.join("\n")));
            }
            return Ok(Ended::Failed(last_lines(&log.tail)));
        }
        if stopping() {
            kill(&mut child);
            return Err("stopped".into());
        }
        match beats.beat(client, lease) {
            Beat::Ok => {}
            Beat::Gone => {
                kill(&mut child);
                return Ok(Ended::TakenBack);
            }
            Beat::Lost => {
                kill(&mut child);
                return Err("lost the coordinator".into());
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

enum Beat {
    Ok,
    Gone,
    Lost,
}

/// Heartbeats every [`HEARTBEAT`], tolerating short outages.
struct Heartbeats {
    last: Instant,
    unreachable_since: Option<Instant>,
    /// Progress to report.
    live: SharedLive,
}

impl Heartbeats {
    fn new() -> Self {
        Self {
            last: Instant::now(),
            unreachable_since: None,
            live: SharedLive::default(),
        }
    }

    fn report(&self, p: Progress) {
        self.live
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .report(p);
    }

    fn beat(&mut self, client: &Client, lease: u64) -> Beat {
        if self.last.elapsed() < HEARTBEAT {
            return Beat::Ok;
        }
        self.last = Instant::now();
        let progress = self.live.lock().unwrap_or_else(|e| e.into_inner()).progress;
        let body = serde_json::to_string(&progress).expect("serializes");
        match client.post(&format!("leases/{lease}/heartbeat"), &body) {
            Ok(200) => {
                if self.unreachable_since.take().is_some() {
                    say!("the coordinator is back; carrying on");
                }
                Beat::Ok
            }
            Ok(410) => Beat::Gone,
            _ => {
                // The coordinator may be restarting: it keeps the job, and FFmpeg
                // reconnects too. A long outage means it's gone.
                let since = *self.unreachable_since.get_or_insert_with(|| {
                    say!("can't reach the coordinator; carrying on for now");
                    Instant::now()
                });
                if since.elapsed() >= OUTAGE {
                    Beat::Lost
                } else {
                    Beat::Ok
                }
            }
        }
    }
}

/// Prepare, convert and upload. `Ok(false)`: the coordinator took the job back.
fn convert(client: &Client, lease: u64, job: &JobSpec) -> Result<bool, String> {
    job.validate()?;
    let dir = WorkDir(
        std::env::temp_dir().join(format!("makeplay-worker-{}-{lease}", std::process::id())),
    );
    let _ = std::fs::remove_dir_all(&dir.0);
    std::fs::create_dir_all(&dir.0)
        .map_err(|e| format!("can't create {}: {e}", dir.0.display()))?;
    for (n, f) in job.files.iter().enumerate() {
        client
            .download(&format!("leases/{lease}/files/{n}"), &dir.0.join(f))
            .map_err(|e| format!("can't download {f}: {e}"))?;
    }

    let options = input_options(client);
    let url = |n: usize| input_url(job, client, lease, n);
    let inputs = Inputs {
        path: &url,
        options: &options,
    };
    let mut beats = Heartbeats::new();
    beats.report(Progress {
        preparing: true,
        done_secs: None,
    });
    for step in &job.prepare {
        match step {
            Step::Ffmpeg(args) => {
                let cmd = ffmpeg(&resolve(args, &inputs, ""), &dir.0);
                match supervise(client, lease, cmd, &mut beats)? {
                    Ended::Done(_) => {}
                    Ended::Failed(e) => return Err(format!("can't prepare subtitles: {e}")),
                    Ended::TakenBack => return Ok(false),
                }
            }
            Step::Fonts { input, dir: fonts } => {
                dump_fonts(&url(*input), &options, &dir.0.join(fonts))?;
            }
        }
    }

    let output = format!("output.{}", job.output_ext);
    beats.report(Progress::default());
    let mut args: Vec<String> = PROGRESS_ARGS.map(String::from).to_vec();
    args.extend(resolve(&job.args, &inputs, &output));
    let cmd = ffmpeg(&args, &dir.0);
    match supervise(client, lease, cmd, &mut beats)? {
        Ended::Done(fonts) => {
            let warnings = fonts::substitutions(&fonts, &dir.0.join("fonts"));
            if !warnings.is_empty() {
                for w in &warnings {
                    say!("{}: {w}", job.label);
                }
                let body = serde_json::to_string(&warnings).expect("serializes");
                let _ = client.post(&format!("leases/{lease}/warnings"), &body);
            }
        }
        Ended::Failed(e) => return Err(format!("ffmpeg failed: {e}")),
        Ended::TakenBack => return Ok(false),
    }

    let file = dir.0.join(&output);
    let started = Instant::now();
    loop {
        match client.upload(lease, &file) {
            Ok(ours) => return Ok(ours),
            Err(e) if started.elapsed() < OUTAGE && !stopping() => {
                say!("upload failed ({e}), retrying");
                nap(Duration::from_secs(10));
            }
            Err(e) => return Err(format!("can't upload: {e}")),
        }
    }
}

/// What's kept of a child's error output.
#[derive(Default)]
struct Captured {
    /// The last 64 KiB.
    tail: Vec<u8>,
    /// Every line with libass's font choices.
    fonts: Vec<String>,
}

/// Read a child's stderr in the background.
fn collect(child: &mut Child) -> Arc<Mutex<Captured>> {
    let buf = Arc::new(Mutex::new(Captured::default()));
    if let Some(mut stderr) = child.stderr.take() {
        let buf = Arc::clone(&buf);
        std::thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            let mut line = Vec::new();
            while let Ok(n) = stderr.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                let mut b = buf.lock().unwrap_or_else(|e| e.into_inner());
                b.tail.extend_from_slice(&chunk[..n]);
                let excess = b.tail.len().saturating_sub(64 * 1024);
                b.tail.drain(..excess);
                for &c in &chunk[..n] {
                    if c == b'\n' || c == b'\r' {
                        let text = String::from_utf8_lossy(&line);
                        if text.contains("fontselect:") && b.fonts.len() < 2000 {
                            b.fonts.push(text.into_owned());
                        }
                        line.clear();
                    } else if line.len() < 4096 {
                        line.push(c);
                    }
                }
            }
        });
    }
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inputs_become_urls() {
        let client = Client {
            agent: Agent::new_with_defaults(),
            server: "http://srv:8740".into(),
            auth: "Bearer t".into(),
            problems: vec![],
        };
        let spec = JobSpec {
            args: vec![],
            inputs: vec!["Fire Force 01.mkv".into(), "a.en.srt".into()],
            files: vec![],
            prepare: vec![],
            output_ext: "mp4".into(),
            label: String::new(),
            duration: None,
        };
        assert_eq!(
            input_url(&spec, &client, 7, 0),
            "http://srv:8740/v1/leases/7/inputs/0/Fire%20Force%2001.mkv"
        );
        assert_eq!(
            input_url(&spec, &client, 7, 1),
            "http://srv:8740/v1/leases/7/inputs/1/a.en.srt"
        );
        assert_eq!(input_options(&client)[1], "Authorization: Bearer t\r\n");
    }
}
