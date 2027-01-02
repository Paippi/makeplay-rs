//! Carrying out decisions: linking, converting, and remembering what's done.
//!
//! Each profile keeps a small state file per video in `<output_dir>/.makeplay/`, recording
//! the source it was made from (inode, size, modification time, and its subtitle sidecars),
//! the output and whether it failed. A video is redone only when that identity changes, so
//! replacing a file (even with rsync, which keeps the old modification time) or adding a
//! sidecar triggers a redo, while linking it for another profile doesn't.
//!
//! When only the subtitle sidecars changed and the conversion would otherwise be the same,
//! the previous output is remuxed with the new subtitle track instead of converted again:
//! seconds instead of hours.

use crate::analyze::{Analysis, VideoAnalysis, analyze};
use crate::config::{Config, Profile};
use crate::embed;
use crate::fontstore::{self, FontStore};
use crate::history;
use crate::job::{Finish, Job, JobSpec, Step, last_lines, log_font_choices};
use crate::library;
use crate::pool::{Converted, Pool};
use canplay::SubtitleSource;
use canplay::check::SubtitleAction;
use canplay::find_sidecars;
use makeplay_plan::args::{Prepared, ffmpeg_args, subtitle_update_args};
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
    /// Linked, with its subtitle file linked next to it for the player to load.
    LinkedWithSubtitles {
        output: PathBuf,
        subtitles: PathBuf,
    },
    Converted {
        output: PathBuf,
        elapsed: Duration,
        /// The worker that converted it, or `None` for this machine.
        by: Option<String>,
        /// Font families the subtitles asked for that couldn't be found.
        missing_fonts: Vec<String>,
    },
    /// The sidecar was put into the original video (and deleted), and the output linked.
    Embedded {
        output: PathBuf,
        sidecar: String,
    },
    /// Only the subtitles changed: the previous output was remuxed with the new ones.
    SubtitlesUpdated {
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

impl SourceId {
    /// Same video file, ignoring the sidecars.
    fn same_video(&self, other: &Self) -> bool {
        (self.ino, self.size, self.mtime_ns) == (other.ino, other.size, other.mtime_ns)
    }

    /// The recorded size and time of a subtitle file next to the video.
    fn sidecar(&self, name: &str) -> Option<&(String, u64, i128)> {
        self.sidecars.iter().find(|(n, _, _)| n == name)
    }
}

fn mtime_ns(m: &std::fs::Metadata) -> i128 {
    i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec())
}

/// What a profile last did for a video.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct State {
    source: SourceId,
    pub(crate) output: Option<PathBuf>,
    error: Option<String>,
    /// `Plan::key_without_subtitles` of the conversion that made the output.
    #[serde(default)]
    plan_key: Option<String>,
    /// A subtitle file linked next to the output.
    #[serde(default)]
    pub(crate) subtitles: Option<PathBuf>,
    /// Font families the burned subtitles asked for but that couldn't be found
    /// (ADR-0016). The video is converted again once one of them can be.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) missing_fonts: Vec<String>,
}

fn state_path(config: &Config, profile: &Profile, video: &Path) -> PathBuf {
    let rel = video.strip_prefix(&config.library).unwrap_or(video);
    let mut name = rel.as_os_str().to_owned();
    name.push(".json");
    profile.output_dir.join(".makeplay").join(name)
}

pub(crate) fn load_state(path: &Path) -> Option<State> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

/// Written to a temporary file and renamed into place, so a state is never half written
/// (a crash, or switching to a new version).
fn save_state(path: &Path, state: &State) -> std::io::Result<()> {
    crate::job::write_atomically(
        path,
        serde_json::to_string_pretty(state)
            .expect("state serializes")
            .as_bytes(),
    )
}

#[derive(Clone, Copy, Default)]
pub struct RunOptions<'p> {
    /// Retry videos that failed before even if they haven't changed.
    pub retry_failed: bool,
    /// Where conversions run: this machine and connected workers. Default: here only.
    pub pool: Option<&'p Pool>,
}

/// Bring every profile's output for `video` up to date. `on_start` is called before each
/// conversion, so callers can show progress.
pub fn run_video<'a>(
    config: &'a Config,
    video: &Path,
    opts: RunOptions,
    mut on_start: impl FnMut(&Analysis<'a>),
) -> Result<Vec<(&'a str, Outcome)>, String> {
    loop {
        match run(config, video, opts, &mut on_start, true) {
            // a job from before a restart made the output meanwhile: decide again
            Err(e) if e == crate::pool::SUPERSEDED => continue,
            result => return result,
        }
    }
}

fn run<'a>(
    config: &'a Config,
    video: &Path,
    opts: RunOptions,
    on_start: &mut dyn FnMut(&Analysis<'a>),
    allow_embed: bool,
) -> Result<Vec<(&'a str, Outcome)>, String> {
    // without a pool: the process's own coordinator and built-in worker (ADR-0018)
    let local;
    let pool = match opts.pool {
        Some(p) => p,
        None => {
            local = crate::coordinator::local_pool();
            &*local
        }
    };
    let id = SourceId::of(video).map_err(|e| format!("can't read {}: {e}", video.display()))?;
    // Outputs whose missing fonts can be found now are converted again (ADR-0016).
    let mut store: Option<FontStore> = None;
    let mut fonts_arrived = |state: &State| {
        !state.missing_fonts.is_empty() && {
            let st = store.get_or_insert_with(|| font_store(config));
            state
                .missing_fonts
                .iter()
                .any(|f| fontstore::available(video, f, st))
        }
    };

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
                Some(
                    st @ State {
                        error: None,
                        output: Some(_),
                        ..
                    },
                ) if st.output.as_deref().is_some_and(Path::exists)
                    && st.subtitles.as_deref().is_none_or(Path::exists)
                    && !fonts_arrived(&st) =>
                {
                    Some(Outcome::UpToDate)
                }
                _ => None,
            };
            (p.name.as_str(), done)
        })
        .collect();
    if outcomes.iter().all(|(_, o)| o.is_some()) {
        return Ok(outcomes.into_iter().map(|(n, o)| (n, o.unwrap())).collect());
    }

    let analysis = analyze(config, video).map_err(|e| format!("can't probe: {e}"))?;

    // A profile may put the sidecar into the original instead of remuxing a copy. The
    // original changes, so everything is redone with it, and the outputs become links.
    let mut embed_error = None;
    let wanted = analysis
        .profiles
        .iter()
        .zip(&outcomes)
        .filter(|(_, (_, done))| done.is_none())
        .find_map(|(a, _)| embed::embeddable(&analysis, a));
    if let (true, Some(sub)) = (allow_embed, wanted) {
        match embed::embed(&analysis, &sub) {
            Ok(()) => {
                let SubtitleRef::External { file_name } = &sub.source else {
                    unreachable!()
                };
                let mut outcomes = run(config, video, opts, on_start, false)?;
                for (name, outcome) in &mut outcomes {
                    let embeds = config
                        .profiles
                        .iter()
                        .any(|p| p.name == *name && p.embed_into_original);
                    if let (true, Outcome::Linked(output)) = (embeds, &*outcome) {
                        *outcome = Outcome::Embedded {
                            output: output.clone(),
                            sidecar: file_name.clone(),
                        };
                    }
                }
                return Ok(outcomes);
            }
            Err(e) => embed_error = Some(e),
        }
    }

    for ((_, outcome), a) in outcomes.iter_mut().zip(&analysis.profiles) {
        if outcome.is_some() {
            continue;
        }
        let state_file = state_path(config, a.profile, video);
        let previous = load_state(&state_file);
        let plan_key = match &a.decision {
            Ok(Decision::Convert(plan)) => Some(plan.key_without_subtitles()),
            _ => None,
        };
        let burns = matches!(&a.decision, Ok(Decision::Convert(plan)) if plan.burns_subtitles());
        let arrived = previous.as_ref().is_some_and(&mut fonts_arrived);
        let previous_missing = previous
            .as_ref()
            .map(|p| p.missing_fonts.clone())
            .unwrap_or_default();
        let unaffected = !arrived
            && match (&previous, &a.decision) {
                (Some(p), Ok(Decision::Convert(plan))) => {
                    unaffected_output(p, &id, &a.output, plan)
                }
                _ => false,
            };
        let subtitles_only = !arrived
            && previous.as_ref().is_some_and(|p| {
                subtitles_only_change(p, &id, &a.output, plan_key.as_deref(), burns)
            });
        let old_subtitles = previous.as_ref().and_then(|s| s.subtitles.clone());
        if let Some(old) = previous.and_then(|s| s.output) {
            // A previous output under another name (e.g. .mkv, now .mp4) would be stale.
            if old != a.output {
                let _ = std::fs::remove_file(old);
            }
        }
        let mut finishing: Option<crate::selfupdate::Finishing> = None;
        let failed_embed = embed_error
            .as_ref()
            .filter(|_| embed::embeddable(&analysis, a).is_some());
        let result = match &a.decision {
            _ if failed_embed.is_some() => Err(failed_embed.cloned().unwrap_or_default()),
            Err(e) => Err(e.to_string()),
            Ok(Decision::Link) => link_with_subtitles(video, a).map(|subs| match subs {
                Some(subtitles) => Outcome::LinkedWithSubtitles {
                    output: a.output.clone(),
                    subtitles,
                },
                None => Outcome::Linked(a.output.clone()),
            }),
            // Only subtitle files changed, and the output uses none of them: keep it.
            Ok(Decision::Convert(_)) if unaffected => Ok(Outcome::UpToDate),
            Ok(Decision::Convert(plan)) if subtitles_only && !plan.burns_subtitles() => {
                let started = Instant::now();
                update_subtitles(&analysis, plan, &a.output).map(|()| {
                    // the time it took counts, though it isn't a conversion (ADR-0015)
                    let entry = history::Entry {
                        finished: history::now(),
                        video: library_path(config, video),
                        profile: a.profile.name.clone(),
                        worker: history::HERE.into(),
                        duration: analysis.probe.format.duration.unwrap_or(0.0),
                        secs: started.elapsed().as_secs_f64(),
                        kind: None,
                        task: history::Task::Subtitles,
                    };
                    if let Err(e) = history::append(&config.history, &entry) {
                        eprintln!("{e}");
                    }
                    Outcome::SubtitlesUpdated {
                        output: a.output.clone(),
                        elapsed: started.elapsed(),
                    }
                })
            }
            Ok(Decision::Convert(plan)) => {
                on_start(a);
                let started = Instant::now();
                let label = format!("{}: {}", library_path(config, video), a.profile.name);
                // what to record if the result arrives after a restart (ADR-0012)
                let done = State {
                    source: id.clone(),
                    output: Some(a.output.clone()),
                    error: None,
                    plan_key: plan_key.clone(),
                    subtitles: None,
                    missing_fonts: Vec::new(),
                };
                // what the history records when it's done (ADR-0015)
                let template = history::Entry {
                    finished: 0,
                    video: library_path(config, video),
                    profile: a.profile.name.clone(),
                    worker: String::new(),
                    duration: analysis.probe.format.duration.unwrap_or(0.0),
                    secs: 0.0,
                    kind: history::Kind::of(&analysis, plan),
                    task: history::Task::Convert,
                };
                let finish = Finish {
                    output: a.output.clone(),
                    state_file: state_file.clone(),
                    state: serde_json::to_string_pretty(&done).expect("state serializes"),
                    history: Some((config.history.clone(), template.clone())),
                };
                // fonts the release forgot but its siblings have (ADR-0016)
                let extra_fonts = if plan.burns_subtitles() {
                    font_store(config).extra_fonts(video)
                } else {
                    Vec::new()
                };
                convert(&analysis, plan, &a.output, label, finish, extra_fonts, pool).map(|done| {
                    let crate::pool::Converted {
                        by,
                        secs,
                        warnings,
                        finishing: f,
                    } = done;
                    // kept until the state is saved below (ADR-0019)
                    finishing = Some(f);
                    let entry = history::Entry {
                        finished: history::now(),
                        worker: by.clone().unwrap_or_else(|| history::HERE.into()),
                        secs,
                        ..template
                    };
                    if let Err(e) = history::append(&config.history, &entry) {
                        eprintln!("{e}");
                    }
                    let mut missing_fonts: Vec<String> = warnings
                        .iter()
                        .filter_map(|w| crate::fonts::missing_family(w))
                        .collect();
                    missing_fonts.sort();
                    missing_fonts.dedup();
                    Outcome::Converted {
                        output: a.output.clone(),
                        elapsed: started.elapsed(),
                        by,
                        missing_fonts,
                    }
                })
            }
        };
        if matches!(&result, Err(e) if e == crate::pool::SUPERSEDED) {
            // nothing to record: the job from before the restart did (run_video looks again)
            return Err(crate::pool::SUPERSEDED.into());
        }
        let subtitles = match &result {
            Ok(Outcome::LinkedWithSubtitles { subtitles, .. }) => Some(subtitles.clone()),
            _ => None,
        };
        // A subtitle file linked before but no longer wanted (removed, renamed, or now
        // inside a converted output) goes too.
        if let Some(old) = old_subtitles.filter(|o| Some(o) != subtitles.as_ref()) {
            let _ = std::fs::remove_file(old);
        }
        let missing_fonts = match &result {
            Ok(Outcome::Converted { missing_fonts, .. }) => missing_fonts.clone(),
            // kept as it was: the output didn't change
            Ok(Outcome::UpToDate) => previous_missing,
            _ => Vec::new(),
        };
        let (state, done) = match result {
            Ok(o) => (
                State {
                    source: id.clone(),
                    output: Some(a.output.clone()),
                    error: None,
                    plan_key,
                    subtitles,
                    missing_fonts,
                },
                o,
            ),
            Err(e) => (
                State {
                    source: id.clone(),
                    output: None,
                    error: Some(e.clone()),
                    plan_key: None,
                    subtitles: None,
                    missing_fonts: Vec::new(),
                },
                Outcome::Failed(e),
            ),
        };
        save_state(&state_file, &state)
            .map_err(|e| format!("can't save state {}: {e}", state_file.display()))?;
        drop(finishing);
        *outcome = Some(done);
    }
    Ok(outcomes
        .into_iter()
        .map(|(n, o)| (n, o.expect("every profile handled")))
        .collect())
}

/// Where a video stands for a profile, from its record, without probing.
#[derive(Debug, Clone, PartialEq)]
pub enum Record {
    /// The output is a link to the video (or the video itself).
    Linked,
    Converted,
    /// Converted, but with fonts missing from its burned subtitles (these families).
    MissingFonts(Vec<String>),
    /// To be done: new, changed since, or its output is missing.
    Todo(&'static str),
    /// Failed, and the video hasn't changed since.
    Failed(String),
}

/// `video`'s record for `profile`.
pub fn record(config: &Config, profile: &Profile, video: &Path) -> Record {
    let Ok(id) = SourceId::of(video) else {
        return Record::Todo("can't read it");
    };
    let Some(state) = load_state(&state_path(config, profile, video)) else {
        return Record::Todo("new");
    };
    if state.source != id {
        return Record::Todo("changed");
    }
    if let Some(e) = state.error {
        return Record::Failed(e);
    }
    let output_ok = state.output.as_deref().is_some_and(Path::exists)
        && state.subtitles.as_deref().is_none_or(Path::exists);
    match state.output {
        Some(o) if output_ok => {
            if same_file(video, &o) {
                Record::Linked
            } else if !state.missing_fonts.is_empty() {
                Record::MissingFonts(state.missing_fonts)
            } else {
                Record::Converted
            }
        }
        _ => Record::Todo("output missing"),
    }
}

/// What `adopt` found for one profile.
#[derive(Debug, Clone, PartialEq)]
pub enum Adopted {
    /// makeplay already has a record for this video.
    AlreadyRecorded,
    /// An existing output was recorded as up to date.
    Adopted(PathBuf),
    /// With `relink`: the video plays as it is, so the existing copies were replaced with
    /// a hard link to the original.
    Relinked {
        output: PathBuf,
        replaced: Vec<PathBuf>,
    },
    /// No output exists; the video will be handled on the next run.
    NoOutput,
}

/// Record outputs that already exist (made by another tool, such as a script makeplay
/// replaces) as up to date, so they aren't converted again. An output counts if the
/// video's mirrored path in the profile's output folder exists with the extension
/// `mp4`, `mkv` or the video's own. The record is the same as after a successful run, so
/// later changes to the video are picked up as usual.
///
/// Without `relink`, nothing is probed or converted. With `relink`, each video is probed,
/// and where the device plays it as it is, the existing outputs (typically re-encoded
/// copies) are deleted and replaced with a hard link to the original, as `run` would have
/// made. Only files at the video's mirrored output paths are touched.
pub fn adopt_video<'a>(
    config: &'a Config,
    video: &Path,
    relink: bool,
) -> Result<Vec<(&'a str, Adopted)>, String> {
    let id = SourceId::of(video).map_err(|e| format!("can't read {}: {e}", video.display()))?;
    let own = video
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("mkv")
        .to_owned();
    let mut extensions = vec![own.as_str()];
    for ext in ["mp4", "mkv"] {
        if !extensions.contains(&ext) {
            extensions.push(ext);
        }
    }
    let analysis = if relink {
        Some(analyze(config, video).map_err(|e| format!("can't probe: {e}"))?)
    } else {
        None
    };

    let mut results = Vec::new();
    for (i, profile) in config.profiles.iter().enumerate() {
        let state_file = state_path(config, profile, video);
        let recorded = load_state(&state_file).is_some_and(|s| {
            s.source == id && s.error.is_none() && s.output.as_deref().is_some_and(Path::exists)
        });
        let existing: Vec<PathBuf> = extensions
            .iter()
            .map(|ext| library::output_path(&config.library, &profile.output_dir, video, ext))
            .filter(|p| p.exists())
            .collect();
        let plays_as_is = analysis
            .as_ref()
            .map(|a| &a.profiles[i])
            .filter(|a| matches!(a.decision, Ok(Decision::Link)));

        let save = |output: &Path, subtitles: Option<PathBuf>| {
            let state = State {
                source: id.clone(),
                output: Some(output.to_path_buf()),
                error: None,
                plan_key: None,
                subtitles,
                missing_fonts: Vec::new(),
            };
            save_state(&state_file, &state)
                .map_err(|e| format!("can't save state {}: {e}", state_file.display()))
        };
        let result = match (plays_as_is, existing.first()) {
            (_, None) => Adopted::NoOutput,
            (Some(la), Some(_)) => {
                let target = la.output.clone();
                if same_file(video, &target) && existing.len() == 1 {
                    if recorded {
                        Adopted::AlreadyRecorded
                    } else {
                        let subtitles = link_with_subtitles(video, la)?;
                        save(&target, subtitles)?;
                        Adopted::Adopted(target)
                    }
                } else {
                    // Copies to replace, found before linking (the target may be one of them).
                    let replaced: Vec<PathBuf> = existing
                        .into_iter()
                        .filter(|p| !same_file(video, p))
                        .collect();
                    let subtitles = link_with_subtitles(video, la)?;
                    for p in replaced.iter().filter(|p| **p != target) {
                        std::fs::remove_file(p)
                            .map_err(|e| format!("can't remove {}: {e}", p.display()))?;
                    }
                    save(&target, subtitles)?;
                    Adopted::Relinked {
                        output: target,
                        replaced,
                    }
                }
            }
            (None, Some(_)) if recorded => Adopted::AlreadyRecorded,
            (None, Some(found)) => {
                save(found, None)?;
                Adopted::Adopted(found.clone())
            }
        };
        results.push((profile.name.as_str(), result));
    }
    Ok(results)
}

/// Whether `a` and `b` are the same file (hard links of each other).
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => (a.dev(), a.ino()) == (b.dev(), b.ino()),
        _ => false,
    }
}

/// Whether only the sidecars changed since `previous` made `output` with the same plan
/// (apart from subtitles), so the output can be remuxed instead of converted again.
///
/// States without a plan key (outputs taken over with `adopt`) are trusted to match: the
/// output is at the path today's plan would use, and converting it again only because a
/// subtitle arrived would waste hours. Not when today's plan burns subtitles in: whether
/// the adopted output has them burned in can't be known.
fn subtitles_only_change(
    previous: &State,
    now: &SourceId,
    output: &Path,
    plan_key: Option<&str>,
    burns: bool,
) -> bool {
    previous.error.is_none()
        && previous.source != *now
        && previous.source.same_video(now)
        && previous.output.as_deref() == Some(output)
        && output.exists()
        && plan_key.is_some()
        && previous
            .plan_key
            .as_deref()
            .map_or(!burns, |key| Some(key) == plan_key)
}

/// Whether `video` itself (not its subtitle files) is the one recorded for `profile`.
pub fn video_unchanged(config: &Config, profile: &Profile, video: &Path) -> bool {
    match (
        SourceId::of(video),
        load_state(&state_path(config, profile, video)),
    ) {
        (Ok(now), Some(previous)) => previous.source.same_video(&now),
        _ => false,
    }
}

/// Whether `video`'s existing output for `profile` stays right with `plan` although the
/// video counts as changed (see [`unaffected_output`]).
pub fn output_unaffected(config: &Config, profile: &Profile, video: &Path, plan: &Plan) -> bool {
    let (Ok(now), Some(previous)) = (
        SourceId::of(video),
        load_state(&state_path(config, profile, video)),
    ) else {
        return false;
    };
    let output = previous.output.clone().unwrap_or_default();
    unaffected_output(&previous, &now, &output, plan)
}

/// Whether an existing output stays right although the video counts as changed: the
/// video itself is the same, only its subtitle files changed, the plan is the one the
/// output was made with, and the output uses no subtitle file, or only one that didn't
/// change (and, if it isn't burned, no file it may have carried was removed or edited). A new subtitle file in another language then costs nothing, where it would
/// otherwise mean converting again (hours, when subtitles are burned in).
fn unaffected_output(previous: &State, now: &SourceId, output: &Path, plan: &Plan) -> bool {
    let sidecar_unchanged = |name: &str| {
        let was = previous.source.sidecar(name);
        was.is_some() && was == now.sidecar(name)
    };
    let burned_file_unchanged = match &plan.video {
        VideoPlan::Encode(e) => match &e.burn {
            Some(Burn::Text {
                source: SubtitleRef::External { file_name },
            }) => sidecar_unchanged(file_name),
            _ => true,
        },
        VideoPlan::Copy { .. } => true,
    };
    // With a soft track, the track may have been chosen differently: the subtitle update
    // handles that. Without one, an output that isn't burned may still carry a track from a
    // file that's since been removed or edited, so only added files are harmless then. A
    // burned output has no soft track.
    let only_added = previous
        .source
        .sidecars
        .iter()
        .all(|(name, _, _)| sidecar_unchanged(name));
    let soft_unchanged = plan.subtitle.is_none() && (plan.burns_subtitles() || only_added);
    previous.error.is_none()
        && previous.source != *now
        && previous.source.same_video(now)
        && previous.output.as_deref() == Some(output)
        && output.exists()
        && previous.plan_key.as_deref() == Some(plan.key_without_subtitles().as_str())
        && soft_unchanged
        && burned_file_unchanged
}

/// Remux the existing `output` with `plan`'s subtitle track, keeping its video and audio.
fn update_subtitles(v: &VideoAnalysis, plan: &Plan, output: &Path) -> Result<(), String> {
    let dir = v.video.parent().unwrap_or(Path::new("."));
    let mut prepared = Prepared::default();
    if let Some(s) = &plan.subtitle
        && let SubtitleRef::External { file_name } = &s.source
    {
        prepared.sidecar = Some(dir.join(file_name));
    }
    let partial = partial_path(output);
    let args = subtitle_update_args(plan, output, &v.video, &prepared, &partial)
        .map_err(|e| e.to_string())?;
    let out = Command::new("ffmpeg")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .output()
        .map_err(|e| format!("can't run ffmpeg: {e}"))?;
    if out.status.success() {
        std::fs::rename(&partial, output)
            .map_err(|e| format!("can't replace {}: {e}", output.display()))
    } else {
        let _ = std::fs::remove_file(&partial);
        Err(format!(
            "ffmpeg failed to update subtitles: {}",
            last_lines(&out.stderr)
        ))
    }
}

/// Link the video at its output, and when the player loads the selected subtitle file by
/// itself, link that file next to the output under the matching name
/// (`Movie.en.srt` beside `Movie.mkv`). Returns the subtitle link, if any.
fn link_with_subtitles(video: &Path, a: &Analysis) -> Result<Option<PathBuf>, String> {
    link(video, &a.output)?;
    let Some(SubtitleSource::External { file_name, .. }) = a
        .selection
        .subtitle
        .as_ref()
        .map(|s| &s.source)
        .filter(|_| a.report.subtitle == SubtitleAction::Sidecar)
    else {
        return Ok(None);
    };
    // Keep the part after the video's name: "Movie.en.srt" -> ".en.srt"
    let stem = video
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let suffix = file_name.strip_prefix(stem).unwrap_or(file_name);
    let out_stem = a
        .output
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let target = a.output.with_file_name(format!("{out_stem}{suffix}"));
    let source = video.parent().unwrap_or(Path::new(".")).join(file_name);
    link(&source, &target)?;
    Ok(Some(target))
}

/// Hard link `source` at `output`, replacing whatever is there. Falls back to a relative
/// symlink when the output is on another file system.
fn link(source: &Path, output: &Path) -> Result<(), String> {
    let dir = output.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| format!("can't create {}: {e}", dir.display()))?;
    // Already a hard link to it: nothing to do. (Renaming a second link to the same file
    // over it would do nothing and leave the temporary link behind.)
    if same_file(source, output) {
        return Ok(());
    }
    let tmp = partial_path(output);
    let _ = std::fs::remove_file(&tmp);
    if std::fs::hard_link(source, &tmp).is_err() {
        std::os::unix::fs::symlink(relative_path(dir, source), &tmp)
            .map_err(|e| format!("can't link {}: {e}", output.display()))?;
    }
    let result = std::fs::rename(&tmp, output)
        .map_err(|e| format!("can't create {}: {e}", output.display()));
    let _ = std::fs::remove_file(&tmp);
    result
}

/// The font store, next to the configuration.
fn font_store(config: &Config) -> FontStore {
    let dir = config.history.parent().unwrap_or(Path::new("."));
    FontStore::open(dir, &config.library)
}

/// `video`'s path in the library, for messages.
fn library_path(config: &Config, video: &Path) -> String {
    video
        .strip_prefix(&config.library)
        .unwrap_or(video)
        .display()
        .to_string()
}

/// Convert for `plan` on a free slot of `pool` (here or on a worker), writing to a hidden
/// partial file renamed into place on success. Returns the worker that did it.
fn convert(
    v: &VideoAnalysis,
    plan: &Plan,
    output: &Path,
    label: String,
    finish: Finish,
    extra_fonts: Vec<PathBuf>,
    pool: &Pool,
) -> Result<Converted, String> {
    let dir = output.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| format!("can't create {}: {e}", dir.display()))?;
    let work = TempDir::new().map_err(|e| format!("can't create a temporary directory: {e}"))?;

    // The job refers to its inputs by placeholder, and subtitles and fonts are prepared
    // in its working directory by its own steps, so it runs the same here and on a
    // worker (ADR-0012).
    let mut inputs = vec![v.video.clone()];
    let (steps, mut placeholders) = prepare(v, plan, &mut inputs);
    // Extra fonts go into the fonts folder as files of the job, which a worker downloads.
    let mut files = Vec::new();
    for (i, font) in extra_fonts.iter().enumerate() {
        let name = font
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| format!("{i}.ttf"));
        let rel = format!("fonts/store-{i}-{name}");
        let to = work.0.join(&rel);
        let _ = std::fs::create_dir_all(work.0.join("fonts"));
        if std::fs::copy(font, &to).is_ok() {
            files.push(rel);
        }
    }
    if !files.is_empty() && placeholders.burn_file.is_some() {
        placeholders.fonts_dir = Some("fonts".into());
    }
    let args = ffmpeg_args(
        plan,
        Path::new("@input0"),
        &placeholders,
        Path::new("@output"),
    )
    .map_err(|e| e.to_string())?
    .into_iter()
    .map(|a| {
        a.into_string()
            .map_err(|a| format!("argument {a:?} isn't valid UTF-8"))
    })
    .collect::<Result<Vec<_>, _>>()?;
    let mut args = args;
    log_font_choices(&mut args);
    let spec = JobSpec {
        args,
        inputs: inputs
            .iter()
            .map(|p| {
                p.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect(),
        files,
        prepare: steps,
        output_ext: plan.container.extension().to_owned(),
        label,
        duration: v.probe.format.duration,
    };
    let partial = partial_path(output);
    let by = pool.convert(Job {
        spec,
        inputs,
        work: work.0.clone(),
        output: partial.clone(),
        finish: Some(finish),
    })?;
    std::fs::rename(&partial, output)
        .map_err(|e| format!("can't create {}: {e}", output.display()))?;
    Ok(by)
}

/// The input placeholder for `path`, adding it to `inputs` if it's new.
fn input(inputs: &mut Vec<PathBuf>, path: PathBuf) -> String {
    let n = inputs.iter().position(|p| *p == path).unwrap_or_else(|| {
        inputs.push(path);
        inputs.len() - 1
    });
    format!("@input{n}")
}

/// The steps that prepare subtitles to burn and the source's fonts in the job's working
/// directory, and the prepared files as FFmpeg will see them.
fn prepare(v: &VideoAnalysis, plan: &Plan, inputs: &mut Vec<PathBuf>) -> (Vec<Step>, Prepared) {
    let dir = v.video.parent().unwrap_or(Path::new("."));
    let mut prepared = Prepared::default();
    let mut steps = Vec::new();
    if let Some(s) = &plan.subtitle
        && let SubtitleRef::External { file_name } = &s.source
    {
        prepared.sidecar = Some(input(inputs, dir.join(file_name)).into());
    }
    let VideoPlan::Encode(e) = &plan.video else {
        return (steps, prepared);
    };
    let Some(Burn::Text { source }) = &e.burn else {
        return (steps, prepared);
    };
    let mut args: Vec<String> = ["-hide_banner", "-nostdin", "-v", "error", "-y", "-i"]
        .map(String::from)
        .to_vec();
    match source {
        SubtitleRef::Embedded { index } => {
            args.extend(["@input0".into(), "-map".into(), format!("0:{index}")]);
            // Styled ASS subtitles may rely on fonts attached to the file.
            steps.push(Step::Fonts {
                input: 0,
                dir: "fonts".into(),
            });
            prepared.fonts_dir = Some("fonts".into());
        }
        SubtitleRef::External { file_name } => {
            args.push(input(inputs, dir.join(file_name)));
        }
    }
    args.extend(["-c:s", "ass", "subtitles.ass"].map(String::from));
    steps.push(Step::Ffmpeg(args));
    prepared.burn_file = Some("subtitles.ass".into());
    (steps, prepared)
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
    fn linking_again_leaves_nothing_behind() {
        let d = std::env::temp_dir().join(format!("makeplay-relink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("out")).unwrap();
        std::fs::write(d.join("v.mkv"), "v").unwrap();
        std::fs::write(d.join("w.mkv"), "w").unwrap();
        let out = d.join("out/v.mkv");
        for source in ["v.mkv", "v.mkv", "w.mkv", "w.mkv"] {
            link(&d.join(source), &out).unwrap();
            assert!(same_file(&d.join(source), &out));
            let names: Vec<_> = std::fs::read_dir(d.join("out"))
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert_eq!(names, ["v.mkv"], "after linking {source}");
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn partial_files_are_hidden() {
        assert_eq!(
            partial_path(Path::new("/o/a/x.mp4")),
            Path::new("/o/a/.x.mp4.partial")
        );
    }
}
