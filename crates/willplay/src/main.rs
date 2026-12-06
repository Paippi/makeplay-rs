use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::process::ExitCode;
use willplay::analyze::analyze;
use willplay::config::Config;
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
