//! The watch mode's queue of videos to look at (ADR-0017).
//!
//! The watcher adds to it (scans at the back, in order of need; a deleted output's video
//! and `makeplay prioritize` at the front) while the dispatcher takes from the front and
//! hands videos to free conversion slots. So a video can jump ahead while a long batch is
//! being worked through.

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

#[derive(Default)]
struct Inner {
    items: VecDeque<PathBuf>,
    queued: HashSet<PathBuf>,
    /// For "[i/n]" in messages: taken and added since the queue last ran empty.
    taken: usize,
    added: usize,
}

#[derive(Default)]
pub struct Queue {
    inner: Mutex<Inner>,
    cond: Condvar,
}

impl Queue {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Add `paths` at the back, in their order; ones already queued keep their place.
    pub fn push_back(&self, paths: impl IntoIterator<Item = PathBuf>) {
        let mut q = self.lock();
        for p in paths {
            if q.queued.insert(p.clone()) {
                q.items.push_back(p);
                q.added += 1;
            }
        }
        self.cond.notify_all();
    }

    /// Put `paths` at the front, in their order, moving them up if already queued.
    pub fn push_front(&self, paths: impl IntoIterator<Item = PathBuf>) {
        let paths: Vec<PathBuf> = paths.into_iter().collect();
        let mut q = self.lock();
        for p in paths.iter().rev() {
            if q.queued.contains(p) {
                q.items.retain(|x| x != p);
            } else {
                q.queued.insert(p.clone());
                q.added += 1;
            }
            q.items.push_front(p.clone());
        }
        self.cond.notify_all();
    }

    /// Take the next video, waiting up to `wait`: the video, and its place as (i, n).
    pub fn pop(&self, wait: Duration) -> Option<(PathBuf, usize, usize)> {
        let mut q = self.lock();
        if q.items.is_empty() {
            q = self
                .cond
                .wait_timeout(q, wait)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        let p = q.items.pop_front()?;
        q.queued.remove(&p);
        q.taken += 1;
        let place = (q.taken, q.added);
        if q.items.is_empty() {
            q.taken = 0;
            q.added = 0;
        }
        Some((p, place.0, place.1))
    }

    pub fn len(&self) -> usize {
        self.lock().items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn take(q: &Queue) -> Vec<String> {
        std::iter::from_fn(|| q.pop(Duration::ZERO))
            .map(|(p, i, n)| format!("{}:{i}/{n}", p.display()))
            .collect()
    }

    #[test]
    fn front_and_back() {
        let q = Queue::default();
        q.push_back(["a", "b", "c"].map(PathBuf::from));
        q.push_back(["b", "d"].map(PathBuf::from)); // b keeps its place
        q.push_front(["c", "x"].map(PathBuf::from)); // c moves up, x is new
        assert_eq!(q.len(), 5);
        assert_eq!(take(&q), ["c:1/5", "x:2/5", "a:3/5", "b:4/5", "d:5/5"]);
        // counting starts over once empty
        q.push_back([PathBuf::from("e")]);
        assert_eq!(take(&q), ["e:1/1"]);
        assert!(q.is_empty());
    }

    #[test]
    fn pop_waits_for_work() {
        let q = std::sync::Arc::new(Queue::default());
        let q2 = std::sync::Arc::clone(&q);
        let t = std::thread::spawn(move || q2.pop(Duration::from_secs(5)));
        std::thread::sleep(Duration::from_millis(100));
        q.push_back([PathBuf::from("late")]);
        assert_eq!(t.join().unwrap().unwrap().0, PathBuf::from("late"));
        assert_eq!(q.pop(Duration::from_millis(10)), None);
    }
}
