//! Human-readable descriptions of decisions, for `makeplay plan`.

use crate::analyze::{Analysis, VideoAnalysis};
use canplay::check::SubtitleAction;
use canplay::{Probe, SubtitleSource};
use makeplay_plan::args::{Prepared, ffmpeg_args};
use makeplay_plan::{AudioPlan, Burn, Decision, Plan, SubtitleRef, VideoPlan};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// Describe a video's decisions, with paths shown relative to `library`.
pub fn describe(v: &VideoAnalysis, library: &Path, commands: bool) -> String {
    let rel = |p: &Path| p.strip_prefix(library).unwrap_or(p).display().to_string();
    let mut s = String::new();
    writeln!(s, "{}", rel(&v.video)).unwrap();
    for a in &v.profiles {
        describe_profile(&mut s, v, a, &rel, commands);
    }
    s
}

fn describe_profile(
    s: &mut String,
    v: &VideoAnalysis,
    a: &Analysis,
    rel: &dyn Fn(&Path) -> String,
    commands: bool,
) {
    let head = format!("  {} ({})", a.profile.name, a.profile.device_label);
    let plan = match &a.decision {
        Err(e) => return writeln!(s, "{head}: can't convert: {e}").unwrap(),
        Ok(Decision::Link) => {
            let subtitles = match a.selection.subtitle.as_ref().map(|p| &p.source) {
                Some(SubtitleSource::External { file_name, .. })
                    if a.report.subtitle == SubtitleAction::Sidecar =>
                {
                    format!(", with {file_name} next to it")
                }
                _ => String::new(),
            };
            return writeln!(
                s,
                "{head}: plays as it is -> link {}{subtitles}",
                rel(&a.output)
            )
            .unwrap();
        }
        Ok(Decision::Convert(p)) => p,
    };
    writeln!(s, "{head}: {} -> {}", a.report.verdict, rel(&a.output)).unwrap();
    writeln!(s, "    video     {}", video(plan, &v.probe)).unwrap();
    if let Some(audio) = audio(plan, &v.probe) {
        writeln!(s, "    audio     {audio}").unwrap();
    }
    if let Some(subs) = subtitles(plan) {
        writeln!(s, "    subtitles {subs}").unwrap();
    }
    for issue in &a.report.issues {
        writeln!(s, "    why       {}", issue.problem).unwrap();
    }
    for note in &a.report.notes {
        writeln!(s, "    note      {note}").unwrap();
    }
    if commands {
        let prepared = placeholder_prepared(plan, &v.video);
        match ffmpeg_args(plan, &v.video, &prepared, &a.output) {
            Ok(args) => writeln!(s, "    ffmpeg    {}", shell_words(args)).unwrap(),
            Err(e) => writeln!(s, "    ffmpeg    (can't build: {e})").unwrap(),
        }
    }
}

fn video(plan: &Plan, probe: &Probe) -> String {
    match &plan.video {
        VideoPlan::Copy { index } => format!("copy #{index} ({})", codec(probe, *index)),
        VideoPlan::Encode(e) => {
            let mut d = format!(
                "encode #{} ({}) as H.264 {}x{}",
                e.index,
                codec(probe, e.index),
                e.width,
                e.height
            );
            if let Some(fps) = e.fps {
                write!(d, " at {:.3} fps", fps.as_f64()).unwrap();
            }
            write!(d, ", crf {} {}", e.crf, e.preset).unwrap();
            if let Some(l) = e.level {
                write!(d, ", level {l}").unwrap();
            }
            write!(d, ", {} refs", e.refs).unwrap();
            if let Some(m) = e.maxrate {
                write!(d, ", max {:.1} Mbps", m as f64 / 1e6).unwrap();
            }
            match &e.burn {
                Some(Burn::Text {
                    source: SubtitleRef::Embedded { index },
                }) => write!(d, ", burn subtitles #{index}").unwrap(),
                Some(Burn::Text {
                    source: SubtitleRef::External { file_name },
                }) => write!(d, ", burn {file_name}").unwrap(),
                Some(Burn::Image { index }) => {
                    write!(d, ", burn subtitles #{index} (bitmap)").unwrap()
                }
                None => {}
            }
            d
        }
    }
}

fn audio(plan: &Plan, probe: &Probe) -> Option<String> {
    let lang = |i: u32| {
        probe
            .stream(i)
            .and_then(|s| s.language())
            .unwrap_or("und")
            .to_owned()
    };
    Some(match plan.audio.as_ref()? {
        AudioPlan::Copy { index } => {
            format!("copy #{index} ({}, {})", codec(probe, *index), lang(*index))
        }
        AudioPlan::Encode {
            index,
            codec: c,
            channels,
            bitrate,
        } => format!(
            "encode #{index} ({}, {}) as {c} {channels} ch {} kbps",
            codec(probe, *index),
            lang(*index),
            bitrate / 1000
        ),
    })
}

fn subtitles(plan: &Plan) -> Option<String> {
    let s = plan.subtitle.as_ref()?;
    let source = match &s.source {
        SubtitleRef::Embedded { index } => format!("#{index}"),
        SubtitleRef::External { file_name } => file_name.clone(),
    };
    let how = s
        .convert_to
        .map_or("copy".to_owned(), |c| format!("convert to {c}"));
    Some(format!(
        "soft {source} ({}), {how}, default",
        s.language.as_deref().unwrap_or("und")
    ))
}

fn codec(probe: &Probe, index: u32) -> String {
    probe
        .stream(index)
        .and_then(|s| s.codec_name.clone())
        .unwrap_or_else(|| "?".into())
}

/// Paths a real run would prepare, so dry-run commands are complete.
fn placeholder_prepared(plan: &Plan, video: &Path) -> Prepared {
    let dir = video.parent().unwrap_or(Path::new("."));
    let burn =
        matches!(&plan.video, VideoPlan::Encode(e) if matches!(e.burn, Some(Burn::Text { .. })));
    let sidecar = match &plan.subtitle {
        Some(s) => match &s.source {
            SubtitleRef::External { file_name } => Some(dir.join(file_name)),
            _ => None,
        },
        None => None,
    };
    Prepared {
        burn_file: burn.then(|| PathBuf::from("/tmp/makeplay/subtitles.ass")),
        fonts_dir: burn.then(|| PathBuf::from("/tmp/makeplay/fonts")),
        sidecar,
    }
}

/// Quote arguments for display in a shell.
fn shell_words(args: Vec<std::ffi::OsString>) -> String {
    std::iter::once("ffmpeg".to_owned())
        .chain(args.into_iter().map(|a| {
            let a = a.to_string_lossy().into_owned();
            if !a.is_empty()
                && a.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_./:=+,@%".contains(c))
            {
                a
            } else {
                format!("'{}'", a.replace('\'', r"'\''"))
            }
        }))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `42s`, `3m 5s` or `2h 10m`.
pub fn duration(d: std::time::Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m {}s", s / 60, s % 60),
        _ => format!("{}h {}m", s / 3600, s / 60 % 60),
    }
}
