use clap::{Parser, Subcommand};
use makeplay::analyze::analyze;
use makeplay::config::Config;
use makeplay::run::{Adopted, Outcome, RunOptions, adopt_video, run_video};
use makeplay::watch::{WatchOptions, remove_partials, watch};
use makeplay::{library, report};
use makeplay_plan::Decision;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

/// Keep a video library playable on your devices: link what plays, convert what doesn't.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Configuration file.
    #[arg(short, long, env = "MAKEPLAY_CONFIG", default_value = "makeplay.toml")]
    config: PathBuf,
    #[command(subcommand)]
    command: Command,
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
    /// Process the library, then keep watching it and process new and changed videos.
    Watch {
        /// Seconds a changed file must stay unchanged before it's processed.
        #[arg(long, default_value_t = 10)]
        settle: u64,
        /// Minutes between full rescans of the library (catches anything missed).
        #[arg(long, default_value_t = 60)]
        rescan: u64,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let config = match Config::load(&cli.config) {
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
            let (done, failed) = process(&config, RunOptions { retry_failed }, &files);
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
        Command::Watch { settle, rescan } => {
            let removed = remove_partials(&config);
            if removed > 0 {
                println!("removed {removed} partial files from an interrupted run");
            }
            println!("watching {}", config.library.display());
            let opts = WatchOptions {
                settle: Duration::from_secs(settle),
                rescan: Duration::from_secs(rescan * 60),
            };
            let result = watch(&config, opts, |files| {
                process(&config, RunOptions::default(), files);
            });
            match result {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

/// The given files, or every video in the library.
fn videos(config: &Config, files: Vec<PathBuf>) -> Result<Vec<PathBuf>, ()> {
    if !files.is_empty() {
        return Ok(files);
    }
    let exclude: Vec<_> = config
        .profiles
        .iter()
        .map(|p| p.output_dir.clone())
        .collect();
    library::scan(&config.library, &exclude)
        .map_err(|e| eprintln!("error: can't scan {}: {e}", config.library.display()))
}

/// Bring `files` up to date, printing what happens (nothing for videos already up to
/// date). Returns how many profile outputs were made and how many failed.
fn process(config: &Config, opts: RunOptions, files: &[PathBuf]) -> (usize, usize) {
    let rel = |p: &Path| {
        p.strip_prefix(&config.library)
            .unwrap_or(p)
            .display()
            .to_string()
    };
    let (mut done, mut failed) = (0, 0);
    for (i, file) in files.iter().enumerate() {
        let prefix = if files.len() > 1 {
            format!("[{}/{}] ", i + 1, files.len())
        } else {
            String::new()
        };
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
                failed += 1;
                continue;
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
                Outcome::Converted { output, elapsed } => {
                    format!("converted in {} -> {}", duration(*elapsed), rel(output))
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
    }
    (done, failed)
}

fn duration(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m {}s", s / 60, s % 60),
        _ => format!("{}h {}m", s / 3600, s / 60 % 60),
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
