//! Putting a sidecar subtitle into the original video (opt-in, `embed_into_original`).
//!
//! When the only thing keeping a video from being linked is an external subtitle file,
//! the video can take the subtitle in instead, so the output stays a link. The original
//! is never written in place:
//!
//! 1. the original plus the subtitle is remuxed into a hidden file in the same folder
//!    (all streams copied, the new subtitle track flagged default),
//! 2. the result is checked: every original stream plus one, and the same duration,
//! 3. it replaces the original with a rename, which is atomic on the same file system,
//! 4. only then is the sidecar deleted.
//!
//! Any failure leaves the original and the sidecar untouched.

use crate::analyze::{Analysis, VideoAnalysis};
use canplay::SubtitleSource;
use canplay::check::{Problem, SubtitleAction, Verdict};
use canplay::profile::SubtitleCodec;
use canplay::{Probe, StreamKind};
use makeplay_plan::{SubtitlePlan, SubtitleRef};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Containers the original can be in: (extensions, subtitle encoder for the new track).
fn container(video: &Path) -> Option<&'static str> {
    let ext = video.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "mkv" => Some("copy"),
        "mp4" | "m4v" | "mov" => Some("mov_text"),
        _ => None, // AVI, TS and others can't hold text subtitles
    }
}

/// The sidecar to embed, if this profile wants embedding and a sidecar is the only reason
/// the video isn't linked.
pub fn embeddable(v: &VideoAnalysis, a: &Analysis) -> Option<SubtitlePlan> {
    if !a.profile.embed_into_original {
        return None;
    }
    let pick = a.selection.subtitle.as_ref()?;
    let SubtitleSource::External { file_name, format } = &pick.source else {
        return None;
    };
    // The subtitle file must be the only reason the video isn't used as it is: either it
    // would be muxed in (remux), or the player would load it from next to the video.
    let only_subtitle = match a.report.verdict {
        Verdict::Compatible => a.report.subtitle == SubtitleAction::Sidecar,
        Verdict::Remux => a
            .report
            .issues
            .iter()
            .all(|i| matches!(i.problem, Problem::SubtitleExternal { .. })),
        Verdict::Transcode => false,
    };
    if !only_subtitle {
        return None;
    }
    // After embedding, the device must show the track as it ends up in the original.
    let shown_as = match container(&v.video)? {
        "mov_text" => SubtitleCodec::MovText,
        _ => SubtitleCodec::from_ffprobe(format)?,
    };
    if !a.profile.device.supports_soft_subtitle(shown_as) {
        return None;
    }
    Some(SubtitlePlan {
        source: SubtitleRef::External {
            file_name: file_name.clone(),
        },
        convert_to: None,
        language: pick.language.clone(),
    })
}

/// Embed `sub` (an external sidecar) into the original video, then delete the sidecar.
pub fn embed(v: &VideoAnalysis, sub: &SubtitlePlan) -> Result<(), String> {
    let SubtitleRef::External { file_name } = &sub.source else {
        return Err("not a sidecar".into());
    };
    let video = &v.video;
    let dir = video.parent().unwrap_or(Path::new("."));
    let sidecar = dir.join(file_name);
    let encoder = container(video).ok_or("the original's container can't hold subtitles")?;
    let temp = temp_path(video);

    let existing_subs: Vec<_> = v.probe.streams_of(StreamKind::Subtitle).collect();
    let new_sub = existing_subs.len();
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-nostdin", "-y", "-v", "error", "-i"])
        .arg(video)
        .arg("-i")
        .arg(&sidecar)
        .args(["-map", "0", "-map", "1:0", "-c", "copy"])
        .arg(format!("-c:s:{new_sub}"))
        .arg(encoder);
    // The new track becomes the default; others keep their other flags (forced, SDH...).
    for (i, s) in existing_subs.iter().enumerate() {
        if s.disposition.default {
            cmd.arg(format!("-disposition:s:{i}")).arg("-default");
        }
    }
    cmd.arg(format!("-disposition:s:{new_sub}")).arg("default");
    if let Some(lang) = &sub.language {
        cmd.arg(format!("-metadata:s:s:{new_sub}"))
            .arg(format!("language={lang}"));
    }
    if encoder == "mov_text" {
        cmd.args(["-movflags", "+faststart"]);
    }
    cmd.arg(&temp).stdin(Stdio::null());

    let result = cmd
        .output()
        .map_err(|e| format!("can't run ffmpeg: {e}"))
        .and_then(|out| {
            if out.status.success() {
                Ok(())
            } else {
                Err(format!(
                    "ffmpeg failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ))
            }
        });
    let result = result.and_then(|()| verify(&v.probe, &temp));
    if let Err(e) = result {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("can't embed {file_name}: {e}"));
    }

    // Keep the original's permissions, then swap.
    if let Ok(m) = std::fs::metadata(video) {
        let _ = std::fs::set_permissions(&temp, m.permissions());
    }
    if let Err(e) = std::fs::rename(&temp, video) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("can't replace {}: {e}", video.display()));
    }
    std::fs::remove_file(&sidecar)
        .map_err(|e| format!("embedded, but can't delete {}: {e}", sidecar.display()))
}

/// The new file must have every original stream plus the subtitle, and the same duration.
fn verify(original: &Probe, new: &Path) -> Result<(), String> {
    let probe = Probe::run(new).map_err(|e| format!("result can't be read: {e}"))?;
    if probe.streams.len() != original.streams.len() + 1 {
        return Err(format!(
            "result has {} streams, expected {}",
            probe.streams.len(),
            original.streams.len() + 1
        ));
    }
    if let (Some(a), Some(b)) = (original.format.duration, probe.format.duration)
        && (a - b).abs() > 1.0
    {
        return Err(format!("result is {b:.1} s long, the original {a:.1} s"));
    }
    Ok(())
}

/// `dir/.name.makeplay-embed.ext`: hidden (ignored by scans and players), same folder (so
/// the final rename is atomic), and the same extension (so FFmpeg picks the container).
fn temp_path(video: &Path) -> PathBuf {
    let name = video
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = video
        .extension()
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_default();
    video.with_file_name(format!(".{name}.makeplay-embed.{ext}"))
}
