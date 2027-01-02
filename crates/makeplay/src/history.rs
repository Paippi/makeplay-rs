//! A record of finished conversions (ADR-0015), for estimating how long the rest will
//! take and for seeing how long it's been going.
//!
//! One JSON line per conversion in the history file: when it finished, what, where, how
//! long the video is, how long converting it took, and what kind of work it was. Each
//! worker's speed (video time per real time) is learned from it per kind of work,
//! weighted towards recent conversions, so it follows changes in content and load.

use crate::analyze::VideoAnalysis;
use makeplay_plan::{Plan, VideoPlan};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// The name for conversions made by the coordinator itself.
pub const HERE: &str = "here";

/// What makes a conversion fast or slow, apart from its length.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Kind {
    /// Subtitles burned in (libass rendering every frame).
    pub burn: bool,
    /// The source's height class: 480, 720, 1080 or 2160.
    pub height: u32,
    /// An HEVC source (slow to decode).
    pub hevc: bool,
}

impl Kind {
    /// The kind of converting `v` for `plan`, or `None` if the video is only copied
    /// (a remux, which takes seconds whatever the machine).
    pub fn of(v: &VideoAnalysis, plan: &Plan) -> Option<Kind> {
        let VideoPlan::Encode(e) = &plan.video else {
            return None;
        };
        let video = v
            .probe
            .streams
            .iter()
            .find(|s| s.kind == canplay::StreamKind::Video && s.height.is_some());
        let height = video.and_then(|s| s.height).unwrap_or(1080);
        let class = match height {
            0..=576 => 480,
            577..=800 => 720,
            801..=1200 => 1080,
            _ => 2160,
        };
        Some(Kind {
            burn: e.burn.is_some(),
            height: class,
            hevc: video.and_then(|s| s.codec_name.as_deref()) == Some("hevc"),
        })
    }

    pub fn describe(&self) -> String {
        let mut s = format!("{}p", self.height);
        if self.hevc {
            s.push_str(" HEVC");
        }
        if self.burn {
            s.push_str(" burned subtitles");
        }
        s
    }
}

/// What a history entry was.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Task {
    /// A conversion (or remux) into a new output.
    #[default]
    Convert,
    /// New subtitles put into an existing output: costs time (the output is rewritten),
    /// but isn't a conversion and says nothing about a worker's speed.
    Subtitles,
}

/// One finished conversion or subtitle update.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// When it finished, in seconds since 1970.
    pub finished: u64,
    /// The video's path in the library.
    pub video: String,
    pub profile: String,
    /// The worker, or [`HERE`].
    pub worker: String,
    /// The video's length in seconds.
    pub duration: f64,
    /// How long converting took, preparation included, in seconds.
    pub secs: f64,
    /// `None` for remuxes and subtitle updates.
    pub kind: Option<Kind>,
    #[serde(default, skip_serializing_if = "Task::is_convert")]
    pub task: Task,
}

impl Task {
    fn is_convert(&self) -> bool {
        *self == Task::Convert
    }
}

impl Entry {
    fn started(&self) -> f64 {
        self.finished as f64 - self.secs
    }

    /// Video time per real time.
    fn speed(&self) -> Option<f64> {
        (self.kind.is_some() && self.secs >= 1.0 && self.duration > 0.0)
            .then(|| self.duration / self.secs)
    }
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Add an entry to the history file.
pub fn append(path: &Path, entry: &Entry) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("can't write {}: {e}", path.display()))?;
    // one write, so a line is never half written
    let line = serde_json::to_string(entry).expect("serializes") + "\n";
    f.write_all(line.as_bytes())
        .map_err(|e| format!("can't write {}: {e}", path.display()))
}

/// Every entry in the history file, oldest first. Unreadable lines are skipped.
pub fn load(path: &Path) -> Vec<Entry> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut entries: Vec<Entry> = text
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    entries.sort_by_key(|e| e.finished);
    entries
}

/// How much each conversion counts against the ones before: recent ones matter most.
const WEIGHT: f64 = 0.3;

/// Each worker's recent speed, per kind of work and overall.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Speeds {
    by_kind: BTreeMap<(String, Kind), f64>,
    overall: BTreeMap<String, f64>,
}

impl Speeds {
    pub fn learn(entries: &[Entry]) -> Self {
        let mut s = Speeds::default();
        let blend = |old: Option<&f64>, new: f64| old.map_or(new, |o| o + WEIGHT * (new - o));
        for e in entries {
            let (Some(kind), Some(speed)) = (e.kind, e.speed()) else {
                continue;
            };
            let key = (e.worker.clone(), kind);
            let v = blend(s.by_kind.get(&key), speed);
            s.by_kind.insert(key, v);
            let v = blend(s.overall.get(&e.worker), speed);
            s.overall.insert(e.worker.clone(), v);
        }
        s
    }

    /// `worker`'s speed for `kind`; its overall speed if it hasn't done this kind yet.
    pub fn speed(&self, worker: &str, kind: Kind) -> Option<f64> {
        self.by_kind
            .get(&(worker.to_owned(), kind))
            .or_else(|| self.overall.get(worker))
            .copied()
    }

    pub fn knows(&self, worker: &str) -> bool {
        self.overall.contains_key(worker)
    }
}

/// Something still to convert.
#[derive(Debug, Clone, PartialEq)]
pub struct Work {
    /// Video seconds left.
    pub secs: f64,
    pub kind: Kind,
    /// The worker already converting it.
    pub on: Option<String>,
}

/// Roughly how long `workers` need for `work`, in seconds; `None` if none of them has a
/// known speed. Work is shared among the workers in proportion to their speed, except
/// that what's running stays on its worker when that worker is among them, and nothing
/// finishes sooner than its longest single piece on the fastest worker that can take it.
pub fn estimate(work: &[Work], workers: &[&str], speeds: &Speeds) -> Option<f64> {
    let mut shared = 0.0;
    let mut longest: f64 = 0.0;
    let mut any = false;
    for w in work {
        if let Some(on) = w.on.as_deref().filter(|on| workers.contains(on)) {
            if let Some(s) = speeds.speed(on, w.kind) {
                longest = longest.max(w.secs / s);
                shared += w.secs
                    / workers
                        .iter()
                        .filter_map(|x| speeds.speed(x, w.kind))
                        .sum::<f64>();
                any = true;
                continue;
            }
        }
        let rates: Vec<f64> = workers
            .iter()
            .filter_map(|x| speeds.speed(x, w.kind))
            .collect();
        let total: f64 = rates.iter().sum();
        if total <= 0.0 {
            continue;
        }
        any = true;
        shared += w.secs / total;
        let fastest = rates.iter().cloned().fold(0.0, f64::max);
        longest = longest.max(w.secs / fastest);
    }
    any.then(|| shared.max(longest))
}

/// The current run of work without a break.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Streak {
    /// How long it's been going (or went), in seconds.
    pub secs: u64,
    pub converted: usize,
    /// Video time converted, in seconds.
    pub video_secs: f64,
    /// Conversions per worker.
    pub by_worker: BTreeMap<String, usize>,
    /// Subtitle updates.
    #[serde(default)]
    pub subtitles: usize,
    /// Still going.
    pub ongoing: bool,
}

/// A pause longer than this ends a streak.
const BREAK: f64 = 15.0 * 60.0;

/// The latest streak: conversions whose times overlap or follow each other within
/// [`BREAK`]. `busy` says whether anything is converting right now; `started` is when the
/// oldest job still running began, if that's known.
///
/// Spans are merged in order of their start, each group ending where its latest span ends,
/// so a long conversion bridges the pauses between short ones running beside it.
pub fn streak(entries: &[Entry], now: u64, busy: bool, started: Option<u64>) -> Option<Streak> {
    let now_f = now as f64;
    let mut spans: Vec<(f64, f64, Option<&Entry>)> = entries
        .iter()
        .map(|e| (e.started(), e.finished as f64, Some(e)))
        .collect();
    if busy {
        // what's running now, from the oldest running job's start
        let since = started.map_or(now_f, |s| s as f64);
        spans.push((since, now_f, None));
    }
    if spans.is_empty() {
        return None;
    }
    spans.sort_by(|a, b| a.0.total_cmp(&b.0));
    // merge forward; keep where the last group starts
    let (mut group, mut group_start, mut group_end) = (0, spans[0].0, spans[0].1);
    for (i, (start, end, _)) in spans.iter().enumerate().skip(1) {
        if *start > group_end + BREAK {
            (group, group_start, group_end) = (i, *start, *end);
        } else {
            group_end = group_end.max(*end);
        }
    }
    let ongoing = busy && group_end + BREAK >= now_f;
    let mut s = Streak {
        ongoing,
        ..Default::default()
    };
    for (_, _, e) in &spans[group..] {
        match e {
            Some(e) if e.task == Task::Convert => {
                s.converted += 1;
                s.video_secs += e.duration;
                *s.by_worker.entry(e.worker.clone()).or_default() += 1;
            }
            Some(_) => s.subtitles += 1,
            None => {}
        }
    }
    let end = if ongoing { now_f } else { group_end };
    s.secs = (end - group_start).max(0.0) as u64;
    Some(s)
}

/// Everything in the history, plus what's running now.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Totals {
    pub converted: usize,
    /// Subtitle updates (their time counts in `busy_secs` and `work`).
    #[serde(default)]
    pub subtitles: usize,
    /// Video time converted, in seconds.
    pub video_secs: f64,
    /// Real time during which at least one conversion ran, in seconds.
    pub busy_secs: f64,
    /// Each worker's conversion time, in seconds. Together they can exceed `busy_secs`,
    /// since workers convert side by side.
    pub work: BTreeMap<String, f64>,
}

/// Totals over `entries` and the jobs running now (worker and start time).
pub fn totals(entries: &[Entry], now: u64, running: &[(String, u64)]) -> Option<Totals> {
    if entries.is_empty() && running.is_empty() {
        return None;
    }
    let mut t = Totals::default();
    let mut spans: Vec<(f64, f64)> = Vec::new();
    for e in entries {
        match e.task {
            Task::Convert => {
                t.converted += 1;
                t.video_secs += e.duration;
            }
            Task::Subtitles => t.subtitles += 1,
        }
        *t.work.entry(e.worker.clone()).or_default() += e.secs;
        spans.push((e.started(), e.finished as f64));
    }
    for (worker, started) in running {
        let secs = now.saturating_sub(*started) as f64;
        *t.work.entry(worker.clone()).or_default() += secs;
        spans.push((*started as f64, now as f64));
    }
    // the length of their union
    spans.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut current: Option<(f64, f64)> = None;
    for (start, end) in spans {
        current = match current {
            Some((s, e)) if start <= e => Some((s, e.max(end))),
            Some((s, e)) => {
                t.busy_secs += e - s;
                Some((start, end))
            }
            None => Some((start, end)),
        };
    }
    if let Some((s, e)) = current {
        t.busy_secs += e - s;
    }
    Some(t)
}

/// `42s`, `3m 5s`, `2h 10m` or `1d 9h`.
pub fn long_duration(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    if s >= 86_400 {
        format!("{}d {}h", s / 86_400, s / 3600 % 24)
    } else {
        crate::report::duration(std::time::Duration::from_secs(s))
    }
}

/// A conversion found in makeplay's log.
#[derive(Debug, Clone, PartialEq)]
pub struct Logged {
    pub finished: u64,
    pub video: String,
    pub profile: String,
    /// `None` for conversions on the coordinator itself (and all older ones).
    pub worker: Option<String>,
    pub secs: f64,
    pub output: String,
    pub task: Task,
}

/// `42s`, `3m 5s`, `2h 10m`, `1d 9h` -> seconds.
fn parse_duration(text: &str) -> Option<f64> {
    let mut total = 0.0;
    for part in text.split_whitespace() {
        let (n, unit) = part.split_at(part.len().checked_sub(1)?);
        let n: f64 = n.parse().ok()?;
        total += n * match unit {
            "s" => 1.0,
            "m" => 60.0,
            "h" => 3600.0,
            "d" => 86_400.0,
            _ => return None,
        };
    }
    Some(total)
}

/// A conversion from a line of `journalctl -o short-unix` output for makeplay:
/// `1766862858.123 host makeplay[1]: [1/3] tv/x.mkv: livingroom converted (on pc )in 18m 45s -> /out/x.mp4`
pub fn parse_journal_line(line: &str) -> Option<Logged> {
    let (ts, rest) = line.split_once(' ')?;
    let finished = ts.parse::<f64>().ok()? as u64;
    let message = rest.split_once("]: ")?.1;
    let message = match message.strip_prefix('[') {
        Some(m) => m.split_once("] ")?.1,
        None => message,
    };
    let (task, (label, done)) = match message.split_once(" converted ") {
        Some(split) => (Task::Convert, split),
        None => (Task::Subtitles, message.split_once(" subtitles updated ")?),
    };
    let (video, profile) = label.rsplit_once(": ")?;
    let (worker, done) = match done.strip_prefix("on ") {
        Some(d) => {
            let (w, d) = d.split_once(' ')?;
            (Some(w.to_owned()), d)
        }
        None => (None, done),
    };
    let (took, output) = done.strip_prefix("in ")?.split_once(" -> ")?;
    Some(Logged {
        finished,
        video: video.to_owned(),
        profile: profile.to_owned(),
        worker,
        secs: parse_duration(took)?,
        output: output.trim().to_owned(),
        task,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANIME: Kind = Kind {
        burn: true,
        height: 1080,
        hevc: false,
    };
    const PLAIN: Kind = Kind {
        burn: false,
        height: 720,
        hevc: false,
    };

    fn entry(finished: u64, worker: &str, duration: f64, secs: f64, kind: Option<Kind>) -> Entry {
        Entry {
            finished,
            video: format!("v{finished}"),
            profile: "p".into(),
            worker: worker.into(),
            duration,
            secs,
            kind,
            task: Task::Convert,
        }
    }

    #[test]
    fn speeds_follow_recent_work_per_kind() {
        let h = [
            entry(100, "pc", 1400.0, 1400.0, Some(ANIME)), // 1.0x
            entry(200, "pc", 1400.0, 700.0, Some(ANIME)),  // 2.0x
            entry(300, "pc", 1400.0, 350.0, Some(PLAIN)),  // 4.0x
            entry(400, "server", 1400.0, 14000.0, Some(ANIME)), // 0.1x
            entry(500, "server", 30.0, 10.0, None),        // a remux: ignored
        ];
        let s = Speeds::learn(&h);
        // 1.0, then 2.0 weighted in: 1.0 + 0.3 * 1.0
        assert!((s.speed("pc", ANIME).unwrap() - 1.3).abs() < 1e-9);
        assert!((s.speed("pc", PLAIN).unwrap() - 4.0).abs() < 1e-9);
        // a kind it hasn't done: its overall speed
        let hevc = Kind {
            hevc: true,
            ..PLAIN
        };
        assert!((s.speed("server", hevc).unwrap() - 0.1).abs() < 1e-9);
        assert_eq!(s.speed("laptop", ANIME), None);
        assert!(s.knows("pc") && !s.knows("laptop"));
    }

    #[test]
    fn estimates_share_work_by_speed() {
        let h = [
            entry(1, "pc", 100.0, 100.0, Some(ANIME)),      // 1x
            entry(2, "server", 100.0, 1000.0, Some(ANIME)), // 0.1x
        ];
        let s = Speeds::learn(&h);
        let job = |secs: f64, on: Option<&str>| Work {
            secs,
            kind: ANIME,
            on: on.map(String::from),
        };
        // 11 episodes of 1100 s between 1.1x: 11000 s
        let work: Vec<Work> = (0..11).map(|_| job(1100.0, None)).collect();
        let both = estimate(&work, &["pc", "server"], &s).unwrap();
        assert!((both - 11000.0).abs() < 1e-6, "{both}");
        let server = estimate(&work, &["server"], &s).unwrap();
        assert!((server - 121_000.0).abs() < 1e-6, "{server}");
        // one long piece can't go faster than on the fastest worker
        let one = estimate(&[job(1100.0, None)], &["pc", "server"], &s).unwrap();
        assert!((one - 1100.0).abs() < 1e-6, "{one}");
        // running on the slow server, it stays there
        let pinned = estimate(&[job(1100.0, Some("server"))], &["pc", "server"], &s).unwrap();
        assert!((pinned - 11000.0).abs() < 1e-6, "{pinned}");
        // nobody with a known speed
        assert_eq!(estimate(&work, &["laptop"], &s), None);
    }

    #[test]
    fn streaks() {
        let h = [
            entry(1_000, "here", 100.0, 500.0, None), // long ago
            entry(100_000, "pc", 1400.0, 1000.0, Some(ANIME)), // 99_000..100_000
            entry(101_000, "server", 1400.0, 5000.0, Some(ANIME)), // 96_000..101_000, overlaps
            entry(101_500, "pc", 1400.0, 1000.0, Some(ANIME)), // starts 100_500
            entry(102_900, "pc", 1400.0, 700.0, Some(ANIME)), // starts 102_200, after a 700 s gap
        ];
        let s = streak(&h, 103_000, false, None).unwrap();
        assert_eq!(s.converted, 4);
        assert_eq!(s.secs, 102_900 - 96_000);
        assert_eq!(s.by_worker["pc"], 3);
        assert!(!s.ongoing);
        assert!((s.video_secs - 5600.0).abs() < 1e-9);
        // still busy, with a job running since 102_950
        let s = streak(&h, 104_000, true, Some(102_950)).unwrap();
        assert!(s.ongoing);
        assert_eq!(s.secs, 104_000 - 96_000);
        // nothing finished yet, but busy
        let s = streak(&[], 500, true, Some(200)).unwrap();
        assert_eq!((s.secs, s.converted), (300, 0));
        assert_eq!(streak(&[], 500, false, None), None);

        // a long server job bridges the PC's pause between two short ones
        let h = [
            entry(20_000, "server", 1400.0, 10_000.0, Some(ANIME)), // 10_000..20_000
            entry(12_000, "pc", 1400.0, 1_000.0, Some(ANIME)),      // 11_000..12_000
            entry(19_000, "pc", 1400.0, 1_000.0, Some(ANIME)),      // 18_000..19_000, after 6000 s
        ];
        let s = streak(&h, 20_500, false, None).unwrap();
        assert_eq!((s.converted, s.secs), (3, 10_000));
        // and one running now keeps it going
        let s = streak(&h, 30_000, true, Some(20_100)).unwrap();
        assert!(s.ongoing);
        assert_eq!((s.converted, s.secs), (3, 20_000));
    }

    #[test]
    fn history_file_round_trip() {
        let p = std::env::temp_dir().join(format!("makeplay-history-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&p);
        append(&p, &entry(2, "pc", 1.0, 1.0, Some(ANIME))).unwrap();
        append(&p, &entry(1, "pc", 1.0, 1.0, None)).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&p)
            .unwrap()
            .write_all(b"not json\n")
            .unwrap();
        // read back sorted, the broken line skipped
        let h = load(&p);
        assert_eq!(h.iter().map(|e| e.finished).collect::<Vec<_>>(), [1, 2]);
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn long_durations() {
        assert_eq!(long_duration(42.0), "42s");
        assert_eq!(long_duration(7800.0), "2h 10m");
        assert_eq!(long_duration(118_800.0), "1d 9h");
    }

    #[test]
    fn journal_lines() {
        let l = parse_journal_line(
            "1766862858.519716 paipserver makeplay[3161882]: [1/3] tv/South Park/S26/South Park - S26E04 - Deep Learning: Part 1 WEBRip-720p.mkv: livingroom converted in 18m 45s -> /srv/data/devices/rp3/tv/x.mp4",
        )
        .unwrap();
        assert_eq!(l.finished, 1_766_862_858);
        assert_eq!(
            l.video,
            "tv/South Park/S26/South Park - S26E04 - Deep Learning: Part 1 WEBRip-720p.mkv"
        );
        assert_eq!((l.profile.as_str(), l.worker), ("livingroom", None));
        assert_eq!(l.secs, 1125.0);
        assert_eq!(l.output, "/srv/data/devices/rp3/tv/x.mp4");
        let l = parse_journal_line(
            "1767000000.1 host makeplay[9]: tv/a.mkv: livingroom converted on pc in 2h 10m -> /o/a.mp4",
        )
        .unwrap();
        assert_eq!((l.worker.as_deref(), l.secs), (Some("pc"), 7800.0));
        let l = parse_journal_line(
            "1767000000.1 host makeplay[9]: [2/453] movies/Clue (1985).mkv: livingroom subtitles updated in 7m 47s -> /o/c.mkv",
        )
        .unwrap();
        assert_eq!(l.task, Task::Subtitles);
        assert_eq!(
            (l.video.as_str(), l.secs),
            ("movies/Clue (1985).mkv", 467.0)
        );
        for other in [
            "1767000000.1 host makeplay[9]: tv/a.mkv: livingroom: converting on pc",
            "1767000000.1 host systemd[1]: Started makeplay.service",
            "-- Boot 1234 --",
        ] {
            assert_eq!(parse_journal_line(other), None, "{other}");
        }
    }

    #[test]
    fn totals_count_overlaps_once() {
        let h = [
            entry(1_000, "server", 100.0, 1_000.0, Some(ANIME)), // 0..1000
            entry(1_500, "pc", 100.0, 1_000.0, Some(ANIME)),     // 500..1500
            entry(10_000, "server", 50.0, 2_000.0, None),        // 8000..10000
        ];
        let mut h = h.to_vec();
        // a subtitle update: time, but not a conversion
        h.push(Entry {
            task: Task::Subtitles,
            ..entry(12_000, "here", 1400.0, 500.0, None)
        });
        let t = totals(&h, 20_000, &[("pc".into(), 19_000)]).unwrap();
        assert_eq!(t.converted, 3);
        assert_eq!(t.video_secs, 250.0);
        assert_eq!(t.subtitles, 1);
        // 0..1500, 8000..10000, 11500..12000 and the running 19000..20000
        assert_eq!(t.busy_secs, 1_500.0 + 2_000.0 + 500.0 + 1_000.0);
        assert_eq!(t.work["here"], 500.0);
        assert_eq!(t.work["server"], 3_000.0);
        assert_eq!(t.work["pc"], 2_000.0);
        assert!(t.work.values().all(|w| *w <= t.busy_secs));
        assert_eq!(totals(&[], 5, &[]), None);
    }
}
