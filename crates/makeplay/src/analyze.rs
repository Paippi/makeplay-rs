//! Probe a video once and decide what each profile needs.

use crate::config::{Config, Profile};
use crate::library;
use canplay::{
    CheckOptions, Probe, Report, Selection, Sidecar, SubtitleSource, check, find_sidecars, select,
};
use makeplay_plan::{Decision, PlanError, plan};
use std::path::{Path, PathBuf};

/// What one profile needs for one video.
#[derive(Debug)]
pub struct Analysis<'a> {
    pub profile: &'a Profile,
    pub selection: Selection,
    pub report: Report,
    pub decision: Result<Decision, PlanError>,
    /// Where the result goes.
    pub output: PathBuf,
}

/// A probed video and the decisions for every profile.
#[derive(Debug)]
pub struct VideoAnalysis<'a> {
    pub video: PathBuf,
    pub probe: Probe,
    pub sidecars: Vec<Sidecar>,
    pub profiles: Vec<Analysis<'a>>,
}

pub fn analyze<'a>(config: &'a Config, video: &Path) -> Result<VideoAnalysis<'a>, canplay::Error> {
    let probe = Probe::run(video)?;
    let name = video
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let siblings = library::siblings(video);
    let sidecars = find_sidecars(name, siblings.iter().map(String::as_str));

    let profiles = config
        .profiles
        .iter()
        .map(|profile| {
            let selection = select(&probe, &sidecars, &profile.select);
            let options = check_options(profile, &selection);
            let report = check(&probe, &selection, &profile.device, &options);
            let decision = plan(
                &probe,
                &selection,
                &report,
                &profile.device,
                &profile.settings,
            );
            let extension = match &decision {
                Ok(Decision::Convert(p)) => p.container.extension(),
                _ => video.extension().and_then(|e| e.to_str()).unwrap_or("mkv"),
            };
            let output =
                library::output_path(&config.library, &profile.output_dir, video, extension);
            Analysis {
                profile,
                selection,
                report,
                decision,
                output,
            }
        })
        .collect();

    Ok(VideoAnalysis {
        video: video.to_path_buf(),
        probe,
        sidecars,
        profiles,
    })
}

/// The profile's check options, with burning switched on for styled subtitles when the
/// profile asks for that.
fn check_options(profile: &Profile, selection: &Selection) -> CheckOptions {
    let styled = selection.subtitle.as_ref().is_some_and(|s| {
        let format = match &s.source {
            SubtitleSource::Embedded { codec, .. } => codec.as_deref().unwrap_or_default(),
            SubtitleSource::External { format, .. } => format.as_str(),
        };
        matches!(format, "ass" | "ssa")
    });
    let mut options = profile.check.clone();
    options.burn_subtitles |= profile.burn_styled && styled;
    options
}
