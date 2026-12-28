//! FFmpeg command lines for plans.

use crate::{AudioPlan, Burn, OutputContainer, Plan, SubtitleRef, VideoEncode, VideoPlan};
use canplay::profile::AudioCodec;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Files prepared by the caller before running FFmpeg.
#[derive(Debug, Clone, Default)]
pub struct Prepared {
    /// For [`Burn::Text`]: the subtitle file to render (an extracted embedded track, or the
    /// sidecar). Its path ends up inside a filter graph, so it must not contain `:`, `'`,
    /// `\`, `,`, `;`, `[` or `]`; a file in a temporary directory is the usual choice.
    pub burn_file: Option<PathBuf>,
    /// Fonts attached to the source, for styled ASS subtitles. Same path rules.
    pub fonts_dir: Option<PathBuf>,
    /// For a soft [`SubtitleRef::External`]: the sidecar's full path.
    pub sidecar: Option<PathBuf>,
}

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum ArgsError {
    #[error("{0} must be prepared before running FFmpeg")]
    Missing(&'static str),
    #[error("path {0:?} can't be used in an FFmpeg filter graph")]
    UnsafePath(PathBuf),
}

/// The FFmpeg arguments (without the program name) to turn `source` into `output`.
pub fn ffmpeg_args(
    plan: &Plan,
    source: &Path,
    prepared: &Prepared,
    output: &Path,
) -> Result<Vec<OsString>, ArgsError> {
    let mut a = Args::default();
    a.push(["-hide_banner", "-nostdin", "-y", "-loglevel", "warning"]);
    a.push(["-i"]).path(source);

    let external_soft =
        matches!(&plan.subtitle, Some(s) if matches!(s.source, SubtitleRef::External { .. }));
    if external_soft {
        a.push(["-i"]).path(
            prepared
                .sidecar
                .as_deref()
                .ok_or(ArgsError::Missing("the sidecar path"))?,
        );
    }

    match &plan.video {
        VideoPlan::Copy { index } => {
            a.push(["-map"])
                .fmt(format!("0:{index}"))
                .push(["-c:v", "copy"]);
        }
        VideoPlan::Encode(v) => {
            a.push(["-filter_complex"])
                .fmt(filter_graph(v, prepared)?)
                .push(["-map", "[vout]"]);
            encoder_args(&mut a, v);
        }
    }

    match &plan.audio {
        None => {}
        Some(AudioPlan::Copy { index }) => {
            a.push(["-map"])
                .fmt(format!("0:{index}"))
                .push(["-c:a", "copy"]);
        }
        Some(AudioPlan::Encode {
            index,
            codec,
            channels,
            bitrate,
        }) => {
            let encoder = match codec {
                AudioCodec::Ac3 => "ac3",
                AudioCodec::Mp3 => "libmp3lame",
                _ => "aac",
            };
            a.push(["-map"])
                .fmt(format!("0:{index}"))
                .push(["-c:a", encoder]);
            a.push(["-ac"])
                .fmt(channels.to_string())
                .push(["-b:a"])
                .fmt(bitrate.to_string());
        }
    }
    if plan.audio.is_some() {
        a.push(["-disposition:a:0", "default"]);
    }

    if let Some(s) = &plan.subtitle {
        match &s.source {
            SubtitleRef::Embedded { index } => a.push(["-map"]).fmt(format!("0:{index}")),
            SubtitleRef::External { .. } => a.push(["-map", "1:0"]),
        };
        a.push([
            "-c:s",
            s.convert_to.unwrap_or("copy"),
            "-disposition:s:0",
            "default",
        ]);
        if let Some(lang) = &s.language {
            a.push(["-metadata:s:s:0"]).fmt(format!("language={lang}"));
        }
        if keeps_attachments(plan) {
            // fonts that styled (ASS) subtitles refer to
            a.push(["-map", "0:t?", "-c:t", "copy"]);
        }
    } else {
        a.push(["-sn"]);
    }

    a.push(["-dn", "-max_muxing_queue_size", "1024"]);
    if plan.container == OutputContainer::Mp4 {
        a.push(["-movflags", "+faststart"]);
    }
    a.push([
        "-f",
        if plan.container == OutputContainer::Mp4 {
            "mp4"
        } else {
            "matroska"
        },
    ]);
    a.path(output);
    Ok(a.0)
}

/// The FFmpeg arguments to replace the subtitle track of `previous`, an output made from
/// a plan with the same [`Plan::key_without_subtitles`], with `plan`'s subtitle track (or
/// none). Video and audio are copied from `previous`, so this takes seconds where the
/// original conversion may have taken hours. An embedded subtitle comes from `source`.
pub fn subtitle_update_args(
    plan: &Plan,
    previous: &Path,
    source: &Path,
    prepared: &Prepared,
    output: &Path,
) -> Result<Vec<OsString>, ArgsError> {
    let mut a = Args::default();
    a.push(["-hide_banner", "-nostdin", "-y", "-loglevel", "warning"]);
    a.push(["-i"]).path(previous);
    let sub_map = match plan.subtitle.as_ref().map(|s| &s.source) {
        None => None,
        Some(SubtitleRef::Embedded { index }) => {
            a.push(["-i"]).path(source);
            Some(format!("1:{index}"))
        }
        Some(SubtitleRef::External { .. }) => {
            a.push(["-i"]).path(
                prepared
                    .sidecar
                    .as_deref()
                    .ok_or(ArgsError::Missing("the sidecar path"))?,
            );
            Some("1:0".to_owned())
        }
    };
    a.push(["-map", "0:v:0", "-c:v", "copy"]);
    if plan.audio.is_some() {
        a.push([
            "-map",
            "0:a:0",
            "-c:a",
            "copy",
            "-disposition:a:0",
            "default",
        ]);
    }
    match (&plan.subtitle, sub_map) {
        (Some(s), Some(map)) => {
            a.push(["-map"]).fmt(map);
            a.push([
                "-c:s",
                s.convert_to.unwrap_or("copy"),
                "-disposition:s:0",
                "default",
            ]);
            if let Some(lang) = &s.language {
                a.push(["-metadata:s:s:0"]).fmt(format!("language={lang}"));
            }
            if keeps_attachments(plan) {
                a.push(["-map", "1:t?", "-c:t", "copy"]);
            }
        }
        _ => {
            a.push(["-sn"]);
        }
    }
    a.push(["-dn", "-max_muxing_queue_size", "1024"]);
    if plan.container == OutputContainer::Mp4 {
        a.push(["-movflags", "+faststart"]);
    }
    a.push([
        "-f",
        if plan.container == OutputContainer::Mp4 {
            "mp4"
        } else {
            "matroska"
        },
    ]);
    a.path(output);
    Ok(a.0)
}

/// `[0:v]` -> optional fps -> optional burn-in -> optional scale -> 8-bit 4:2:0 -> `[vout]`
fn filter_graph(v: &VideoEncode, prepared: &Prepared) -> Result<String, ArgsError> {
    let mut chain = Vec::new();
    if let Some(fps) = v.fps {
        chain.push(format!("fps={}/{}", fps.num, fps.den));
    }
    let mut input = format!("[0:{}]", v.index);
    match &v.burn {
        None => {}
        Some(Burn::Image { index }) => {
            // overlay takes two inputs, so it has to come first
            let rest = std::mem::take(&mut chain);
            input = format!("[0:{}][0:{index}]", v.index);
            chain.push("overlay".into());
            chain.extend(rest);
        }
        Some(Burn::Text { .. }) => {
            let file = prepared
                .burn_file
                .as_deref()
                .ok_or(ArgsError::Missing("the subtitle file to burn"))?;
            let mut f = format!("subtitles=filename={}", filter_path(file)?);
            if let Some(fonts) = &prepared.fonts_dir {
                f.push_str(&format!(":fontsdir={}", filter_path(fonts)?));
            }
            chain.push(f);
        }
    }
    if v.scale {
        chain.push(format!("scale={}:{}", v.width, v.height));
    }
    chain.push("format=yuv420p".into());
    Ok(format!("{input}{}[vout]", chain.join(",")))
}

fn encoder_args(a: &mut Args, v: &VideoEncode) {
    a.push(["-c:v", "libx264", "-preset"]).fmt(v.preset.clone());
    a.push(["-crf"])
        .fmt(v.crf.to_string())
        .push(["-profile:v", "high"]);
    if let Some(level) = v.level {
        a.push(["-level:v"]).fmt(level.to_string());
    }
    a.push(["-refs"]).fmt(v.refs.to_string());
    if let Some(m) = v.maxrate {
        a.push(["-maxrate"]).fmt(m.to_string());
    }
    if let Some(b) = v.bufsize {
        a.push(["-bufsize"]).fmt(b.to_string());
    }
}

fn filter_path(p: &Path) -> Result<String, ArgsError> {
    let s = p.to_str().ok_or_else(|| ArgsError::UnsafePath(p.into()))?;
    if s.chars()
        .any(|c| matches!(c, ':' | '\'' | '\\' | ',' | ';' | '[' | ']'))
    {
        return Err(ArgsError::UnsafePath(p.into()));
    }
    Ok(s.to_owned())
}

#[derive(Default)]
struct Args(Vec<OsString>);

impl Args {
    fn push<const N: usize>(&mut self, items: [&str; N]) -> &mut Self {
        self.0.extend(items.into_iter().map(OsString::from));
        self
    }
    fn fmt(&mut self, s: String) -> &mut Self {
        self.0.push(s.into());
        self
    }
    fn path(&mut self, p: &Path) -> &mut Self {
        self.0.push(p.as_os_str().to_owned());
        self
    }
}

/// Whether to copy the source's attachments: an embedded subtitle copied as it is into
/// Matroska may be styled ASS, whose fonts are stored as attachments.
fn keeps_attachments(plan: &Plan) -> bool {
    plan.container == OutputContainer::Matroska
        && plan.subtitle.as_ref().is_some_and(|s| {
            s.convert_to.is_none() && matches!(s.source, SubtitleRef::Embedded { .. })
        })
}
