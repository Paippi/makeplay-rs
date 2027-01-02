//! `makeplay status`: where the library stands, and what the coordinator is doing.

use crate::analyze::analyze;
use crate::config::Config;
use crate::coordinator::{local_address, read_token};
use crate::fontstore::{self, FontStore};
use crate::history::{
    self, HERE, Kind, Speeds, Streak, Totals, Work, estimate as estimate_time, long_duration,
};
use crate::library;
use crate::pool::{JobStatus, Status, WorkerStatus};
use crate::priority::Priorities;
use crate::report::duration;
use crate::run::{Record, record};
use crate::run::{SourceId, output_unaffected, video_unchanged};
use crate::watch::state_dir;
use makeplay_plan::Decision;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Records of one profile.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProfileSummary {
    pub name: String,
    pub output_dir: PathBuf,
    pub linked: usize,
    pub converted: usize,
    /// Videos to do, with why.
    pub todo: Vec<(String, String)>,
    /// Failed videos, with the error.
    pub failed: Vec<(String, String)>,
    /// Converted videos whose burned subtitles lack fonts, with the families.
    #[serde(default)]
    pub missing_fonts: Vec<(String, Vec<String>)>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    pub library: PathBuf,
    pub videos: usize,
    pub profiles: Vec<ProfileSummary>,
    /// What the coordinator reports, if it's configured and running.
    pub coordinator: Option<Status>,
    /// Why there's nothing from the coordinator, if it's configured.
    pub coordinator_error: Option<String>,
    /// How long the rest will take.
    pub estimate: Estimate,
    /// How long it's been going.
    pub streak: Option<Streak>,
    /// Everything so far.
    pub totals: Option<Totals>,
}

/// How long converting what's to do will take.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Estimate {
    /// Videos (per profile) still to convert, and their length in seconds.
    pub to_convert: usize,
    pub video_secs: f64,
    /// The workers counted, and how long they need together, in seconds.
    pub workers: Vec<String>,
    pub together_secs: Option<f64>,
    /// How long each would need alone.
    pub alone_secs: Vec<(String, Option<f64>)>,
    /// Workers with no conversions in the history yet.
    pub unmeasured: Vec<String>,
}

/// What the header probe of a to-do video found, kept until the video changes.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Cached {
    source: SourceId,
    duration: f64,
    /// Needs converting (not just linking).
    convert: bool,
    kind: Option<Kind>,
    /// Changed only in subtitle files its output doesn't use (a conversion), or only in
    /// subtitle files (a link, which is redone in a moment): it keeps its output.
    #[serde(default)]
    keeps_output: Option<bool>,
    /// What's worked out changes between versions; an entry of another is probed again.
    #[serde(default)]
    version: u32,
}

/// Bump when `Cached` is worked out differently.
const CACHE_VERSION: u32 = 2;

/// Length and kind of work of to-do videos, probing (headers only) those not yet known.
fn lookups(config: &Config, todo: &[(String, String)]) -> BTreeMap<String, Cached> {
    let file = config.history.with_file_name("estimates.json");
    let mut cache: BTreeMap<String, Cached> = std::fs::read_to_string(&file)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let key = |profile: &str, video: &str| format!("{profile}\t{video}");
    let mut changed = false;
    for (video, profile) in todo {
        let path = config.library.join(video);
        let Ok(id) = SourceId::of(&path) else {
            continue;
        };
        if cache
            .get(&key(profile, video))
            .is_some_and(|c| c.source == id && c.version == CACHE_VERSION)
        {
            continue;
        }
        let Ok(v) = analyze(config, &path) else {
            continue;
        };
        let duration = v.probe.format.duration.unwrap_or(0.0);
        for a in &v.profiles {
            let (convert, kind, keeps_output) = match &a.decision {
                // only unused subtitle files changed: makeplay will just update its record
                Ok(Decision::Convert(plan))
                    if output_unaffected(config, a.profile, &path, plan) =>
                {
                    (false, None, true)
                }
                Ok(Decision::Convert(plan)) => (true, Kind::of(&v, plan), false),
                // a link: only its subtitle files next to it are redone
                Ok(Decision::Link) => (false, None, video_unchanged(config, a.profile, &path)),
                Err(_) => (false, None, false),
            };
            cache.insert(
                key(&a.profile.name, video),
                Cached {
                    source: id.clone(),
                    duration,
                    convert,
                    kind,
                    keeps_output: Some(keeps_output),
                    version: CACHE_VERSION,
                },
            );
        }
        changed = true;
    }
    // forget videos that are no longer to do
    let wanted: std::collections::BTreeSet<String> = todo.iter().map(|(v, p)| key(p, v)).collect();
    let before = cache.len();
    cache.retain(|k, _| wanted.contains(k));
    if changed || cache.len() != before {
        let _ = std::fs::write(&file, serde_json::to_string(&cache).expect("serializes"));
    }
    cache
}

/// The work left and how long it'll take, from the to-do records, the coordinator's
/// running jobs and the history.
fn estimate(
    config: &Config,
    todo: &[(String, String)],
    cache: &BTreeMap<String, Cached>,
    coordinator: Option<&Status>,
    speeds: &Speeds,
) -> Estimate {
    let mut e = Estimate::default();
    let mut work = Vec::new();
    for (video, profile) in todo {
        let Some(c) = cache.get(&format!("{profile}\t{video}")) else {
            continue;
        };
        if !c.convert {
            continue;
        }
        e.to_convert += 1;
        e.video_secs += c.duration;
        let Some(kind) = c.kind else { continue }; // a remux: seconds
        let label = format!("{video}: {profile}");
        let running = coordinator.and_then(|s| s.running.iter().find(|j| j.label == label));
        let left = running
            .and_then(|j| j.percent)
            .map_or(c.duration, |p| c.duration * (1.0 - p / 100.0));
        work.push(Work {
            secs: left,
            kind,
            on: running.and_then(|j| j.on.clone()),
        });
    }
    // the workers doing the work now
    let mut workers: Vec<String> = match coordinator {
        Some(s) => s.workers.iter().map(|w| w.name.clone()).collect(),
        None => Vec::new(),
    };
    // built-in workers (ADR-0018) are among the coordinator's; without one to ask, the
    // built-in one is assumed
    let builtin = config.coordinator.as_ref().is_none_or(|c| c.local_jobs > 0);
    if builtin && workers.is_empty() {
        workers.push(HERE.to_owned());
    }
    let (known, unknown): (Vec<String>, Vec<String>) =
        workers.into_iter().partition(|w| speeds.knows(w));
    e.unmeasured = unknown;
    let names: Vec<&str> = known.iter().map(String::as_str).collect();
    e.together_secs = estimate_time(&work, &names, speeds);
    if known.len() > 1 {
        e.alone_secs = known
            .iter()
            .map(|w| (w.clone(), estimate_time(&work, &[w.as_str()], speeds)))
            .collect();
    }
    e.workers = known;
    e
}

/// Put `todo` in the order the videos will be done, noting what's running or waiting:
/// the coordinator's running and waiting jobs, then its queue. Without a coordinator to
/// ask, or for videos it hasn't queued, the order the watch mode uses: prioritized
/// videos (`pending`, from `makeplay prioritize`), output missing, new, changed; path
/// order within each.
fn order_todo(
    todo: &mut [(String, String)],
    profile: &str,
    coordinator: Option<&Status>,
    pending: &[String],
) {
    let label = |v: &str| format!("{v}: {profile}");
    let place = |v: &str| -> (usize, usize) {
        let queued = coordinator.and_then(|c| {
            let running = c.running.iter().position(|j| j.label == label(v));
            let waiting = c.waiting.iter().position(|l| *l == label(v));
            let next = c.next_up.iter().position(|x| x == v);
            running
                .or_else(|| waiting.map(|i| c.running.len() + i))
                .or_else(|| next.map(|i| c.running.len() + c.waiting.len() + i))
        });
        let prioritized = pending.iter().position(|x| x == v).unwrap_or(usize::MAX);
        (queued.unwrap_or(usize::MAX), prioritized)
    };
    let need = |why: &str| match why {
        "output missing" => 0,
        w if w.starts_with("changed") => 2,
        _ => 1,
    };
    todo.sort_by(|(a, wa), (b, wb)| {
        let (qa, pa) = place(a);
        let (qb, pb) = place(b);
        (qa, pa, need(wa), a.as_str()).cmp(&(qb, pb, need(wb), b.as_str()))
    });
    if let Some(c) = coordinator {
        for (v, why) in todo.iter_mut() {
            if let Some(j) = c.running.iter().find(|j| j.label == label(v)) {
                let on = j.on.as_deref().unwrap_or("this machine");
                *why = format!("{why}, converting on {on}");
            } else if c.waiting.contains(&label(v)) {
                *why = format!("{why}, waiting for a worker");
            }
        }
    }
}

/// Read every video's records (no probing) and ask the coordinator.
pub fn summarize(config: &Config) -> Result<Summary, String> {
    let exclude: Vec<PathBuf> = config
        .profiles
        .iter()
        .map(|p| p.output_dir.clone())
        .collect();
    let videos = library::scan(&config.library, &exclude)
        .map_err(|e| format!("can't scan {}: {e}", config.library.display()))?;
    let rel = |v: &Path| {
        v.strip_prefix(&config.library)
            .unwrap_or(v)
            .display()
            .to_string()
    };
    let mut store: Option<FontStore> = None;
    let profiles: Vec<ProfileSummary> = config
        .profiles
        .iter()
        .map(|p| {
            let mut s = ProfileSummary {
                name: p.name.clone(),
                output_dir: p.output_dir.clone(),
                ..Default::default()
            };
            for v in &videos {
                match record(config, p, v) {
                    Record::Linked => s.linked += 1,
                    Record::Converted => s.converted += 1,
                    Record::MissingFonts(families) => {
                        let st = store.get_or_insert_with(|| {
                            let dir = config.history.parent().unwrap_or(Path::new("."));
                            FontStore::open(dir, &config.library)
                        });
                        if families.iter().any(|f| fontstore::available(v, f, st)) {
                            // makeplay converts it again with the font
                            s.todo.push((rel(v), "missing fonts found".to_owned()));
                        } else {
                            s.converted += 1;
                            s.missing_fonts.push((rel(v), families));
                        }
                    }
                    Record::Todo(why) => s.todo.push((rel(v), why.to_owned())),
                    Record::Failed(e) => s.failed.push((rel(v), e)),
                }
            }
            s
        })
        .collect();
    let (coordinator, coordinator_error) = match ask(config) {
        None => (None, None),
        Some(Ok(s)) => (Some(s), None),
        Some(Err(e)) => (None, Some(e)),
    };
    let todo: Vec<(String, String)> = profiles
        .iter()
        .flat_map(|p| p.todo.iter().map(|(v, _)| (v.clone(), p.name.clone())))
        .collect();
    let cache = lookups(config, &todo);
    let pending: Vec<String> = Priorities::open(&state_dir(config))
        .pending()
        .iter()
        .map(|v| {
            v.strip_prefix(&config.library)
                .unwrap_or(v)
                .display()
                .to_string()
        })
        .collect();
    let mut profiles = profiles;
    for p in &mut profiles {
        for (v, why) in &mut p.todo {
            let keeps = cache
                .get(&format!("{}\t{v}", p.name))
                .is_some_and(|c| c.keeps_output == Some(true));
            if keeps && why == "changed" {
                *why = "changed (subtitle files only, keeps its output)".to_owned();
            }
        }
        order_todo(&mut p.todo, &p.name, coordinator.as_ref(), &pending);
    }
    let entries = history::load(&config.history);
    let speeds = Speeds::learn(&entries);
    let estimate = estimate(config, &todo, &cache, coordinator.as_ref(), &speeds);
    let now = history::now();
    let running = coordinator.as_ref().map(|s| &s.running[..]).unwrap_or(&[]);
    let started = running
        .iter()
        .map(|j| now.saturating_sub(j.elapsed_secs))
        .min();
    let streak = history::streak(&entries, now, !running.is_empty(), started);
    let running_now: Vec<(String, u64)> = running
        .iter()
        .map(|j| {
            let worker = j.on.clone().unwrap_or_else(|| HERE.into());
            (worker, now.saturating_sub(j.elapsed_secs))
        })
        .collect();
    let totals = history::totals(&entries, now, &running_now);
    Ok(Summary {
        library: config.library.clone(),
        videos: videos.len(),
        profiles,
        coordinator,
        coordinator_error,
        estimate,
        streak,
        totals,
    })
}

/// Ask the running coordinator, if one is configured.
fn ask(config: &Config) -> Option<Result<Status, String>> {
    let c = config.coordinator.as_ref()?;
    Some((|| {
        let token = read_token(&c.token_file)?;
        let address = local_address(&c.listen);
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .build()
            .into();
        agent
            .get(format!("http://{address}/v1/status"))
            .header("Authorization", format!("Bearer {token}"))
            .call()
            .map_err(|e| format!("can't reach the coordinator ({e}); is makeplay watch running?"))?
            .body_mut()
            .read_json::<Status>()
            .map_err(|e| format!("bad answer from the coordinator: {e}"))
    })())
}

/// `tv/Show/Season 1/Show - S01E04 - Title.mkv: profile` -> `Show - S01E04 - Title`
/// (with the profile when there are several), at most `width` characters.
fn short(label: &str, profiles: usize, width: usize) -> String {
    let (path, profile) = label.rsplit_once(": ").unwrap_or((label, ""));
    let stem = Path::new(path)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_owned());
    let text = if profiles > 1 && !profile.is_empty() {
        format!("{stem} ({profile})")
    } else {
        stem
    };
    if text.chars().count() <= width {
        text
    } else {
        let cut: String = text.chars().take(width.saturating_sub(1)).collect();
        format!("{cut}…")
    }
}

/// `1 subtitle update`, `2 subtitle updates`
fn plural(n: usize, what: &str) -> String {
    if n == 1 {
        format!("1 {what}")
    } else {
        format!("{n} {what}s")
    }
}

/// `a`, `a and b`, `a, b and c`
fn and_list(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

fn worker_name(w: &str) -> String {
    if w == HERE {
        "this machine".into()
    } else {
        w.to_owned()
    }
}

fn render_estimate(
    out: &mut String,
    e: &Estimate,
    streak: Option<&Streak>,
    totals: Option<&Totals>,
) {
    if e.to_convert > 0 {
        let _ = writeln!(
            out,
            "\nleft to convert: {} ({} of video)",
            e.to_convert,
            long_duration(e.video_secs)
        );
        let names: Vec<String> = e.workers.iter().map(|w| worker_name(w)).collect();
        match e.together_secs {
            Some(t) => {
                let mut line = format!("  ~{} with {}", long_duration(t), and_list(&names));
                let alone: Vec<String> = e
                    .alone_secs
                    .iter()
                    .filter_map(|(w, t)| {
                        t.map(|t| format!("{} ~{}", worker_name(w), long_duration(t)))
                    })
                    .collect();
                if !alone.is_empty() {
                    line.push_str(&format!("   (alone: {})", alone.join(", ")));
                }
                let _ = writeln!(out, "{line}");
            }
            None => {
                let _ = writeln!(out, "  no estimate yet: no conversions measured");
            }
        }
        if !e.unmeasured.is_empty() {
            let names: Vec<String> = e.unmeasured.iter().map(|w| worker_name(w)).collect();
            let _ = writeln!(
                out,
                "  not counted yet (no conversions measured): {}",
                and_list(&names)
            );
        }
    }
    if let Some(s) = streak {
        let by: Vec<String> = s
            .by_worker
            .iter()
            .map(|(w, n)| format!("{} {n}", worker_name(w)))
            .collect();
        let mut what = if s.converted == 0 {
            "nothing converted yet".to_owned()
        } else {
            format!(
                "{} converted, {} of video ({})",
                s.converted,
                long_duration(s.video_secs),
                by.join(", ")
            )
        };
        if s.subtitles > 0 {
            what.push_str(&format!(", {}", plural(s.subtitles, "subtitle update")));
        }
        let when = if s.ongoing {
            "busy for"
        } else {
            "last busy for"
        };
        let _ = writeln!(out, "{when} {}: {what}", long_duration(s.secs as f64));
    }
    if let Some(t) = totals {
        let mut work: Vec<(&String, &f64)> = t.work.iter().collect();
        work.sort_by(|a, b| b.1.total_cmp(a.1));
        let work: Vec<String> = work
            .iter()
            .map(|(w, secs)| format!("{} {}", worker_name(w), long_duration(**secs)))
            .collect();
        let subtitles = if t.subtitles > 0 {
            format!(", {}", plural(t.subtitles, "subtitle update"))
        } else {
            String::new()
        };
        let _ = writeln!(
            out,
            "all time: {} converted, {} of video{subtitles}, busy {} in total; work: {}",
            t.converted,
            long_duration(t.video_secs),
            long_duration(t.busy_secs),
            work.join(", ")
        );
    }
}

/// How far a running job is, in words.
fn progress(j: &JobStatus) -> String {
    let running = format!("running {}", duration(Duration::from_secs(j.elapsed_secs)));
    if j.uploading {
        return format!("uploading ({running})");
    }
    if j.preparing {
        return format!("preparing subtitles ({running})");
    }
    match (j.percent, j.left_secs) {
        (Some(p), Some(left)) => format!(
            "{p:>3.0}%  ~{} left",
            duration(Duration::from_secs_f64(left))
        ),
        (Some(p), None) => format!("{p:>3.0}%  ({running})"),
        _ => running,
    }
}

/// The summary as text. `failed` and `todo` list those videos.
pub fn render(s: &Summary, failed: bool, todo: bool, warnings: bool) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "library {}: {} videos", s.library.display(), s.videos);
    let several = s.profiles.len();
    for p in &s.profiles {
        let _ = writeln!(out, "\n{} -> {}", p.name, p.output_dir.display());
        let _ = writeln!(
            out,
            "  up to date {:>6}   ({} linked, {} converted)",
            p.linked + p.converted,
            p.linked,
            p.converted
        );
        let hint = |n: usize, flag: &str| {
            if n > 0 {
                format!("   (makeplay status {flag})")
            } else {
                String::new()
            }
        };
        let _ = writeln!(
            out,
            "  to do      {:>6}{}",
            p.todo.len(),
            if todo {
                String::new()
            } else {
                hint(p.todo.len(), "--todo")
            }
        );
        if todo {
            for (v, why) in &p.todo {
                let _ = writeln!(out, "    {v}: {why}");
            }
        }
        let _ = writeln!(
            out,
            "  failed     {:>6}{}",
            p.failed.len(),
            if failed {
                String::new()
            } else {
                hint(p.failed.len(), "--failed")
            }
        );
        if failed {
            for (v, e) in &p.failed {
                let _ = writeln!(out, "    {v}: {e}");
            }
        }
        if !p.missing_fonts.is_empty() {
            let _ = writeln!(
                out,
                "  fonts missing {:>3}{}",
                p.missing_fonts.len(),
                if warnings {
                    String::new()
                } else {
                    "   (makeplay status --warnings)".to_owned()
                }
            );
            if warnings {
                for (v, families) in &p.missing_fonts {
                    let _ = writeln!(out, "    {v}: {}", families.join(", "));
                }
            }
        }
    }

    render_estimate(&mut out, &s.estimate, s.streak.as_ref(), s.totals.as_ref());

    if let Some(e) = &s.coordinator_error {
        let _ = writeln!(out, "\ncoordinator: {e}");
    }
    let Some(c) = &s.coordinator else {
        return out;
    };
    let _ = writeln!(out, "\nworkers");
    if c.workers.is_empty() && c.running.is_empty() {
        let _ = writeln!(out, "  none connected");
    }
    let width = c
        .workers
        .iter()
        .map(|w| w.name.len())
        .chain(
            c.running
                .iter()
                .map(|j| j.on.as_deref().map_or(4, str::len)),
        )
        .max()
        .unwrap_or(4)
        .max(7);
    let line = |out: &mut String, name: &str, j: Option<&JobStatus>| {
        let _ = match j {
            Some(j) => writeln!(
                out,
                "  {name:<width$}  {:<48}  {}",
                short(&j.label, several, 48),
                progress(j)
            ),
            None => writeln!(out, "  {name:<width$}  idle"),
        };
    };
    for w in &c.workers {
        let jobs: Vec<&JobStatus> = c
            .running
            .iter()
            .filter(|j| j.on.as_deref() == Some(&w.name))
            .collect();
        if jobs.is_empty() {
            line(&mut out, &w.name, None);
        }
        for j in jobs {
            line(&mut out, &w.name, Some(j));
        }
    }
    // the coordinator itself, and workers that haven't been heard from since a restart
    for j in &c.running {
        match &j.on {
            None => line(&mut out, "here", Some(j)),
            Some(w) if !c.workers.iter().any(|x| &x.name == w) => line(&mut out, w, Some(j)),
            Some(_) => {}
        }
    }
    // jobs made and waiting for a worker, then the queue's head
    let next: Vec<(String, bool)> = c
        .waiting
        .iter()
        .map(|l| (short(l, several, 60), true))
        .chain(c.next_up.iter().take(5).map(|l| (short(l, 1, 60), false)))
        .collect();
    if !next.is_empty() {
        let _ = writeln!(out, "\nnext up");
        for (label, waiting) in next.iter().take(5) {
            let _ = match waiting {
                true => writeln!(out, "  {label:<60}  waiting for a worker"),
                false => writeln!(out, "  {label}"),
            };
        }
        if c.waiting.len() > 5 {
            let _ = writeln!(out, "  … {} more waiting", c.waiting.len() - 5);
        }
    }
    // a worker on another version than the coordinator (it switches after its job)
    let other_version = |w: &WorkerStatus| {
        (!w.version.is_empty() && !c.version.is_empty() && w.version != c.version)
            .then(|| format!("runs makeplay {}, the coordinator {}", w.version, c.version))
    };
    let problems: Vec<_> = c
        .workers
        .iter()
        .filter(|w| !w.problems.is_empty() || other_version(w).is_some())
        .collect();
    if !problems.is_empty() {
        let _ = writeln!(out, "\nproblems");
        for w in problems {
            for p in w.problems.iter().cloned().chain(other_version(w)) {
                let _ = writeln!(out, "  {:<width$}  {p}", w.name);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_addresses() {
        assert_eq!(local_address("0.0.0.0:8740"), "127.0.0.1:8740");
        assert_eq!(local_address("[::]:8740"), "[::1]:8740");
        assert_eq!(local_address("192.168.0.9:8740"), "192.168.0.9:8740");
        assert_eq!(local_address("[fd00::9]:8740"), "[fd00::9]:8740");
        assert_eq!(
            local_address("server.example.org:8740"),
            "server.example.org:8740"
        );
    }

    #[test]
    fn todo_in_the_order_it_will_be_done() {
        let todo = |items: &[(&str, &str)]| -> Vec<(String, String)> {
            items
                .iter()
                .map(|(v, w)| (v.to_string(), w.to_string()))
                .collect()
        };
        let mut t = todo(&[
            ("a.mkv", "new"),
            ("b.mkv", "changed"),
            ("c.mkv", "output missing"),
            ("d.mkv", "new"),
            ("e.mkv", "new"),
        ]);
        // no coordinator: prioritized, then by need, then path
        order_todo(&mut t, "pi", None, &["e.mkv".into()]);
        let names = |t: &[(String, String)]| t.iter().map(|(v, _)| v.clone()).collect::<Vec<_>>();
        assert_eq!(names(&t), ["e.mkv", "c.mkv", "a.mkv", "d.mkv", "b.mkv"]);

        // the coordinator's order wins, and running and waiting jobs are noted
        let c = Status {
            running: vec![JobStatus {
                label: "d.mkv: pi".into(),
                on: Some("pc".into()),
                preparing: false,
                uploading: false,
                elapsed_secs: 1,
                percent: None,
                left_secs: None,
            }],
            waiting: vec!["b.mkv: pi".into()],
            next_up: vec!["a.mkv".into()],
            ..Default::default()
        };
        order_todo(&mut t, "pi", Some(&c), &["e.mkv".into()]);
        assert_eq!(names(&t), ["d.mkv", "b.mkv", "a.mkv", "e.mkv", "c.mkv"]);
        assert_eq!(t[0].1, "new, converting on pc");
        assert_eq!(t[1].1, "changed, waiting for a worker");
    }

    #[test]
    fn labels_are_shortened() {
        let l = "tv/Fire Force/Season 1/Fire Force - S01E04 - The Hero and the Princess Bluray-1080p v2.mkv: livingroom";
        assert_eq!(
            short(l, 1, 100),
            "Fire Force - S01E04 - The Hero and the Princess Bluray-1080p v2"
        );
        assert_eq!(short(l, 1, 20), "Fire Force - S01E04…");
        assert_eq!(short("a/b.mkv: pi", 2, 40), "b (pi)");
    }

    #[test]
    fn rendering() {
        let job = |label: &str, on: Option<&str>| JobStatus {
            label: label.into(),
            on: on.map(String::from),
            preparing: false,
            uploading: false,
            elapsed_secs: 1500,
            percent: Some(43.4),
            left_secs: Some(720.0),
        };
        let s = Summary {
            library: "/lib".into(),
            videos: 5,
            profiles: vec![ProfileSummary {
                name: "livingroom".into(),
                output_dir: "/lib/rp3".into(),
                linked: 2,
                converted: 1,
                todo: vec![("a.mkv".into(), "new".into())],
                failed: vec![("b.mkv".into(), "ffmpeg failed: x".into())],
                missing_fonts: vec![],
            }],
            coordinator: Some(Status {
                workers: vec![
                    WorkerStatus {
                        name: "pc".into(),
                        problems: vec![],
                        version: "0.3.1 (b)".into(),
                    },
                    WorkerStatus {
                        name: "server".into(),
                        problems: vec!["Arial falls back to DejaVu Sans".into()],
                        version: "0.3.0 (a)".into(),
                    },
                ],
                running: vec![
                    job("tv/S/E1.mkv: livingroom", Some("pc")),
                    JobStatus {
                        preparing: true,
                        percent: None,
                        left_secs: None,
                        elapsed_secs: 30,
                        ..job("tv/S/E2.mkv: livingroom", Some("laptop"))
                    },
                ],
                waiting: vec!["tv/S/E3.mkv: livingroom".into()],
                next_up: vec!["tv/T/E1.mkv".into(), "tv/S/E4.mkv".into()],
                version: "0.3.1 (b)".into(),
            }),
            coordinator_error: None,
            estimate: Estimate::default(),
            streak: None,
            totals: None,
        };
        let text = render(&s, true, false, false);
        let expected = "\
library /lib: 5 videos

livingroom -> /lib/rp3
  up to date      3   (2 linked, 1 converted)
  to do           1   (makeplay status --todo)
  failed          1
    b.mkv: ffmpeg failed: x

workers
  pc       E1                                                 43%  ~12m 0s left
  server   idle
  laptop   E2                                                preparing subtitles (running 30s)

next up
  E3                                                            waiting for a worker
  E1
  E4

problems
  server   Arial falls back to DejaVu Sans
  server   runs makeplay 0.3.0 (a), the coordinator 0.3.1 (b)
";
        assert_eq!(text, expected, "\n{text}");
    }

    #[test]
    fn rendering_estimates() {
        let mut out = String::new();
        let e = Estimate {
            to_convert: 93,
            video_secs: 37.0 * 3600.0,
            workers: vec!["pc".into(), "server".into()],
            together_secs: Some(33.0 * 3600.0),
            alone_secs: vec![
                ("pc".into(), Some(38.0 * 3600.0)),
                ("server".into(), Some(122.0 * 3600.0)),
            ],
            unmeasured: vec!["laptop".into()],
        };
        let streak = Streak {
            secs: 74 * 3600,
            converted: 41,
            video_secs: 16.0 * 3600.0 + 300.0,
            by_worker: [("pc".to_string(), 29), (HERE.to_string(), 12)].into(),
            subtitles: 0,
            ongoing: true,
        };
        let totals = Totals {
            converted: 412,
            subtitles: 3,
            video_secs: 6.0 * 86_400.0 + 3.0 * 3600.0,
            busy_secs: 9.0 * 86_400.0 + 4.0 * 3600.0,
            work: [
                ("pc".to_string(), 2.0 * 86_400.0 + 6.0 * 3600.0),
                ("server".to_string(), 8.0 * 86_400.0 + 20.0 * 3600.0),
            ]
            .into(),
        };
        render_estimate(&mut out, &e, Some(&streak), Some(&totals));
        let expected = "
left to convert: 93 (1d 13h of video)
  ~1d 9h with pc and server   (alone: pc ~1d 14h, server ~5d 2h)
  not counted yet (no conversions measured): laptop
busy for 3d 2h: 41 converted, 16h 5m of video (this machine 12, pc 29)
all time: 412 converted, 6d 3h of video, 3 subtitle updates, busy 9d 4h in total; work: server 8d 20h, pc 2d 6h
";
        assert_eq!(out, expected, "\n{out}");
    }
}
