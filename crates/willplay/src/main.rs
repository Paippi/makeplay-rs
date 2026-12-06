use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::process::ExitCode;
use willplay::analyze::analyze;
use willplay::config::Config;
use willplay::run::{Outcome, RunOptions, run_video};
use willplay::{library, report};
use willplay_plan::Decision;

/// Keep a video library playable on your devices: link what plays, convert what doesn't.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Configuration file.
    #[arg(short, long, env = "WILLPLAY_CONFIG", default_value = "willplay.toml")]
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
        } => run(&config, RunOptions { retry_failed }, files),
    }
}

/// The given files, or every video in the library.
fn videos(config: &Config, files: Vec<PathBuf>) -> Result<Vec<PathBuf>, ExitCode> {
    if !files.is_empty() {
        return Ok(files);
    }
    let exclude: Vec<_> = config
        .profiles
        .iter()
        .map(|p| p.output_dir.clone())
        .collect();
    library::scan(&config.library, &exclude).map_err(|e| {
        eprintln!("error: can't scan {}: {e}", config.library.display());
        ExitCode::FAILURE
    })
}

fn run(config: &Config, opts: RunOptions, files: Vec<PathBuf>) -> ExitCode {
    let files = match videos(config, files) {
        Ok(f) => f,
        Err(code) => return code,
    };
    let rel = |p: &std::path::Path| {
        p.strip_prefix(&config.library)
            .unwrap_or(p)
            .display()
            .to_string()
    };
    let (mut done, mut failed) = (0, 0);
    for (i, file) in files.iter().enumerate() {
        let results = run_video(config, file, opts, |a| {
            println!(
                "[{}/{}] {}: {} {} ...",
                i + 1,
                files.len(),
                rel(file),
                a.profile.name,
                a.report.verdict
            );
        });
        match results {
            Err(e) => {
                println!("[{}/{}] {}: {e}", i + 1, files.len(), rel(file));
                failed += 1;
            }
            Ok(outcomes) => {
                for (profile, outcome) in outcomes {
                    let line = match &outcome {
                        Outcome::UpToDate => continue,
                        Outcome::FailedBefore(_) => {
                            failed += 1;
                            continue;
                        }
                        Outcome::Linked(o) => format!("linked -> {}", rel(o)),
                        Outcome::Converted { output, elapsed } => {
                            format!("converted in {} -> {}", duration(*elapsed), rel(output))
                        }
                        Outcome::Failed(e) => format!("FAILED: {e}"),
                    };
                    match outcome {
                        Outcome::Failed(_) => failed += 1,
                        _ => done += 1,
                    }
                    println!(
                        "[{}/{}] {}: {profile} {line}",
                        i + 1,
                        files.len(),
                        rel(file)
                    );
                }
            }
        }
    }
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

fn duration(d: std::time::Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m {}s", s / 60, s % 60),
        _ => format!("{}h {}m", s / 3600, s / 60 % 60),
    }
}

fn plan(config: &Config, commands: bool, files: Vec<PathBuf>) -> ExitCode {
    let files = if files.is_empty() {
        let exclude: Vec<_> = config
            .profiles
            .iter()
            .map(|p| p.output_dir.clone())
            .collect();
        match library::scan(&config.library, &exclude) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("error: can't scan {}: {e}", config.library.display());
                return ExitCode::FAILURE;
            }
        }
    } else {
        files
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
