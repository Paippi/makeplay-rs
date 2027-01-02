use clap::{Parser, Subcommand};
use makeplay::analyze::analyze;
use makeplay::config::Config;
use makeplay::coordinator::{self, read_token};
use makeplay::pool::Pool;
use makeplay::priority::{self, Priorities};
use makeplay::queue::Queue;
use makeplay::report::duration;
use makeplay::run::{Adopted, Outcome, RunOptions, adopt_video, run_video};
use makeplay::watch::{WatchOptions, remove_partials, state_dir, watch};
use makeplay::worker::WorkerOptions;
use makeplay::{library, prune, report};
use makeplay_plan::Decision;
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Keep a video library playable on your devices: link what plays, convert what doesn't.
#[derive(Parser)]
#[command(version = env!("MAKEPLAY_VERSION"))]
struct Cli {
    /// Configuration file [default: ./makeplay.toml if it exists, otherwise
    /// ~/.config/makeplay/makeplay.toml]
    #[arg(short, long, env = "MAKEPLAY_CONFIG")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum HistoryCommand {
    /// Add conversions from makeplay's log, read from stdin:
    /// journalctl --user -u makeplay -o short-unix | makeplay history import
    Import,
}

#[derive(Subcommand)]
enum Command {
    /// Show what would be done for each video and profile, without changing anything.
    Plan {
        /// Also show the FFmpeg command for each conversion.
        #[arg(long)]
        commands: bool,
        /// Videos to plan (default: the whole library).
        files: Vec<PathBuf>,
    },
    /// Link or convert every video that isn't up to date for each profile.
    Run {
        /// Retry videos that failed before, even if they haven't changed.
        #[arg(long)]
        retry_failed: bool,
        /// Videos to process (default: the whole library).
        files: Vec<PathBuf>,
    },
    /// Record outputs that already exist (e.g. made by a script makeplay replaces) as up to
    /// date, so they aren't converted again. Nothing is converted.
    Adopt {
        /// Also replace outputs of videos that play as they are (re-encoded copies) with
        /// hard links to the originals. Probes every video; deletes those copies.
        #[arg(long)]
        relink: bool,
        /// Videos whose outputs to adopt (default: the whole library).
        files: Vec<PathBuf>,
    },
    /// Show where the library stands for each profile and, with a coordinator, what the
    /// workers are doing. Reads records only; nothing is probed or changed.
    Status {
        /// List the videos that failed, with their errors.
        #[arg(long)]
        failed: bool,
        /// List the videos still to do, with why.
        #[arg(long)]
        todo: bool,
        /// List the videos whose burned subtitles lack fonts, and which.
        #[arg(long)]
        warnings: bool,
        /// Everything as JSON.
        #[arg(long)]
        json: bool,
    },
    /// The record of finished conversions that status learns speeds from.
    History {
        #[command(subcommand)]
        command: HistoryCommand,
    },
    /// Remove outputs whose video is gone from the library (deleted, or upgraded under
    /// another name), with their subtitle files and records. `watch` does this by itself.
    Prune {
        /// Only show what would be removed.
        #[arg(long)]
        dry_run: bool,
        /// Remove even when most outputs' videos seem to be gone (normally a sign that the
        /// library isn't mounted).
        #[arg(long)]
        force: bool,
        /// Files or folders in the library to look at (default: all of it).
        paths: Vec<PathBuf>,
    },
    /// Have the running `makeplay watch` look at these videos next, ahead of the rest of
    /// its queue (e.g. to watch them soon). Folders mean every video in them.
    Prioritize {
        /// Videos or folders in the library (absolute, or relative to here or the library).
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Process the library, then keep watching it and process new and changed videos.
    Watch {
        /// Seconds a changed file must stay unchanged before it's processed.
        #[arg(long, default_value_t = 10)]
        settle: u64,
        /// Minutes between full rescans of the library (catches anything missed).
        #[arg(long, default_value_t = 60)]
        rescan: u64,
    },
    /// Convert for a coordinator (`makeplay watch` with a `[coordinator]` section) on
    /// another machine, until stopped. Needs no configuration file or library access.
    Worker {
        /// The coordinator's address, e.g. http://192.168.0.2:8740.
        #[arg(long, env = "MAKEPLAY_SERVER")]
        server: String,
        /// File holding the shared token (the coordinator's `token_file`).
        #[arg(long, env = "MAKEPLAY_TOKEN_FILE")]
        token_file: PathBuf,
        /// This worker's name in the coordinator's log (default: the host name).
        #[arg(long)]
        name: Option<String>,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Command::Worker {
        server,
        token_file,
        name,
    } = cli.command
    {
        return worker(server, &token_file, name);
    }
    let path = cli.config.unwrap_or_else(default_config);
    let config = match Config::load(&path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };

    match cli.command {
        Command::Plan { commands, files } => plan(&config, commands, files),
        Command::Run {
            retry_failed,
            files,
        } => {
            let Ok(files) = videos(&config, files) else {
                return ExitCode::FAILURE;
            };
            let opts = RunOptions {
                retry_failed,
                pool: None,
            };
            let (done, failed) = process(&config, opts, &files);
            println!(
                "\n{} videos: {done} linked or converted, {failed} failed",
                files.len()
            );
            if failed > 0 {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        Command::Adopt { relink, files } => adopt(&config, relink, files),
        Command::History {
            command: HistoryCommand::Import,
        } => import_history(&config),
        Command::Status {
            failed,
            todo,
            warnings,
            json,
        } => match makeplay::status::summarize(&config) {
            Ok(summary) if json => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&summary).expect("serializes")
                );
                ExitCode::SUCCESS
            }
            Ok(summary) => {
                print!(
                    "{}",
                    makeplay::status::render(&summary, failed, todo, warnings)
                );
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
        },
        Command::Prune {
            dry_run,
            force,
            paths,
        } => {
            let paths = if paths.is_empty() {
                vec![config.library.clone()]
            } else {
                paths
                    .into_iter()
                    .map(|p| std::path::absolute(&p).unwrap_or(p))
                    .collect()
            };
            let mut ok = true;
            let mut removed = 0;
            for path in &paths {
                match prune_path(&config, path, dry_run, force) {
                    Some(n) => removed += n,
                    None => ok = false,
                }
            }
            let verb = if dry_run { "would remove" } else { "removed" };
            println!("{verb} {removed} outputs of videos that are gone");
            if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Command::Prioritize { paths } => prioritize(&config, paths),
        Command::Worker { .. } => unreachable!("handled above"),
        Command::Watch { settle, rescan } => {
            // Workers first: one may be waiting to carry on with a job from before a
            // restart, and its input must be served again soon. Conversions always go to workers (ADR-0018): without a [coordinator], one
            // built into this process; with one, `local_jobs` built-in ones besides any
            // `makeplay worker`s.
            let builtin = config.coordinator.as_ref().map_or(1, |c| c.local_jobs);
            let pool = match &config.coordinator {
                None => makeplay::coordinator::local_pool(),
                Some(c) => {
                    let token = match read_token(&c.token_file) {
                        Ok(t) => t,
                        Err(e) => {
                            eprintln!("error: {e}");
                            return ExitCode::FAILURE;
                        }
                    };
                    let pool =
                        match Pool::new(|m| println!("{m}")).with_jobs_dir(c.jobs_dir.clone()) {
                            Ok(p) => Arc::new(p),
                            Err(e) => {
                                eprintln!("error: {e}");
                                return ExitCode::FAILURE;
                            }
                        };
                    let address =
                        match coordinator::start(&c.listen, token.clone(), Arc::clone(&pool)) {
                            Ok(a) => a,
                            Err(e) => {
                                eprintln!("error: {e}");
                                return ExitCode::FAILURE;
                            }
                        };
                    println!("taking workers on {}", c.listen);
                    coordinator::start_builtin_workers(&address, &token, c.local_jobs);
                    pool
                }
            };
            if builtin > 0 {
                for p in makeplay::fonts::check() {
                    println!("problem on this machine: {}", p.message);
                }
            }
            // a replaced program file: switch to the new version once nothing would be
            // lost (ADR-0019); workers carry on meanwhile, as through a restart
            if let Some(mut program) = makeplay::selfupdate::Program::current() {
                let pool = Arc::clone(&pool);
                std::thread::spawn(move || {
                    loop {
                        std::thread::sleep(Duration::from_secs(5));
                        if program.replaced() {
                            pool.when_quiet(|| {
                                println!("makeplay was updated; switching to the new version");
                                // returns only if it failed (and said so)
                                let _ = program.switch();
                            });
                        }
                    }
                });
            }
            let removed = remove_partials(&config, &pool.leased_outputs());
            if removed > 0 {
                println!("removed {removed} partial files from an interrupted run");
            }
            println!(
                "watching {} (makeplay {})",
                config.library.display(),
                makeplay::selfupdate::VERSION
            );
            let opts = WatchOptions {
                settle: Duration::from_secs(settle),
                rescan: Duration::from_secs(rescan * 60),
            };
            let run_opts = RunOptions {
                retry_failed: false,
                pool: Some(&pool),
            };
            let queue = Arc::new(Queue::default());
            let priorities = Priorities::open(&state_dir(&config));
            let (q, library) = (Arc::clone(&queue), config.library.clone());
            pool.set_next_up(move || {
                q.next_up(usize::MAX)
                    .iter()
                    .map(|p| p.strip_prefix(&library).unwrap_or(p).display().to_string())
                    .collect()
            });
            std::thread::scope(|scope| {
                scope.spawn(|| dispatch(&config, run_opts, &pool, &queue, &priorities));
                let result = watch(&config, opts, &queue, &priorities, |paths| {
                    for path in paths {
                        prune_path(&config, path, false, false);
                    }
                });
                // The watch only ends on an error. The dispatcher never ends, and jobs it
                // started are resumed by the next start, so don't wait for them.
                if let Err(e) = result {
                    eprintln!("error: {e}");
                }
                std::process::exit(1)
            })
        }
    }
}

/// `makeplay.toml` in the current folder if there is one, otherwise the user's
/// `$XDG_CONFIG_HOME/makeplay/makeplay.toml` (`~/.config/makeplay/makeplay.toml`).
fn default_config() -> PathBuf {
    let here = PathBuf::from("makeplay.toml");
    if here.exists() {
        return here;
    }
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
    config_home.map_or(here, |d| d.join("makeplay/makeplay.toml"))
}

/// The given videos and the videos in the given folders, or every video in the library.
/// Paths may be absolute, or relative to the current folder or the library; they must be
/// in the library, as outputs mirror their place in it.
fn videos(config: &Config, files: Vec<PathBuf>) -> Result<Vec<PathBuf>, ()> {
    let exclude: Vec<_> = config
        .profiles
        .iter()
        .map(|p| p.output_dir.clone())
        .collect();
    let scan = |dir: &Path| {
        library::scan(dir, &exclude)
            .map_err(|e| eprintln!("error: can't scan {}: {e}", dir.display()))
    };
    if files.is_empty() {
        return scan(&config.library);
    }
    let mut found = Vec::new();
    for file in files {
        let Some(path) = in_library(config, &file) else {
            eprintln!(
                "error: {} isn't in the library ({})",
                file.display(),
                config.library.display()
            );
            return Err(());
        };
        if path.is_dir() {
            found.extend(scan(&path)?);
        } else {
            found.push(path);
        }
    }
    Ok(found)
}

/// `path` (absolute, or relative to the current folder or the library) as an existing
/// absolute path in the library.
fn in_library(config: &Config, path: &Path) -> Option<PathBuf> {
    [
        std::path::absolute(path).unwrap_or(path.to_path_buf()),
        config.library.join(path),
    ]
    .map(|p| makeplay::config::lexical(&p))
    .into_iter()
    .find(|p| p.exists() && p.starts_with(&config.library))
}

/// Look at the videos in `queue` as they come, side by side up to the pool's capacity,
/// forever (the watch mode).
fn dispatch(
    config: &Config,
    opts: RunOptions,
    pool: &Pool,
    queue: &Queue,
    priorities: &Priorities,
) {
    let running = AtomicUsize::new(0);
    // Videos with a run going, and those queued again meanwhile: a video never has two
    // runs at once (they'd make two jobs for one output); it's looked at again after.
    let active: Mutex<(HashSet<PathBuf>, HashSet<PathBuf>)> = Mutex::default();
    let lock = || active.lock().unwrap_or_else(|e| e.into_inner());
    std::thread::scope(|scope| {
        loop {
            // A video whose job a worker carries on from before a restart goes first,
            // whatever its place: its run takes the job over rather than making another.
            // Until then such jobs keep their slots busy.
            let carried = pool.carried_on();
            let rel = |p: &Path| {
                p.strip_prefix(&config.library)
                    .unwrap_or(p)
                    .display()
                    .to_string()
            };
            let taken = if carried.is_empty() {
                None
            } else {
                let busy = lock().0.clone();
                queue.take_first(|p| {
                    let prefix = format!("{}: ", rel(p));
                    !busy.contains(p) && carried.iter().any(|l| l.starts_with(&prefix))
                })
            };
            let next = match taken {
                Some(t) => Some(t),
                None if running.load(Ordering::SeqCst) + carried.len() >= pool.capacity() => {
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
                None => queue.pop(Duration::from_secs(1)),
            };
            let Some((file, i, n)) = next else {
                continue;
            };
            {
                let mut a = lock();
                if a.0.contains(&file) {
                    a.1.insert(file);
                    continue;
                }
                a.0.insert(file.clone());
            }
            running.fetch_add(1, Ordering::SeqCst);
            let (running, active) = (&running, &active);
            let prefix = if n > 1 {
                format!("[{i}/{n}] ")
            } else {
                String::new()
            };
            scope.spawn(move || {
                process_one(config, opts, &file, &prefix);
                // done (or failed): only now is a priority used up, not when a worker
                // got the job, as workers can stop
                priorities.finished(&file);
                let again = {
                    let mut a = active.lock().unwrap_or_else(|e| e.into_inner());
                    a.0.remove(&file);
                    a.1.remove(&file)
                };
                if again {
                    queue.push_front([file]);
                }
                running.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });
}

/// Leave `paths` for the running watch to take next.
fn prioritize(config: &Config, paths: Vec<PathBuf>) -> ExitCode {
    let mut found = Vec::new();
    for path in paths {
        match in_library(config, &path).as_ref() {
            Some(p) if p.is_dir() || library::is_video(p) => {
                if !found.contains(p) {
                    found.push(p.clone());
                }
            }
            // a subtitle file (e.g. from `*S01E03*`): its video; anything else is skipped
            Some(p) => {
                let videos = makeplay::watch::affected(config, p);
                if videos.is_empty() {
                    let why = if library::is_subtitle(p) {
                        "no video for this subtitle file"
                    } else {
                        "not a video"
                    };
                    eprintln!("skipping {}: {why}", p.display());
                }
                for v in videos {
                    if !found.contains(&v) {
                        found.push(v);
                    }
                }
            }
            None => {
                eprintln!(
                    "error: {} isn't in the library ({})",
                    path.display(),
                    config.library.display()
                );
                return ExitCode::FAILURE;
            }
        }
    }
    if found.is_empty() {
        eprintln!("error: no videos given");
        return ExitCode::FAILURE;
    }
    let file = priority::inbox(&state_dir(config));
    let text: String = found.iter().map(|p| format!("{}\n", p.display())).collect();
    let written = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file)
        .and_then(|mut f| f.write_all(text.as_bytes()));
    if let Err(e) = written {
        eprintln!("error: can't write {}: {e}", file.display());
        return ExitCode::FAILURE;
    }
    for p in &found {
        println!(
            "next: {}",
            p.strip_prefix(&config.library).unwrap_or(p).display()
        );
    }
    println!("(taken by the running `makeplay watch` within a second, and kept until done)");
    ExitCode::SUCCESS
}

/// Bring `files` up to date, printing what happens (nothing for videos already up to
/// date). Videos are processed side by side when the pool has more than one conversion
/// slot (connected workers). Returns how many profile outputs were made and how many
/// failed.
fn process(config: &Config, opts: RunOptions, files: &[PathBuf]) -> (usize, usize) {
    // without a pool: this process's own coordinator and built-in worker (ADR-0018)
    let local;
    let pool = match opts.pool {
        Some(p) => p,
        None => {
            local = makeplay::coordinator::local_pool();
            &*local
        }
    };
    let opts = RunOptions {
        pool: Some(pool),
        ..opts
    };
    let counts = Mutex::new((0, 0));
    let running = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for (i, file) in files.iter().enumerate() {
            while running.load(Ordering::SeqCst) >= pool.capacity() {
                std::thread::sleep(Duration::from_millis(100));
            }
            running.fetch_add(1, Ordering::SeqCst);
            let (counts, running) = (&counts, &running);
            let prefix = if files.len() > 1 {
                format!("[{}/{}] ", i + 1, files.len())
            } else {
                String::new()
            };
            scope.spawn(move || {
                let (d, f) = process_one(config, opts, file, &prefix);
                let mut c = counts.lock().unwrap_or_else(|e| e.into_inner());
                c.0 += d;
                c.1 += f;
                running.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });
    counts.into_inner().unwrap_or_else(|e| e.into_inner())
}

fn process_one(config: &Config, opts: RunOptions, file: &Path, prefix: &str) -> (usize, usize) {
    let rel = |p: &Path| {
        p.strip_prefix(&config.library)
            .unwrap_or(p)
            .display()
            .to_string()
    };
    let (mut done, mut failed) = (0, 0);
    let results = run_video(config, file, opts, |a| {
        println!(
            "{prefix}{}: {} {} ...",
            rel(file),
            a.profile.name,
            a.report.verdict
        );
        let _ = std::io::stdout().flush();
    });
    let outcomes = match results {
        Ok(o) => o,
        Err(e) => {
            println!("{prefix}{}: {e}", rel(file));
            return (0, 1);
        }
    };
    for (profile, outcome) in outcomes {
        let line = match &outcome {
            Outcome::UpToDate => continue,
            Outcome::FailedBefore(_) => {
                failed += 1;
                continue;
            }
            Outcome::Linked(o) => format!("linked -> {}", rel(o)),
            Outcome::LinkedWithSubtitles { output, subtitles } => {
                format!("linked -> {}, with {}", rel(output), rel(subtitles))
            }
            Outcome::Converted {
                output,
                elapsed,
                by,
                missing_fonts,
            } => {
                // a built-in worker (ADR-0018) is this machine: no need to say
                let on = by
                    .as_ref()
                    .filter(|w| !w.starts_with(makeplay::history::HERE))
                    .map(|w| format!(" on {w}"))
                    .unwrap_or_default();
                let missing = if missing_fonts.is_empty() {
                    String::new()
                } else {
                    format!(" (fonts missing: {})", missing_fonts.join(", "))
                };
                format!(
                    "converted{on} in {} -> {}{missing}",
                    duration(*elapsed),
                    rel(output)
                )
            }
            Outcome::Embedded { output, sidecar } => {
                format!(
                    "{sidecar} embedded into the original, linked -> {}",
                    rel(output)
                )
            }
            Outcome::SubtitlesUpdated { output, elapsed } => {
                format!(
                    "subtitles updated in {} -> {}",
                    duration(*elapsed),
                    rel(output)
                )
            }
            Outcome::Failed(e) => format!("FAILED: {e}"),
        };
        match outcome {
            Outcome::Failed(_) => failed += 1,
            _ => done += 1,
        }
        println!("{prefix}{}: {profile} {line}", rel(file));
    }
    (done, failed)
}

/// Remove the outputs of videos at or under `path` that are gone, printing each. Returns
/// how many outputs (one per video and profile) were removed, or `None` if refused or failed.
fn prune_path(config: &Config, path: &Path, dry_run: bool, force: bool) -> Option<usize> {
    let rel = |p: &Path| {
        p.strip_prefix(&config.library)
            .unwrap_or(p)
            .display()
            .to_string()
    };
    let orphans = match prune::check(config, path, force) {
        Ok(o) => o,
        Err(e) => {
            println!("{e}");
            return None;
        }
    };
    let mut ok = true;
    for o in &orphans {
        let files: Vec<String> = o.files.iter().map(|f| rel(f)).collect();
        let what = if files.is_empty() {
            "its record".to_owned()
        } else {
            files.join(", ")
        };
        if dry_run {
            println!(
                "{} is gone: would remove {what} ({})",
                rel(&o.source),
                o.profile
            );
            continue;
        }
        match prune::remove(config, o) {
            Ok(()) => println!("{} is gone: removed {what} ({})", rel(&o.source), o.profile),
            Err(e) => {
                println!("{}: {} {e}", rel(&o.source), o.profile);
                ok = false;
            }
        }
    }
    ok.then_some(orphans.len())
}

/// Add conversions from makeplay's journal (stdin) to the history. The video's length
/// comes from the output, the kind of work from analysing the video as it is now.
fn import_history(config: &Config) -> ExitCode {
    use makeplay::history::{self, Entry, HERE, Kind};
    use std::io::BufRead;
    // New entries are appended, like the service does, never by rewriting the file: a
    // conversion finishing meanwhile keeps its line. (The history is sorted when read.)
    let mut entries = history::load(&config.history);
    let before = entries.len();
    let (mut known, mut gone) = (0, 0);
    let mut kinds: std::collections::HashMap<(String, String), Option<Kind>> = Default::default();
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        let Some(l) = history::parse_journal_line(&line) else {
            continue;
        };
        let worker = l.worker.clone().unwrap_or_else(|| HERE.into());
        let task = l.task;
        let already = entries.iter().any(|e| {
            e.video == l.video && e.profile == l.profile && e.finished.abs_diff(l.finished) <= 5
        });
        if already {
            known += 1;
            continue;
        }
        // the length from the output, or the video if the output is gone (redone, pruned)
        let length = |p: &Path| canplay::Probe::run(p).ok().and_then(|p| p.format.duration);
        let Some(duration) =
            length(Path::new(&l.output)).or_else(|| length(&config.library.join(&l.video)))
        else {
            gone += 1;
            continue;
        };
        let kind = if task == history::Task::Subtitles {
            None
        } else {
            *kinds
                .entry((l.video.clone(), l.profile.clone()))
                .or_insert_with(|| {
                    let v =
                        makeplay::analyze::analyze(config, &config.library.join(&l.video)).ok()?;
                    let a = v.profiles.iter().find(|a| a.profile.name == l.profile)?;
                    match &a.decision {
                        Ok(makeplay_plan::Decision::Convert(plan)) => Kind::of(&v, plan),
                        _ => None,
                    }
                })
        };
        entries.push(Entry {
            finished: l.finished,
            video: l.video,
            profile: l.profile,
            worker,
            duration,
            secs: l.secs,
            kind,
            task,
        });
    }
    let added = entries.len() - before;
    for e in &entries[before..] {
        if let Err(err) = history::append(&config.history, e) {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    }
    println!(
        "added {added} entries to {} ({known} already there, {gone} skipped: output and video gone)",
        config.history.display()
    );
    ExitCode::SUCCESS
}

fn worker(server: String, token_file: &Path, name: Option<String>) -> ExitCode {
    let token = match read_token(token_file) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let name = name
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map(|n| n.trim().to_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "worker".into());
    match makeplay::worker::run(WorkerOptions {
        server,
        token,
        name,
        switch: true,
    }) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn plan(config: &Config, commands: bool, files: Vec<PathBuf>) -> ExitCode {
    let Ok(files) = videos(config, files) else {
        return ExitCode::FAILURE;
    };
    let (mut link, mut convert, mut failed) = (0, 0, 0);
    for file in &files {
        match analyze(config, file) {
            Ok(v) => {
                print!("{}", report::describe(&v, &config.library, commands));
                for a in &v.profiles {
                    match a.decision {
                        Ok(Decision::Link) => link += 1,
                        Ok(Decision::Convert(_)) => convert += 1,
                        Err(_) => failed += 1,
                    }
                }
            }
            Err(e) => {
                println!("{}\n  can't probe: {e}", file.display());
                failed += 1;
            }
        }
    }
    println!(
        "\n{} videos: {link} to link, {convert} to convert, {failed} failed",
        files.len()
    );
    ExitCode::SUCCESS
}

fn adopt(config: &Config, relink: bool, files: Vec<PathBuf>) -> ExitCode {
    let Ok(files) = videos(config, files) else {
        return ExitCode::FAILURE;
    };
    let rel = |p: &Path| {
        p.strip_prefix(&config.library)
            .unwrap_or(p)
            .display()
            .to_string()
    };
    let (mut adopted, mut relinked, mut recorded, mut missing, mut failed) = (0, 0, 0, 0, 0);
    for file in &files {
        match adopt_video(config, file, relink) {
            Err(e) => {
                println!("{}: {e}", rel(file));
                failed += 1;
            }
            Ok(results) => {
                for (profile, result) in results {
                    match result {
                        Adopted::Adopted(output) => {
                            println!("{}: {profile} adopted {}", rel(file), rel(&output));
                            adopted += 1;
                        }
                        Adopted::Relinked { output, replaced } => {
                            let what: Vec<_> = replaced.iter().map(|p| rel(p)).collect();
                            println!(
                                "{}: {profile} replaced {} with a link -> {}",
                                rel(file),
                                what.join(", "),
                                rel(&output)
                            );
                            relinked += 1;
                        }
                        Adopted::AlreadyRecorded => recorded += 1,
                        Adopted::NoOutput => missing += 1,
                    }
                }
            }
        }
    }
    println!(
        "\n{} videos: {adopted} outputs adopted, {relinked} replaced with links, \
         {recorded} already recorded, {missing} without an output (handled on the next run), \
         {failed} failed",
        files.len()
    );
    if failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
