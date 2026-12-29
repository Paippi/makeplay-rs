//! Conversion slots: this machine's own, plus one per connected worker (ADR-0012).
//!
//! A video's conversion calls [`Pool::convert`], which waits for a free slot. Workers ask
//! for jobs through the coordinator's HTTP server, which calls the `worker_*` methods. A
//! job handed to a worker is leased: it goes back to the queue when the worker stops
//! sending heartbeats, gives it back, or (if its FFmpeg fails) is converted here instead.

use crate::job::{Job, JobSpec};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// A worker silent this long has lost its job.
pub const LEASE: Duration = Duration::from_secs(60);
/// A worker counts as connected this long after its last request.
const SEEN: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq)]
enum State {
    Waiting,
    Here,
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
    /// A worker failed it: only this machine may try now.
    here_only: bool,
}

#[derive(Default)]
struct Inner {
    jobs: BTreeMap<u64, Entry>,
    next_id: u64,
    here_busy: usize,
    /// Workers waiting for a job right now.
    idle_workers: usize,
    seen: HashMap<String, Instant>,
}

impl Inner {
    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn by_lease(&mut self, lease: u64) -> Option<&mut Entry> {
        self.jobs.values_mut().find(|e| match &e.state {
            State::Leased { lease: l, .. } | State::Uploading { lease: l, .. } => *l == lease,
            _ => false,
        })
    }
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
    here: usize,
    lease: Duration,
    log: Box<dyn Fn(&str) + Send + Sync>,
}

impl Pool {
    /// Only this machine converts, one video at a time.
    pub fn local() -> Self {
        Self::new(1, |_| {})
    }

    /// `here` conversions on this machine at once, plus connected workers. `log` gets
    /// messages about workers.
    pub fn new(here: usize, log: impl Fn(&str) + Send + Sync + 'static) -> Self {
        Self {
            inner: Mutex::default(),
            cond: Condvar::new(),
            here,
            lease: LEASE,
            log: Box::new(log),
        }
    }

    /// Change how long a silent worker keeps its job (for tests).
    pub fn with_lease(mut self, lease: Duration) -> Self {
        self.lease = lease;
        self
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// How many conversions can run at once now: this machine's slots plus connected
    /// workers. At least 1, so videos are still looked at (and wait for a worker).
    pub fn capacity(&self) -> usize {
        let mut inner = self.lock();
        self.forget_silent(&mut inner);
        (self.here + inner.seen.len()).max(1)
    }

    /// Forget workers that haven't been heard from in a while, logging it.
    pub fn prune(&self) {
        let mut inner = self.lock();
        self.forget_silent(&mut inner);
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

    /// A worker says it's stopping.
    pub fn worker_bye(&self, worker: &str) {
        let mut inner = self.lock();
        if inner.seen.remove(worker).is_some() {
            (self.log)(&format!("worker {worker} disconnected"));
        }
        // its waiting request, if any, ends without a job
        self.cond.notify_all();
    }

    /// Run `job` on a free slot, waiting for one. Returns the worker that did it, or
    /// `None` for this machine. On success the output file exists.
    pub fn convert(&self, job: Job) -> Result<Option<String>, String> {
        let mut inner = self.lock();
        let id = inner.id();
        inner.jobs.insert(
            id,
            Entry {
                job: Arc::new(job),
                state: State::Waiting,
                here_only: false,
            },
        );
        self.cond.notify_all();
        loop {
            let idle = inner.idle_workers;
            let here_free = inner.here_busy < self.here;
            let entry = inner.jobs.get_mut(&id).expect("only removed here");
            match entry.state.clone() {
                State::Waiting if here_free && (entry.here_only || idle == 0) => {
                    entry.state = State::Here;
                    let job = Arc::clone(&entry.job);
                    inner.here_busy += 1;
                    drop(inner);
                    let result = job.run_here();
                    let mut i = self.lock();
                    i.here_busy -= 1;
                    i.jobs.remove(&id);
                    self.cond.notify_all();
                    return result.map(|()| None);
                }
                State::Waiting if entry.here_only && self.here == 0 => {
                    inner.jobs.remove(&id);
                    return Err("failed on a worker, and this machine doesn't convert".into());
                }
                State::Leased { worker, seen, .. } if seen.elapsed() >= self.lease => {
                    (self.log)(&format!(
                        "{}: {worker} stopped answering, job back in the queue",
                        entry.job.spec.label
                    ));
                    entry.state = State::Waiting;
                    self.cond.notify_all();
                    continue;
                }
                State::Done { worker } => {
                    inner.jobs.remove(&id);
                    return Ok(Some(worker));
                }
                State::WorkerFailed { worker, error } => {
                    (self.log)(&format!(
                        "{}: failed on {worker} ({error}), converting here instead",
                        entry.job.spec.label
                    ));
                    entry.state = State::Waiting;
                    entry.here_only = true;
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

    /// A worker asks for a job, waiting up to `wait` for one.
    pub fn worker_next(&self, worker: &str, wait: Duration) -> Option<Offer> {
        let deadline = Instant::now() + wait;
        let mut inner = self.lock();
        self.saw(&mut inner, worker);
        inner.idle_workers += 1;
        // jobs waiting for this machine may now go to the worker instead
        self.cond.notify_all();
        let offer = loop {
            // it said goodbye while this request was still waiting
            if !inner.seen.contains_key(worker) {
                break None;
            }
            let lease = inner.id();
            let found = inner
                .jobs
                .values_mut()
                .find(|e| e.state == State::Waiting && !e.here_only);
            if let Some(e) = found {
                e.state = State::Leased {
                    lease,
                    worker: worker.to_owned(),
                    seen: Instant::now(),
                };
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
        inner.idle_workers -= 1;
        if let Some(t) = inner.seen.get_mut(worker) {
            *t = Instant::now();
        }
        offer
    }

    /// A worker is still working on `lease`. False if the lease is no longer theirs.
    pub fn worker_heartbeat(&self, lease: u64) -> bool {
        let mut inner = self.lock();
        let Some(e) = inner.by_lease(lease) else {
            return false;
        };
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
            }
        }
        self.cond.notify_all();
    }

    /// FFmpeg failed on the worker.
    pub fn worker_failed(&self, lease: u64, error: String) {
        let mut inner = self.lock();
        if let Some(e) = inner.by_lease(lease)
            && let State::Leased { worker, .. } = &e.state
        {
            e.state = State::WorkerFailed {
                worker: worker.clone(),
                error,
            };
        }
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
        let result = write(&output);
        let mut inner = self.lock();
        if let Some(e) = inner.by_lease(lease) {
            e.state = match &result {
                Ok(()) => State::Done { worker },
                Err(_) => {
                    let _ = std::fs::remove_file(&output);
                    State::Waiting
                }
            };
        }
        self.cond.notify_all();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// A job whose local run writes a tiny file with FFmpeg.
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
            },
            inputs: vec![],
            work: dir.to_path_buf(),
            output: dir.join(format!("{name}.wav")),
        }
    }

    fn dir(test: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("makeplay-pool-{}-{test}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn has_ffmpeg() -> bool {
        std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success())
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
        let pool = Pool::new(1, move |m| l.lock().unwrap().push(m.to_owned()));
        let short = Duration::from_millis(10);
        assert!(pool.worker_next("pc", short).is_none());
        assert!(pool.worker_next("pc", short).is_none());
        // a goodbye ends a waiting request, which doesn't reconnect the worker
        let pool = Arc::new(pool);
        let p = Arc::clone(&pool);
        let waiting = std::thread::spawn(move || p.worker_next("pc", Duration::from_secs(5)));
        while pool.lock().idle_workers == 0 {
            std::thread::sleep(Duration::from_millis(10));
        }
        pool.worker_bye("pc");
        assert!(waiting.join().unwrap().is_none());
        pool.worker_bye("pc");
        assert!(pool.worker_next("pc", short).is_none());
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
        let pool = Arc::new(Pool::new(1, |_| {}));
        let p = Arc::clone(&pool);
        let worker = std::thread::spawn(move || {
            let offer = p.worker_next("pc", Duration::from_secs(5)).expect("a job");
            assert!(p.worker_heartbeat(offer.lease));
            assert_eq!(p.worker_file(offer.lease, false, 0), None);
            upload(&p, offer.lease).unwrap();
            // the lease is used up
            assert!(!p.worker_heartbeat(offer.lease));
            assert!(upload(&p, offer.lease).is_err());
        });
        // let the worker start waiting, so the job goes to it rather than here
        while pool.lock().idle_workers == 0 {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(pool.capacity(), 2);
        let j = job(&d, "a");
        let out = j.output.clone();
        assert_eq!(pool.convert(j), Ok(Some("pc".into())));
        assert_eq!(std::fs::read(out).unwrap(), b"done");
        worker.join().unwrap();
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn jobs_come_back_from_silent_or_stopping_workers() {
        if !has_ffmpeg() {
            return;
        }
        let d = dir("back");
        let log = Arc::new(Mutex::new(Vec::<String>::new()));
        let l = Arc::clone(&log);
        let pool = Arc::new(
            Pool::new(1, move |m| l.lock().unwrap().push(m.to_owned()))
                .with_lease(Duration::from_millis(300)),
        );

        // Two workers take the two jobs; one goes silent, the other gives its job back.
        // Both are then converted here.
        let p = Arc::clone(&pool);
        let workers = std::thread::spawn(move || {
            let a = p.worker_next("silent", Duration::from_secs(5)).unwrap();
            let b = p.worker_next("stopping", Duration::from_secs(5)).unwrap();
            p.worker_release(b.lease);
            std::thread::sleep(Duration::from_millis(500));
            // the silent worker comes back too late
            assert!(!p.worker_heartbeat(a.lease));
            assert!(upload(&p, a.lease).is_err());
        });
        while pool.lock().idle_workers == 0 {
            std::thread::sleep(Duration::from_millis(10));
        }
        let (j1, j2) = (job(&d, "one"), job(&d, "two"));
        let p = Arc::clone(&pool);
        let first = std::thread::spawn(move || p.convert(j1));
        assert_eq!(pool.convert(j2), Ok(None));
        assert_eq!(first.join().unwrap(), Ok(None));
        workers.join().unwrap();
        let log = log.lock().unwrap().join("\n");
        assert!(log.contains("silent stopped answering"), "{log}");
        assert!(log.contains("stopping gave the job back"), "{log}");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn failures_on_workers_are_retried_here() {
        if !has_ffmpeg() {
            return;
        }
        let d = dir("fail");
        for here in [1, 0] {
            let pool = Arc::new(Pool::new(here, |_| {}));
            let p = Arc::clone(&pool);
            let worker = std::thread::spawn(move || {
                let offer = p.worker_next("pc", Duration::from_secs(5)).unwrap();
                p.worker_failed(offer.lease, "no libass".into());
                // not offered again
                assert!(p.worker_next("pc", Duration::from_millis(200)).is_none());
            });
            while pool.lock().idle_workers == 0 {
                std::thread::sleep(Duration::from_millis(10));
            }
            let result = pool.convert(job(&d, "x"));
            if here == 1 {
                assert_eq!(result, Ok(None));
            } else {
                assert!(result.is_err());
            }
            worker.join().unwrap();
        }
        let _ = std::fs::remove_dir_all(d);
    }
}
