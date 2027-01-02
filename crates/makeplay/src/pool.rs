//! Conversion slots: one per connected worker (ADR-0012, ADR-0018). The coordinator never
//! converts itself; conversions on its own machine are done by a worker too (a
//! `makeplay worker` service, or one built into the process, reached the same way).
//!
//! A video's conversion calls [`Pool::convert`], which waits for a worker. Workers ask
//! for jobs through the coordinator's HTTP server, which calls the `worker_*` methods. A
//! job handed to a worker is leased: it goes back to the queue when the worker stops
//! sending heartbeats or gives it back, and to another worker if its FFmpeg fails.
//!
//! Leased jobs are saved in the jobs folder, so after a restart the coordinator still
//! knows them: their workers carry on, and the job is matched up again when the scan
//! gets to its video, or finished by the coordinator if the result arrives first.

use crate::fonts::{Lack, needs};
use crate::job::{Finish, Job, JobSpec, Progress, SharedLive};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// A worker silent this long has lost its job.
pub const LEASE: Duration = Duration::from_secs(60);
/// How long an output made by a job from before a restart sends a run that makes a new
/// job for it to look again: longer than deciding on a video takes.
const MADE_RECENTLY: Duration = Duration::from_secs(600);
/// A worker counts as connected this long after its last request.
const SEEN: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq)]
enum State {
    Waiting,
    Leased {
        lease: u64,
        worker: String,
        seen: Instant,
    },
    Uploading {
        lease: u64,
        worker: String,
    },
    Done {
        worker: String,
    },
    WorkerFailed {
        worker: String,
        error: String,
    },
}

struct Entry {
    job: Arc<Job>,
    state: State,
    /// Workers it failed on, with their errors. They aren't offered it again.
    failed: Vec<(String, String)>,
    /// A video's run is waiting for it. Jobs restored after a restart have no owner until
    /// the scan gets to their video.
    owned: bool,
    /// What a machine needs to run it.
    needs: Vec<Lack>,
    /// Since when it's been running, and how far it's got.
    started: Option<Instant>,
    live: SharedLive,
    /// What the worker warned about its result.
    warnings: Vec<String>,
    /// A job from before a restart made the same output while this one was waiting: its
    /// run looks at the video again instead ([`SUPERSEDED`]).
    superseded: bool,
}

/// Outputs that jobs from before a restart are still making (a worker carries them on).
fn held_outputs(inner: &Inner) -> Vec<PathBuf> {
    inner
        .jobs
        .values()
        .filter(|e| !e.owned && matches!(e.state, State::Leased { .. } | State::Uploading { .. }))
        .filter_map(|e| e.job.finish.as_ref().map(|f| f.output.clone()))
        .collect()
}

/// A waiting job for an output a job from before a restart is still making is held back:
/// when that one is done, the run looks again ([`SUPERSEDED`]) rather than converting the
/// same video twice at once.
fn is_held(e: &Entry, held: &[PathBuf]) -> bool {
    e.owned
        && e.job
            .finish
            .as_ref()
            .is_some_and(|f| held.contains(&f.output))
}

/// [`Pool::convert`]'s error when another job for the same output (e.g. one a worker
/// carried on from before a restart) made it while this one waited or ran. Its run
/// decides again from what's recorded now: the result may be all it needed (only unused
/// subtitle files changed meanwhile), or not (the subtitles it burns changed).
pub const SUPERSEDED: &str = "another job made this output meanwhile";

impl Entry {
    fn new(job: Job, state: State, owned: bool) -> Self {
        Self {
            needs: needs(&job.spec.args),
            job: Arc::new(job),
            state,
            failed: Vec::new(),
            owned,
            started: None,
            live: SharedLive::default(),
            warnings: Vec::new(),
            superseded: false,
        }
    }

    /// It starts running now, from the beginning.
    fn start(&mut self) {
        self.started = Some(Instant::now());
        self.live = SharedLive::default();
    }
}

/// Whether a machine lacking `lacks` can run a job needing `needs`.
fn can_run(needs: &[Lack], lacks: &[Lack]) -> bool {
    !needs.iter().any(|n| lacks.contains(n))
}

/// A leased job, as saved in the jobs folder.
#[derive(Serialize, Deserialize)]
struct Saved {
    lease: u64,
    worker: String,
    spec: JobSpec,
    inputs: Vec<PathBuf>,
    output: PathBuf,
    finish: Option<Finish>,
    /// When the worker started it, in seconds since 1970, so a restart doesn't lose it.
    #[serde(default)]
    started: Option<u64>,
}

/// An `Instant` as seconds since 1970, and back.
fn to_unix(t: Instant) -> u64 {
    crate::history::now().saturating_sub(t.elapsed().as_secs())
}

fn from_unix(secs: u64) -> Instant {
    let ago = crate::history::now().saturating_sub(secs);
    Instant::now()
        .checked_sub(Duration::from_secs(ago))
        .unwrap_or_else(Instant::now)
}

#[derive(Default)]
struct Inner {
    jobs: BTreeMap<u64, Entry>,
    next_id: u64,
    /// Outputs jobs from before a restart made without a run, and when: a run that
    /// decided on its video before that (and so makes its job only now) looks again.
    made_after_restart: HashMap<PathBuf, Instant>,
    /// Workers waiting for a job right now, with what they lack.
    idle: Vec<(String, Vec<Lack>)>,
    seen: HashMap<String, Instant>,
    /// Problems each worker reported, to log changes.
    problems: HashMap<String, Vec<String>>,
    /// Each worker's makeplay version, as it last said.
    versions: HashMap<String, String>,
    /// What each worker lacks, as it last said.
    lacks: HashMap<String, Vec<Lack>>,
}

impl Inner {
    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// Restored jobs that went back to the queue or failed: nobody's waiting for them, so
    /// they're dropped; their video is converted again when the scan gets to it.
    fn drop_unowned_waiting(&mut self) {
        self.jobs.retain(|_, e| {
            e.owned || matches!(e.state, State::Leased { .. } | State::Uploading { .. })
        });
    }

    fn by_lease(&mut self, lease: u64) -> Option<&mut Entry> {
        self.jobs.values_mut().find(|e| match &e.state {
            State::Leased { lease: l, .. } | State::Uploading { lease: l, .. } => *l == lease,
            _ => false,
        })
    }
}

/// What the coordinator is doing, for `makeplay status`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub workers: Vec<WorkerStatus>,
    pub running: Vec<JobStatus>,
    /// Labels of jobs waiting for a worker, oldest first.
    pub waiting: Vec<String>,
    /// The videos in the watch mode's queue that need work, in order (library paths);
    /// they become jobs when a worker is free.
    #[serde(default)]
    pub next_up: Vec<String>,
    /// The coordinator's makeplay version.
    #[serde(default)]
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerStatus {
    pub name: String,
    pub problems: Vec<String>,
    /// Its makeplay version (empty if it didn't say).
    #[serde(default)]
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobStatus {
    pub label: String,
    /// The worker, or `None` for the coordinator itself.
    pub on: Option<String>,
    pub preparing: bool,
    pub uploading: bool,
    pub elapsed_secs: u64,
    pub percent: Option<f64>,
    pub left_secs: Option<f64>,
}

/// A finished conversion: who did it, and how long it took once started (preparation
/// included, waiting for a worker not).
#[derive(Debug, PartialEq)]
pub struct Converted {
    pub by: Option<String>,
    pub secs: f64,
    /// Warnings about the result, e.g. fonts that were replaced.
    pub warnings: Vec<String>,
    /// Keep until the result is recorded (ADR-0019).
    pub finishing: crate::selfupdate::Finishing,
}

/// A job offered to a worker.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Offer {
    pub lease: u64,
    pub job: JobSpec,
}

pub struct Pool {
    inner: Mutex<Inner>,
    cond: Condvar,
    lease: Duration,
    jobs_dir: Option<PathBuf>,
    log: Box<dyn Fn(&str) + Send + Sync>,
    next_up: Mutex<Option<NextUp>>,
}

type NextUp = Box<dyn Fn() -> Vec<String> + Send + Sync>;

impl Pool {
    /// Conversions go to connected workers. `log` gets messages about workers.
    pub fn new(log: impl Fn(&str) + Send + Sync + 'static) -> Self {
        // Lease ids keep growing across restarts, so a worker's old lease can't be
        // mistaken for a new one.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        Self {
            inner: Mutex::new(Inner {
                next_id: now,
                ..Default::default()
            }),
            cond: Condvar::new(),
            lease: LEASE,
            jobs_dir: None,
            log: Box::new(log),
            next_up: Mutex::new(None),
        }
    }

    /// Save leased jobs in `dir`, and take back the ones saved before a restart.
    pub fn with_jobs_dir(mut self, dir: PathBuf) -> Result<Self, String> {
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("can't create {}: {e}", dir.display()))?;
        let mut restored = Vec::new();
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let saved = std::fs::read_to_string(&path)
                .ok()
                .and_then(|t| serde_json::from_str::<Saved>(&t).ok());
            match saved {
                Some(s) => restored.push(s),
                None => {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        {
            let inner = self.inner.get_mut().unwrap_or_else(|e| e.into_inner());
            for s in restored {
                (self.log)(&format!(
                    "{}: {} is still converting it (from before the restart)",
                    s.spec.label, s.worker
                ));
                inner.next_id = inner.next_id.max(s.lease);
                inner.seen.insert(s.worker.clone(), Instant::now());
                let job = Job {
                    work: std::env::temp_dir().join(format!("makeplay-restored-{}", s.lease)),
                    spec: s.spec,
                    inputs: s.inputs,
                    output: s.output,
                    finish: s.finish,
                };
                inner.next_id += 1;
                let id = inner.next_id;
                inner.jobs.insert(id, {
                    let mut e = Entry::new(
                        job,
                        State::Leased {
                            lease: s.lease,
                            worker: s.worker,
                            seen: Instant::now(),
                        },
                        false,
                    );
                    e.start();
                    // it's been running since before the restart
                    if let Some(started) = s.started {
                        e.started = Some(from_unix(started));
                    }
                    e
                });
            }
        }
        self.jobs_dir = Some(dir);
        Ok(self)
    }

    fn save(&self, lease: u64, worker: &str, job: &Job, started: Option<Instant>) {
        let Some(dir) = &self.jobs_dir else { return };
        let saved = Saved {
            lease,
            worker: worker.to_owned(),
            spec: job.spec.clone(),
            inputs: job.inputs.clone(),
            output: job.output.clone(),
            finish: job.finish.clone(),
            started: started.map(to_unix),
        };
        let text = serde_json::to_string_pretty(&saved).expect("serializes");
        if let Err(e) = std::fs::write(dir.join(format!("{lease}.json")), text) {
            (self.log)(&format!("can't save job {lease}: {e}"));
        }
    }

    fn forget(&self, lease: u64) {
        if let Some(dir) = &self.jobs_dir {
            let _ = std::fs::remove_file(dir.join(format!("{lease}.json")));
        }
    }

    /// Labels of jobs restored after a restart that a worker is still on and no run has
    /// taken over yet: they keep a slot busy, though nothing is waiting for them.
    pub fn carried_on(&self) -> Vec<String> {
        self.lock()
            .jobs
            .values()
            .filter(|e| {
                !e.owned && matches!(e.state, State::Leased { .. } | State::Uploading { .. })
            })
            .map(|e| e.job.spec.label.clone())
            .collect()
    }

    /// The partial outputs of leased jobs, which a startup cleanup must leave alone.
    pub fn leased_outputs(&self) -> Vec<PathBuf> {
        self.lock()
            .jobs
            .values()
            .map(|e| e.job.output.clone())
            .collect()
    }

    /// Change how long a silent worker keeps its job (for tests).
    pub fn with_lease(mut self, lease: Duration) -> Self {
        self.lease = lease;
        self
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// How many conversions can run at once now: one per connected worker. At least 1,
    /// so videos are still looked at (and wait for a worker).
    pub fn capacity(&self) -> usize {
        let mut inner = self.lock();
        self.forget_silent(&mut inner);
        inner.seen.len().max(1)
    }

    /// Forget workers that haven't been heard from in a while, logging it, and restored
    /// jobs whose worker went silent.
    pub fn prune(&self) {
        let mut inner = self.lock();
        self.forget_silent(&mut inner);
        let expired: Vec<(u64, u64)> = inner
            .jobs
            .iter()
            .filter_map(|(id, e)| match &e.state {
                State::Leased { lease, seen, .. } if !e.owned && seen.elapsed() >= self.lease => {
                    Some((*id, *lease))
                }
                _ => None,
            })
            .collect();
        for (id, lease) in expired {
            if let Some(e) = inner.jobs.remove(&id) {
                (self.log)(&format!(
                    "{}: its worker stopped answering; it will be converted again",
                    e.job.spec.label
                ));
            }
            self.forget(lease);
        }
    }

    fn forget_silent(&self, inner: &mut Inner) {
        let log = &self.log;
        inner.seen.retain(|worker, t| {
            let alive = t.elapsed() < SEEN;
            if !alive {
                log(&format!("worker {worker} disconnected (no contact)"));
            }
            alive
        });
    }

    /// Note contact from `worker`, logging it when it's new.
    fn saw(&self, inner: &mut Inner, worker: &str) {
        let known = inner
            .seen
            .insert(worker.to_owned(), Instant::now())
            .is_some_and(|t| t.elapsed() < SEEN);
        if !known {
            (self.log)(&format!("worker {worker} connected"));
        }
    }

    /// Run `f` (switching to a new version, ADR-0019) if nothing would be lost now: no
    /// output being uploaded, none waiting to be recorded. Returns whether it ran.
    pub fn when_quiet(&self, f: impl FnOnce()) -> bool {
        let inner = self.lock();
        let busy = inner
            .jobs
            .values()
            .any(|e| matches!(e.state, State::Uploading { .. } | State::Done { .. }));
        if busy || crate::selfupdate::finishing() > 0 {
            return false;
        }
        f();
        true
    }

    /// Where `status` gets the videos next up (the watch mode's queue).
    pub fn set_next_up(&self, f: impl Fn() -> Vec<String> + Send + Sync + 'static) {
        *self.next_up.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(f));
    }

    /// Workers, running jobs and the queue, for `makeplay status`.
    pub fn status(&self) -> Status {
        let next_up = self
            .next_up
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|f| f())
            .unwrap_or_default();
        let mut inner = self.lock();
        self.forget_silent(&mut inner);
        let mut workers: Vec<WorkerStatus> = inner
            .seen
            .keys()
            .map(|name| WorkerStatus {
                name: name.clone(),
                problems: inner.problems.get(name).cloned().unwrap_or_default(),
                version: inner.versions.get(name).cloned().unwrap_or_default(),
            })
            .collect();
        workers.sort_by(|a, b| a.name.cmp(&b.name));
        let mut status = Status {
            workers,
            next_up,
            version: crate::selfupdate::VERSION.to_owned(),
            ..Default::default()
        };
        for e in inner.jobs.values() {
            let on = match &e.state {
                State::Waiting => {
                    status.waiting.push(e.job.spec.label.clone());
                    continue;
                }
                State::Leased { worker, .. }
                | State::Uploading { worker, .. }
                | State::Done { worker }
                | State::WorkerFailed { worker, .. } => Some(worker.clone()),
            };
            let live = *e.live.lock().unwrap_or_else(|e| e.into_inner());
            let (percent, left_secs) = live.estimate(e.job.spec.duration);
            status.running.push(JobStatus {
                label: e.job.spec.label.clone(),
                on,
                preparing: live.progress.preparing,
                uploading: matches!(e.state, State::Uploading { .. }),
                elapsed_secs: e.started.map_or(0, |t| t.elapsed().as_secs()),
                percent,
                left_secs,
            });
        }
        status
    }

    /// Problems a worker found with itself; logged when they change.
    pub fn worker_problems(&self, worker: &str, problems: &[String]) {
        let mut inner = self.lock();
        let before = inner.problems.insert(worker.to_owned(), problems.to_vec());
        if before.as_deref() == Some(problems) {
            return;
        }
        if problems.is_empty() {
            if before.is_some_and(|b| !b.is_empty()) {
                (self.log)(&format!("worker {worker}: its problems are fixed"));
            }
            return;
        }
        for p in problems {
            (self.log)(&format!("worker {worker}: {p}"));
        }
        (self.log)(&format!(
            "worker {worker} gets only jobs it can do properly until that's fixed (restart it after fixing)"
        ));
    }

    /// A worker's makeplay version, logged when it's new or changes (ADR-0019).
    pub fn worker_version(&self, worker: &str, version: &str) {
        if version.is_empty() {
            return; // from before versions were told
        }
        let mut inner = self.lock();
        let before = inner.versions.insert(worker.to_owned(), version.to_owned());
        if before.as_deref() != Some(version) {
            (self.log)(&format!("worker {worker} runs makeplay {version}"));
        }
    }

    /// Warnings about a worker's result (fonts that were replaced).
    pub fn worker_warnings(&self, lease: u64, warnings: &[String]) {
        let mut inner = self.lock();
        if let Some(e) = inner.by_lease(lease)
            && let State::Leased { worker, .. } | State::Uploading { worker, .. } = &e.state
        {
            for w in warnings {
                (self.log)(&format!("{}: on {worker}: {w}", e.job.spec.label));
            }
            e.warnings.extend(warnings.iter().cloned());
        }
    }

    /// A worker says it's stopping.
    pub fn worker_bye(&self, worker: &str) {
        let mut inner = self.lock();
        if inner.seen.remove(worker).is_some() {
            (self.log)(&format!("worker {worker} disconnected"));
        }
        // its waiting request, if any, ends without a job
        self.cond.notify_all();
    }

    /// Run `job` on a worker, waiting for one. Returns the worker that did it. On success
    /// the output file exists.
    pub fn convert(&self, job: Job) -> Result<Converted, String> {
        let mut inner = self.lock();
        // A worker may already be converting it, since before a restart.
        let restored = inner
            .jobs
            .iter()
            .find(|(_, e)| !e.owned && e.job.same_work(&job))
            .map(|(id, _)| *id);
        let id = match restored {
            Some(id) => {
                let e = inner.jobs.get_mut(&id).expect("found");
                e.owned = true;
                // the new job has a working directory, in case it ends up here
                e.job = Arc::new(job);
                if let State::Leased { worker, .. } = &e.state {
                    (self.log)(&format!(
                        "{}: continuing on {worker} from before the restart",
                        e.job.spec.label
                    ));
                }
                id
            }
            None => {
                // a job from before a restart may have made the output while this run was
                // deciding: it looks again rather than converting it twice
                inner
                    .made_after_restart
                    .retain(|_, t| t.elapsed() < MADE_RECENTLY);
                if let Some(f) = &job.finish
                    && inner.made_after_restart.remove(&f.output).is_some()
                {
                    (self.log)(&format!(
                        "{}: made by another job meanwhile; looking again",
                        job.spec.label
                    ));
                    return Err(SUPERSEDED.into());
                }
                let id = inner.id();
                inner.jobs.insert(id, Entry::new(job, State::Waiting, true));
                id
            }
        };
        self.cond.notify_all();
        loop {
            // connected workers that can run it and haven't failed on it yet
            let others = {
                let e = &inner.jobs[&id];
                inner
                    .seen
                    .iter()
                    .filter(|(w, t)| {
                        t.elapsed() < SEEN
                            && !e.failed.iter().any(|(f, _)| f == *w)
                            && can_run(&e.needs, inner.lacks.get(*w).map_or(&[], Vec::as_slice))
                    })
                    .count()
            };
            let entry = inner.jobs.get_mut(&id).expect("only removed here");
            match entry.state.clone() {
                State::Waiting if entry.superseded => {
                    (self.log)(&format!(
                        "{}: made by another job meanwhile; looking again",
                        entry.job.spec.label
                    ));
                    inner.jobs.remove(&id);
                    return Err(SUPERSEDED.into());
                }
                State::Waiting if !entry.failed.is_empty() && others == 0 => {
                    let failures: Vec<String> = entry
                        .failed
                        .iter()
                        .map(|(w, e)| format!("failed on {w}: {e}"))
                        .collect();
                    inner.jobs.remove(&id);
                    return Err(failures.join("; "));
                }
                State::Leased {
                    worker,
                    seen,
                    lease,
                } if seen.elapsed() >= self.lease => {
                    (self.log)(&format!(
                        "{}: {worker} stopped answering, job back in the queue",
                        entry.job.spec.label
                    ));
                    entry.state = State::Waiting;
                    self.forget(lease);
                    self.cond.notify_all();
                    continue;
                }
                State::Done { worker } => {
                    let secs = entry.started.map_or(0.0, |t| t.elapsed().as_secs_f64());
                    let warnings = std::mem::take(&mut entry.warnings);
                    inner.jobs.remove(&id);
                    return Ok(Converted {
                        by: Some(worker),
                        secs,
                        warnings,
                        // taken under the pool's lock, so `when_quiet` sees it
                        finishing: crate::selfupdate::Finishing::new(),
                    });
                }
                State::WorkerFailed { worker, error } => {
                    (self.log)(&format!(
                        "{}: failed on {worker} ({error}), trying another worker",
                        entry.job.spec.label
                    ));
                    entry.failed.push((worker, error));
                    entry.state = State::Waiting;
                    self.cond.notify_all();
                    continue;
                }
                _ => {}
            }
            inner = self
                .cond
                .wait_timeout(inner, (self.lease / 4).min(Duration::from_secs(5)))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// A worker asks for a job, waiting up to `wait` for one it can run (it lacks
    /// `lacks`).
    pub fn worker_next(&self, worker: &str, lacks: &[Lack], wait: Duration) -> Option<Offer> {
        let deadline = Instant::now() + wait;
        let mut inner = self.lock();
        self.saw(&mut inner, worker);
        inner.idle.push((worker.to_owned(), lacks.to_vec()));
        inner.lacks.insert(worker.to_owned(), lacks.to_vec());
        // jobs waiting for this machine may now go to the worker instead
        self.cond.notify_all();
        let offer = loop {
            // it said goodbye while this request was still waiting
            if !inner.seen.contains_key(worker) {
                break None;
            }
            let lease = inner.id();
            let held = held_outputs(&inner);
            let found = inner.jobs.values_mut().find(|e| {
                e.state == State::Waiting
                    && !e.superseded
                    && !is_held(e, &held)
                    && !e.failed.iter().any(|(f, _)| f == worker)
                    && can_run(&e.needs, lacks)
            });
            if let Some(e) = found {
                e.state = State::Leased {
                    lease,
                    worker: worker.to_owned(),
                    seen: Instant::now(),
                };
                e.start();
                self.save(lease, worker, &e.job, e.started);
                (self.log)(&format!("{}: converting on {worker}", e.job.spec.label));
                break Some(Offer {
                    lease,
                    job: e.job.spec.clone(),
                });
            }
            let now = Instant::now();
            if now >= deadline {
                break None;
            }
            inner = self
                .cond
                .wait_timeout(inner, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        };
        if let Some(i) = inner.idle.iter().position(|(w, _)| w == worker) {
            inner.idle.remove(i);
        }
        if let Some(t) = inner.seen.get_mut(worker) {
            *t = Instant::now();
        }
        offer
    }

    /// A worker is still working on `lease`. False if the lease is no longer theirs.
    pub fn worker_heartbeat(&self, lease: u64, progress: Option<Progress>) -> bool {
        let mut inner = self.lock();
        let Some(e) = inner.by_lease(lease) else {
            return false;
        };
        if let Some(p) = progress {
            e.live.lock().unwrap_or_else(|e| e.into_inner()).report(p);
        }
        let worker = match &mut e.state {
            State::Leased { seen, worker, .. } => {
                *seen = Instant::now();
                worker.clone()
            }
            State::Uploading { worker, .. } => worker.clone(),
            _ => unreachable!("by_lease"),
        };
        self.saw(&mut inner, &worker);
        true
    }

    /// A worker gives a job back (it's stopping).
    pub fn worker_release(&self, lease: u64) {
        let mut inner = self.lock();
        if let Some(e) = inner.by_lease(lease) {
            if let State::Leased { worker, .. } = &e.state {
                (self.log)(&format!("{}: {worker} gave the job back", e.job.spec.label));
                e.state = State::Waiting;
                self.forget(lease);
            }
        }
        inner.drop_unowned_waiting();
        self.cond.notify_all();
    }

    /// FFmpeg failed on the worker.
    pub fn worker_failed(&self, lease: u64, error: String) {
        let mut inner = self.lock();
        if let Some(e) = inner.by_lease(lease)
            && let State::Leased { worker, .. } = &e.state
        {
            if !e.owned {
                (self.log)(&format!(
                    "{}: failed on {worker} ({error}); it will be converted again",
                    e.job.spec.label
                ));
            }
            e.state = State::WorkerFailed {
                worker: worker.clone(),
                error,
            };
            self.forget(lease);
        }
        inner.drop_unowned_waiting();
        self.cond.notify_all();
    }

    /// Path of a leased job's input or prepared file, for serving to its worker.
    pub fn worker_file(&self, lease: u64, input: bool, n: usize) -> Option<PathBuf> {
        let mut inner = self.lock();
        let e = inner.by_lease(lease)?;
        if let State::Leased { seen, .. } = &mut e.state {
            *seen = Instant::now();
        }
        if input {
            e.job.inputs.get(n).cloned()
        } else {
            e.job.file(n)
        }
    }

    /// A worker uploads its output: `write` copies it into the given path and returns
    /// whether it arrived complete.
    pub fn worker_upload(
        &self,
        lease: u64,
        write: impl FnOnce(&std::path::Path) -> Result<(), String>,
    ) -> Result<(), String> {
        let (output, worker) = {
            let mut inner = self.lock();
            let e = inner.by_lease(lease).ok_or("the job is no longer yours")?;
            let State::Leased { worker, .. } = &e.state else {
                return Err("the job is already being uploaded".into());
            };
            let worker = worker.clone();
            e.state = State::Uploading {
                lease,
                worker: worker.clone(),
            };
            (e.job.output.clone(), worker)
        };
        let mut result = write(&output);
        let mut inner = self.lock();
        self.forget(lease);
        // Nobody's waiting for a job restored after a restart: finish it here.
        let unowned = inner
            .jobs
            .iter()
            .find(|(_, e)| {
                !e.owned && matches!(e.state, State::Uploading { lease: l, .. } if l == lease)
            })
            .map(|(id, e)| (*id, Arc::clone(&e.job), e.started));
        if let Some((id, job, started)) = unowned {
            inner.jobs.remove(&id);
            if result.is_ok() {
                result = match &job.finish {
                    Some(f) => f.apply(&output).map(|()| {
                        // the run would have recorded it
                        if let Some((file, template)) = &f.history {
                            let entry = crate::history::Entry {
                                finished: crate::history::now(),
                                worker: worker.clone(),
                                secs: started.map_or(0.0, |t| t.elapsed().as_secs_f64()),
                                ..template.clone()
                            };
                            let _ = crate::history::append(file, &entry);
                        }
                    }),
                    None => Err("no way to finish this job".into()),
                };
                if result.is_ok()
                    && let Some(f) = &job.finish
                {
                    self.supersede_others(&mut inner, &f.output);
                    inner
                        .made_after_restart
                        .insert(f.output.clone(), Instant::now());
                }
                match &result {
                    Ok(()) => (self.log)(&format!(
                        "{}: converted on {worker} (finished after a restart)",
                        job.spec.label
                    )),
                    Err(e) => (self.log)(&format!("{}: {e}", job.spec.label)),
                }
            }
            if result.is_err() {
                let _ = std::fs::remove_file(&output);
            }
            self.cond.notify_all();
            return result;
        }
        let made = inner
            .by_lease(lease)
            .and_then(|e| e.job.finish.as_ref().map(|f| f.output.clone()));
        if let Some(e) = inner.by_lease(lease) {
            e.state = match &result {
                Ok(()) => State::Done { worker },
                Err(_) => {
                    let _ = std::fs::remove_file(&output);
                    State::Waiting
                }
            };
        }
        if result.is_ok()
            && let Some(made) = made
        {
            self.supersede_others(&mut inner, &made);
        }
        self.cond.notify_all();
        result
    }

    /// A job has made `output` (the final one): other jobs for it stop, so a video is
    /// never converted twice. Jobs from before a restart that no run took over are
    /// dropped; a run's job ends with [`SUPERSEDED`], and the run looks at the video
    /// again. A worker on a dropped job hears its lease is gone and stops.
    fn supersede_others(&self, inner: &mut Inner, output: &Path) {
        let mut forgotten = Vec::new();
        inner.jobs.retain(|_, e| {
            let same = e.job.finish.as_ref().is_some_and(|f| f.output == output);
            // finished, uploading or running here: past stopping
            if !same || !matches!(e.state, State::Waiting | State::Leased { .. }) {
                return true;
            }
            if let State::Leased { lease, worker, .. } = &e.state {
                forgotten.push(*lease);
                (self.log)(&format!(
                    "{}: stopped on {worker}, another job made it meanwhile",
                    e.job.spec.label
                ));
            }
            if !e.owned {
                return false;
            }
            e.state = State::Waiting;
            e.superseded = true;
            true
        });
        for lease in forgotten {
            self.forget(lease);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// A job (what it runs doesn't matter: the tests play the workers).
    fn job(dir: &std::path::Path, name: &str) -> Job {
        std::fs::create_dir_all(dir).unwrap();
        Job {
            spec: JobSpec {
                args: [
                    "-v", "error", "-y", "-f", "lavfi", "-i", "anullsrc", "-t", "0.1",
                ]
                .into_iter()
                .chain(["-f", "wav", "@output"])
                .map(String::from)
                .collect(),
                inputs: vec![],
                files: vec![],
                prepare: vec![],
                output_ext: "wav".into(),
                label: name.into(),
                duration: None,
            },
            inputs: vec![],
            work: dir.to_path_buf(),
            output: dir.join(format!("{name}.wav")),
            finish: None,
        }
    }

    fn dir(test: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("makeplay-pool-{}-{test}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn upload(pool: &Pool, lease: u64) -> Result<(), String> {
        pool.worker_upload(lease, |p| {
            std::fs::write(p, b"done").map_err(|e| e.to_string())
        })
    }

    #[test]
    fn connections_are_logged() {
        let log = Arc::new(Mutex::new(Vec::<String>::new()));
        let l = Arc::clone(&log);
        let pool = Pool::new(move |m| l.lock().unwrap().push(m.to_owned()));
        let short = Duration::from_millis(10);
        assert!(pool.worker_next("pc", &[], short).is_none());
        assert!(pool.worker_next("pc", &[], short).is_none());
        // a goodbye ends a waiting request, which doesn't reconnect the worker
        let pool = Arc::new(pool);
        let p = Arc::clone(&pool);
        let waiting = std::thread::spawn(move || p.worker_next("pc", &[], Duration::from_secs(5)));
        while pool.lock().idle.is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        pool.worker_bye("pc");
        assert!(waiting.join().unwrap().is_none());
        pool.worker_bye("pc");
        assert!(pool.worker_next("pc", &[], short).is_none());
        // silent for too long
        *pool.lock().seen.get_mut("pc").unwrap() -= SEEN;
        pool.prune();
        assert_eq!(
            *log.lock().unwrap(),
            [
                "worker pc connected",
                "worker pc disconnected",
                "worker pc connected",
                "worker pc disconnected (no contact)",
            ]
        );
    }

    #[test]
    fn a_waiting_worker_gets_the_job_and_delivers_it() {
        let d = dir("deliver");
        let pool = Arc::new(Pool::new(|_| {}));
        let p = Arc::clone(&pool);
        let worker = std::thread::spawn(move || {
            let offer = p
                .worker_next("pc", &[], Duration::from_secs(5))
                .expect("a job");
            assert!(p.worker_heartbeat(offer.lease, None));
            assert_eq!(p.worker_file(offer.lease, false, 0), None);
            upload(&p, offer.lease).unwrap();
            // the lease is used up
            assert!(!p.worker_heartbeat(offer.lease, None));
            assert!(upload(&p, offer.lease).is_err());
        });
        while pool.lock().idle.is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(pool.capacity(), 1, "one worker");
        let j = job(&d, "a");
        let out = j.output.clone();
        assert_eq!(pool.convert(j).map(|c| c.by), Ok(Some("pc".into())));
        assert_eq!(std::fs::read(out).unwrap(), b"done");
        worker.join().unwrap();
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn jobs_come_back_from_silent_or_stopping_workers() {
        let d = dir("back");
        let log = Arc::new(Mutex::new(Vec::<String>::new()));
        let l = Arc::clone(&log);
        let pool = Arc::new(
            Pool::new(move |m| l.lock().unwrap().push(m.to_owned()))
                .with_lease(Duration::from_millis(300)),
        );

        // Two workers take the two jobs; one goes silent, the other gives its job back.
        // A third then does both.
        let p = Arc::clone(&pool);
        let workers = std::thread::spawn(move || {
            let a = p
                .worker_next("silent", &[], Duration::from_secs(5))
                .unwrap();
            let b = p
                .worker_next("stopping", &[], Duration::from_secs(5))
                .unwrap();
            p.worker_release(b.lease);
            std::thread::sleep(Duration::from_millis(500));
            // the silent worker comes back too late
            assert!(!p.worker_heartbeat(a.lease, None));
            assert!(upload(&p, a.lease).is_err());
            for _ in 0..2 {
                let offer = p
                    .worker_next("steady", &[], Duration::from_secs(5))
                    .unwrap();
                upload(&p, offer.lease).unwrap();
            }
        });
        while pool.lock().idle.is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        let (j1, j2) = (job(&d, "one"), job(&d, "two"));
        let p = Arc::clone(&pool);
        let first = std::thread::spawn(move || p.convert(j1));
        let steady = Ok(Some("steady".to_owned()));
        assert_eq!(pool.convert(j2).map(|c| c.by), steady);
        assert_eq!(first.join().unwrap().map(|c| c.by), steady);
        workers.join().unwrap();
        let log = log.lock().unwrap().join("\n");
        assert!(log.contains("silent stopped answering"), "{log}");
        assert!(log.contains("stopping gave the job back"), "{log}");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_failure_on_the_only_worker_fails_the_video() {
        let d = dir("fail");
        let pool = Arc::new(Pool::new(|_| {}));
        let p = Arc::clone(&pool);
        let worker = std::thread::spawn(move || {
            let offer = p.worker_next("pc", &[], Duration::from_secs(5)).unwrap();
            p.worker_failed(offer.lease, "no libass".into());
            // not offered again
            assert!(
                p.worker_next("pc", &[], Duration::from_millis(200))
                    .is_none()
            );
        });
        while pool.lock().idle.is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        let result = pool.convert(job(&d, "x"));
        assert_eq!(result.map(|c| c.by), Err("failed on pc: no libass".into()));
        worker.join().unwrap();
        let _ = std::fs::remove_dir_all(d);
    }

    /// A job with a result to finish, for restart tests.
    fn finishing_job(d: &std::path::Path) -> Job {
        let mut j = job(d, "r");
        j.finish = Some(Finish {
            output: d.join("final.wav"),
            state_file: d.join("state/r.json"),
            state: "{\"done\": true}".into(),
            history: None,
        });
        j
    }

    fn restart(jobs: &std::path::Path, lease: Duration) -> Pool {
        Pool::new(|_| {})
            .with_lease(lease)
            .with_jobs_dir(jobs.to_path_buf())
            .unwrap()
    }

    #[test]
    fn leased_jobs_survive_a_restart() {
        let d = dir("restart");
        let jobs = d.join("jobs");
        let before = Arc::new(restart(&jobs, LEASE));
        let b = Arc::clone(&before);
        let job = finishing_job(&d);
        std::thread::spawn(move || b.convert(job));
        let offer = before
            .worker_next("pc", &[], Duration::from_secs(5))
            .unwrap();
        assert_eq!(std::fs::read_dir(&jobs).unwrap().count(), 1, "saved");

        // pretend it was handed out ten minutes ago
        let file = std::fs::read_dir(&jobs)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let mut saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        let handed_out = saved["started"].as_u64().expect("start time saved");
        assert!(handed_out.abs_diff(crate::history::now()) <= 2);
        saved["started"] = (handed_out - 600).into();
        std::fs::write(&file, saved.to_string()).unwrap();

        // after a restart: the worker carries on, its input is served
        let after = Arc::new(restart(&jobs, LEASE));
        let running = after.status().running;
        assert!(
            (599..=602).contains(&running[0].elapsed_secs),
            "still started ten minutes ago: {running:?}"
        );
        assert!(after.worker_heartbeat(offer.lease, None));
        assert_eq!(
            after.worker_file(offer.lease, true, 0),
            None,
            "no inputs in this job"
        );
        // new leases don't collide with the old one
        let fresh = after.lock().next_id + 1;
        assert!(fresh > offer.lease);

        // the scan gets to the video: the run waits for the worker's result
        let a = Arc::clone(&after);
        let job = finishing_job(&d);
        let run = std::thread::spawn(move || a.convert(job));
        while after.lock().jobs.values().any(|e| !e.owned) {
            std::thread::sleep(Duration::from_millis(10));
        }
        upload(&after, offer.lease).unwrap();
        assert_eq!(run.join().unwrap().map(|c| c.by), Ok(Some("pc".into())));
        // the run itself puts the output in place
        assert!(d.join("r.wav").exists() && !d.join("final.wav").exists());
        assert_eq!(std::fs::read_dir(&jobs).unwrap().count(), 0, "forgotten");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_restored_job_is_taken_over_though_its_fonts_differ() {
        let d = dir("takeover");
        let jobs = d.join("jobs");
        let with = |files: &[&str]| {
            let mut j = finishing_job(&d);
            j.spec.files = files.iter().map(|f| f.to_string()).collect();
            j.finish.as_mut().unwrap().state = r#"{"source": {"ino": 1}, "plan_key": "p"}"#.into();
            j
        };
        let before = Arc::new(restart(&jobs, LEASE));
        let b = Arc::clone(&before);
        let job = with(&["fonts/0-cabin.ttf"]);
        std::thread::spawn(move || b.convert(job));
        let offer = before
            .worker_next("pc", &[], Duration::from_secs(5))
            .unwrap();

        let after = Arc::new(restart(&jobs, LEASE));
        assert_eq!(after.carried_on(), ["r"], "a worker is on it");
        // the store has learned more since: another font file too
        let a = Arc::clone(&after);
        let job = with(&["fonts/0-other.ttf", "fonts/1-cabin.ttf"]);
        let run = std::thread::spawn(move || a.convert(job));
        while !after.carried_on().is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            after.lock().jobs.len(),
            1,
            "no second job for the same video"
        );
        upload(&after, offer.lease).unwrap();
        assert_eq!(run.join().unwrap().map(|c| c.by), Ok(Some("pc".into())));

        // another plan is other work
        let x = with(&[]);
        let mut y = with(&[]);
        y.finish.as_mut().unwrap().state = r#"{"source": {"ino": 1}, "plan_key": "q"}"#.into();
        assert!(!x.same_work(&y));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_waiting_job_is_superseded_by_a_restored_one_for_the_same_output() {
        let d = dir("superseded");
        let jobs = d.join("jobs");
        let with = |source: u64| {
            let mut j = finishing_job(&d);
            j.finish.as_mut().unwrap().state =
                format!(r#"{{"source": {{"ino": {source}}}, "plan_key": "p"}}"#);
            j
        };
        let before = Arc::new(restart(&jobs, LEASE));
        let b = Arc::clone(&before);
        let job = with(1);
        std::thread::spawn(move || b.convert(job));
        let offer = before
            .worker_next("pc", &[], Duration::from_secs(5))
            .unwrap();

        // after the restart, a subtitle file appeared: the run's job is other work, and
        // waits, as the only worker is busy with the old one
        let after = Arc::new(restart(&jobs, LEASE));
        let a = Arc::clone(&after);
        let job = with(2);
        let run = std::thread::spawn(move || a.convert(job));
        while after.lock().jobs.len() < 2 {
            std::thread::sleep(Duration::from_millis(10));
        }
        // a free worker doesn't get it meanwhile: it's held until the old job is done
        assert!(
            after
                .worker_next("laptop", &[], Duration::from_millis(200))
                .is_none()
        );
        upload(&after, offer.lease).unwrap();
        assert_eq!(run.join().unwrap().map(|c| c.by), Err(SUPERSEDED.into()));
        assert!(
            d.join("final.wav").exists(),
            "the old job's output is in place"
        );
        assert!(after.lock().jobs.is_empty());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_running_job_stops_when_a_restored_one_makes_the_same_output() {
        let d = dir("stops");
        let jobs = d.join("jobs");
        let with = |source: u64| {
            let mut j = finishing_job(&d);
            j.finish.as_mut().unwrap().state =
                format!(r#"{{"source": {{"ino": {source}}}, "plan_key": "p"}}"#);
            j
        };
        let before = Arc::new(restart(&jobs, LEASE));
        let b = Arc::clone(&before);
        let job = with(1);
        std::thread::spawn(move || b.convert(job));
        let old = before
            .worker_next("server", &[], Duration::from_secs(5))
            .unwrap();

        // after the restart the run's job (other work: subtitle files changed) gets to
        // another worker anyway (e.g. it was handed out before the hold existed)
        let after = Arc::new(restart(&jobs, LEASE));
        let a = Arc::clone(&after);
        let job = with(2);
        let run = std::thread::spawn(move || a.convert(job));
        while after.lock().jobs.len() < 2 {
            std::thread::sleep(Duration::from_millis(10));
        }
        after
            .lock()
            .jobs
            .values_mut()
            .for_each(|e| e.superseded = false);
        let new = {
            // give it out by hand, as the hold would refuse
            let mut inner = after.lock();
            let lease = inner.id();
            let e = inner.jobs.values_mut().find(|e| e.owned).unwrap();
            e.state = State::Leased {
                lease,
                worker: "pc".into(),
                seen: Instant::now(),
            };
            lease
        };
        upload(&after, old.lease).unwrap();
        assert_eq!(run.join().unwrap().map(|c| c.by), Err(SUPERSEDED.into()));
        assert!(!after.worker_heartbeat(new, None), "the pc is told to stop");
        assert!(after.lock().jobs.is_empty());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_run_deciding_while_a_restored_job_makes_its_output_looks_again() {
        let d = dir("deciding");
        let jobs = d.join("jobs");
        let before = Arc::new(restart(&jobs, LEASE));
        let b = Arc::clone(&before);
        let job = finishing_job(&d);
        std::thread::spawn(move || b.convert(job));
        let offer = before
            .worker_next("pc", &[], Duration::from_secs(5))
            .unwrap();
        // after the restart the old job finishes before the run has made its job
        let after = restart(&jobs, LEASE);
        upload(&after, offer.lease).unwrap();
        assert_eq!(
            after.convert(finishing_job(&d)).map(|c| c.by),
            Err(SUPERSEDED.into())
        );
        // looking again, it decided to convert after all: now it does
        let a = Arc::new(after);
        let p = Arc::clone(&a);
        let run = std::thread::spawn(move || p.convert(finishing_job(&d)));
        let offer = a.worker_next("pc", &[], Duration::from_secs(5)).unwrap();
        upload(&a, offer.lease).unwrap();
        assert_eq!(run.join().unwrap().map(|c| c.by), Ok(Some("pc".into())));
        let _ = std::fs::remove_dir_all(dir("deciding"));
    }

    #[test]
    fn restored_jobs_finish_without_a_run() {
        let d = dir("finish");
        let jobs = d.join("jobs");
        let before = Arc::new(restart(&jobs, LEASE));
        let b = Arc::clone(&before);
        let job = finishing_job(&d);
        std::thread::spawn(move || b.convert(job));
        let offer = before
            .worker_next("pc", &[], Duration::from_secs(5))
            .unwrap();

        // the result arrives before the scan gets to the video
        let after = restart(&jobs, LEASE);
        upload(&after, offer.lease).unwrap();
        assert_eq!(std::fs::read(d.join("final.wav")).unwrap(), b"done");
        assert!(!d.join("r.wav").exists());
        assert_eq!(
            std::fs::read_to_string(d.join("state/r.json")).unwrap(),
            "{\"done\": true}"
        );
        assert!(after.lock().jobs.is_empty());
        assert_eq!(std::fs::read_dir(&jobs).unwrap().count(), 0);
        // the lease is used up
        assert!(!after.worker_heartbeat(offer.lease, None));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn restored_jobs_of_gone_workers_are_dropped() {
        let d = dir("drop");
        let jobs = d.join("jobs");
        for how in ["silent", "release", "fail"] {
            let before = Arc::new(restart(&jobs, LEASE));
            let b = Arc::clone(&before);
            let job = finishing_job(&d);
            std::thread::spawn(move || b.convert(job));
            let offer = before
                .worker_next("pc", &[], Duration::from_secs(5))
                .unwrap();
            let after = restart(&jobs, Duration::from_millis(100));
            match how {
                "silent" => {
                    std::thread::sleep(Duration::from_millis(150));
                    after.prune();
                }
                "release" => after.worker_release(offer.lease),
                _ => after.worker_failed(offer.lease, "x".into()),
            }
            assert!(after.lock().jobs.is_empty(), "{how}");
            assert!(!after.worker_heartbeat(offer.lease, None), "{how}");
            assert_eq!(std::fs::read_dir(&jobs).unwrap().count(), 0, "{how}");
        }
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn jobs_go_to_workers_that_can_run_them() {
        let d = dir("lacks");
        let pool = Arc::new(Pool::new(|_| {}));
        // a worker without fonts is waiting
        let p = Arc::clone(&pool);
        let bare = std::thread::spawn(move || {
            p.worker_next("bare", &[Lack::Fonts], Duration::from_millis(1500))
        });
        while pool.lock().idle.is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        // a job burning subtitles isn't offered to it, but to one that has fonts
        // (an argument mentioning the subtitles filter makes it count as burning)
        let mut burning = job(&d, "burn");
        let at = burning.spec.args.len() - 1;
        burning
            .spec
            .args
            .splice(at..at, ["-metadata".into(), "comment=subtitles=x".into()]);
        let p = Arc::clone(&pool);
        let full = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            let offer = p.worker_next("full", &[], Duration::from_secs(5)).unwrap();
            upload(&p, offer.lease).unwrap();
            offer.job.label
        });
        assert_eq!(pool.convert(burning).map(|c| c.by), Ok(Some("full".into())));
        assert_eq!(full.join().unwrap(), "burn");
        // a plain one goes to it
        let p = Arc::clone(&pool);
        let plain = std::thread::spawn(move || p.convert(job(&dir("lacks2"), "plain")));
        let offer = bare.join().unwrap().expect("the plain job");
        assert_eq!(offer.job.label, "plain");
        upload(&pool, offer.lease).unwrap();
        assert_eq!(plain.join().unwrap().map(|c| c.by), Ok(Some("bare".into())));
        let _ = std::fs::remove_dir_all(d);
        let _ = std::fs::remove_dir_all(dir("lacks2"));
    }

    #[test]
    fn failures_go_to_other_workers() {
        let d = dir("others");
        let pool = Arc::new(Pool::new(|_| {}));
        // two workers: "pc" fails, "server" succeeds
        let p = Arc::clone(&pool);
        let pc = std::thread::spawn(move || {
            let offer = p.worker_next("pc", &[], Duration::from_secs(5)).unwrap();
            p.worker_failed(offer.lease, "no libass".into());
            // not offered to it again
            assert!(
                p.worker_next("pc", &[], Duration::from_millis(300))
                    .is_none()
            );
        });
        while pool.lock().idle.is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        // "server" is connected, but only asks once pc has failed
        pool.saw(&mut pool.lock(), "server");
        let p = Arc::clone(&pool);
        let server = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            let offer = p
                .worker_next("server", &[], Duration::from_secs(5))
                .unwrap();
            upload(&p, offer.lease).unwrap();
        });
        let j = job(&d, "x");
        assert_eq!(pool.convert(j).map(|c| c.by), Ok(Some("server".into())));
        pc.join().unwrap();
        server.join().unwrap();

        // the only other worker can't run it: no waiting for it
        pool.lock().seen.remove("server");
        let p = Arc::clone(&pool);
        let bare = std::thread::spawn(move || {
            assert!(
                p.worker_next("bare", &[Lack::Libx264], Duration::from_millis(200))
                    .is_none()
            );
            let offer = p.worker_next("pc", &[], Duration::from_secs(5)).unwrap();
            p.worker_failed(offer.lease, "pc broke".into());
        });
        // (an argument naming the encoder is enough)
        let mut needs_x264 = job(&d, "z");
        needs_x264.spec.args.push("libx264".into());
        let result = pool.convert(needs_x264);
        bare.join().unwrap();
        assert_eq!(result, Err("failed on pc: pc broke".into()));
        pool.lock().seen.remove("bare");

        // every connected worker fails: the video fails, with each error
        pool.saw(&mut pool.lock(), "server");
        let p = Arc::clone(&pool);
        let both = std::thread::spawn(move || {
            for w in ["pc", "server"] {
                let offer = p.worker_next(w, &[], Duration::from_secs(5)).unwrap();
                p.worker_failed(offer.lease, format!("{w} broke"));
            }
        });
        let result = pool.convert(job(&d, "y"));
        both.join().unwrap();
        assert_eq!(
            result,
            Err("failed on pc: pc broke; failed on server: server broke".into())
        );
        let _ = std::fs::remove_dir_all(d);
    }
}
