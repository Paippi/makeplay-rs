//! The watch mode's queue of videos to look at (ADR-0017).
//!
//! The watcher adds to it (scans at the back, in order of need; a deleted output's video
//! and `makeplay prioritize` at the front) while the dispatcher takes from the front and
//! hands videos to free conversion slots. So a video can jump ahead while a long batch is
//! being worked through.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

#[derive(Default)]
struct Inner {
    /// Videos, and whether they're known to need work (not just a check).
    items: VecDeque<(PathBuf, bool)>,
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

    /// Add videos at the back, in their order, each with whether it's known to need work;
    /// ones already queued keep their place.
    pub fn push_back(&self, videos: impl IntoIterator<Item = (PathBuf, bool)>) {
        let mut q = self.lock();
        for (p, work) in videos {
            if q.queued.insert(p.clone()) {
                q.items.push_back((p, work));
                q.added += 1;
            } else if work {
                if let Some(item) = q.items.iter_mut().find(|(x, _)| *x == p) {
                    item.1 = true;
                }
            }
        }
        self.cond.notify_all();
    }

    /// Put `paths` at the front, in their order, moving them up if already queued. They're
    /// taken to need work.
    pub fn push_front(&self, paths: impl IntoIterator<Item = PathBuf>) {
        let paths: Vec<PathBuf> = paths.into_iter().collect();
        let mut q = self.lock();
        for p in paths.iter().rev() {
            if q.queued.contains(p) {
                q.items.retain(|(x, _)| x != p);
            } else {
                q.queued.insert(p.clone());
                q.added += 1;
            }
            q.items.push_front((p.clone(), true));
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
        let (p, _) = q.items.pop_front()?;
        q.queued.remove(&p);
        q.taken += 1;
        let place = (q.taken, q.added);
        if q.items.is_empty() {
            q.taken = 0;
            q.added = 0;
        }
        Some((p, place.0, place.1))
    }

    /// Take the first video `wanted` says yes to, wherever it is: the video, and its place
    /// as (i, n) like [`Queue::pop`].
    pub fn take_first(&self, wanted: impl Fn(&Path) -> bool) -> Option<(PathBuf, usize, usize)> {
        let mut q = self.lock();
        let at = q.items.iter().position(|(p, _)| wanted(p))?;
        let (p, _) = q.items.remove(at).expect("found");
        q.queued.remove(&p);
        q.taken += 1;
        let place = (q.taken, q.added);
        if q.items.is_empty() {
            q.taken = 0;
            q.added = 0;
        }
        Some((p, place.0, place.1))
    }

    /// The first `n` videos that need work, in order (what `makeplay status` shows).
    pub fn next_up(&self, n: usize) -> Vec<PathBuf> {
        let q = self.lock();
        q.items
            .iter()
            .filter(|(_, work)| *work)
            .take(n)
            .map(|(p, _)| p.clone())
            .collect()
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
        let work = |names: &[&str], w: bool| {
            names
                .iter()
                .map(move |n| (PathBuf::from(n), w))
                .collect::<Vec<_>>()
        };
        q.push_back(work(&["a", "b", "c"], false));
        q.push_back(work(&["b", "d"], true)); // b keeps its place, now known to need work
        q.push_front(["c", "x"].map(PathBuf::from)); // c moves up, x is new
        assert_eq!(q.len(), 5);
        assert_eq!(q.next_up(3), ["c", "x", "b"].map(PathBuf::from));
        let (p, i, n) = q.take_first(|p| p == Path::new("b")).unwrap();
        assert_eq!((p, i, n), (PathBuf::from("b"), 1, 5));
        assert_eq!(take(&q), ["c:2/5", "x:3/5", "a:4/5", "d:5/5"]);
        // counting starts over once empty
        q.push_back([(PathBuf::from("e"), false)]);
        assert_eq!(take(&q), ["e:1/1"]);
        assert!(q.is_empty());
    }

    #[test]
    fn pop_waits_for_work() {
        let q = std::sync::Arc::new(Queue::default());
        let q2 = std::sync::Arc::clone(&q);
        let t = std::thread::spawn(move || q2.pop(Duration::from_secs(5)));
        std::thread::sleep(Duration::from_millis(100));
        q.push_back([(PathBuf::from("late"), true)]);
        assert_eq!(t.join().unwrap().unwrap().0, PathBuf::from("late"));
        assert_eq!(q.pop(Duration::from_millis(10)), None);
    }
}
