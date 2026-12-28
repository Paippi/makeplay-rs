//! # makeplay-plan
//!
//! Turn canplay's answer ("can this device play this file, and if not, why not?") into a
//! concrete plan: link the file as it is, or run FFmpeg with exactly these streams, codecs,
//! filters and limits. Planning is pure: it reads probe data and settings, never files, so
//! every decision is testable. [`args::ffmpeg_args`] turns a plan into a command line.
//!
//! ```no_run
//! # fn demo(probe: &canplay::Probe, selection: &canplay::Selection, device: &canplay::profile::DeviceProfile) {
//! use makeplay_plan::{Decision, Settings, plan};
//!
//! let report = canplay::check(probe, selection, device, &Default::default());
//! match plan(probe, selection, &report, device, &Settings::default()) {
//!     Ok(Decision::Link) => println!("plays as it is"),
//!     Ok(Decision::Convert(p)) => println!("convert to {:?}", p.container),
//!     Err(e) => println!("can't convert: {e}"),
//! }
//! # }
//! ```

pub mod args;
pub mod target;

use canplay::Rational;
use canplay::check::{Report, StreamAction, SubtitleAction, Verdict};
use canplay::probe::{Probe, Stream};
use canplay::profile::{AudioCodec, Container, DeviceProfile, Level, SubtitleCodec, VideoCodec};
use canplay::select::{Selection, SubtitleKind, SubtitleSource};

/// How to encode, when encoding is needed. Device limits come from the profile; these are
/// the owner's preferences.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// x264 constant rate factor: lower is better quality and bigger files.
    pub crf: u8,
    /// x264 preset: slower presets make smaller files at the same quality.
    pub preset: String,
    /// Audio bitrate per two channels, in bits per second (5.1 gets three times this).
    pub audio_bitrate: u64,
    /// Most audio channels to encode; more are downmixed.
    pub max_audio_channels: u32,
    /// Preferred output container; the device's first supported one if `None`.
    pub container: Option<OutputContainer>,
    /// What to keep when a video exceeds every device mode in some way.
    pub prefer: Prefer,
}

/// What to keep when the device can't play a video at both its resolution and frame rate.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Prefer {
    /// Keep the resolution, reduce the frame rate: 1080p60 becomes 1080p30.
    #[default]
    Resolution,
    /// Keep the frame rate, reduce the resolution: 1080p60 becomes 720p60 on a device
    /// with a 720p60 mode.
    FrameRate,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            crf: 19,
            preset: "slower".into(),
            audio_bitrate: 192_000,
            max_audio_channels: 6,
            container: None,
            prefer: Prefer::Resolution,
        }
    }
}

/// What to do with a file.
#[derive(Debug, Clone, PartialEq)]
#[allow(
    clippy::large_enum_variant,
    reason = "made once per file; boxing only complicates matching"
)]
pub enum Decision {
    /// The device plays the file as it is: link it.
    Link,
    /// Run FFmpeg.
    Convert(Plan),
}

/// Containers makeplay writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OutputContainer {
    Mp4,
    Matroska,
}

impl OutputContainer {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Matroska => "mkv",
        }
    }

    fn as_device(self) -> Container {
        match self {
            Self::Mp4 => Container::Mp4,
            Self::Matroska => Container::Matroska,
        }
    }
}

/// A complete conversion: one output file from one source (plus an external subtitle file).
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub container: OutputContainer,
    pub video: VideoPlan,
    pub audio: Option<AudioPlan>,
    /// A soft subtitle track to include.
    pub subtitle: Option<SubtitlePlan>,
}

impl Plan {
    /// Identifies everything about the plan except its soft subtitle track. Two plans with
    /// the same key produce the same video and audio, so when only the subtitles change, an
    /// existing output can be remuxed with [`args::subtitle_update_args`] instead of
    /// converted again. Built from the plan's debug form: stable for one version of
    /// makeplay; a new version may differ, which only costs a full conversion.
    pub fn key_without_subtitles(&self) -> String {
        format!(
            "{:?}",
            Plan {
                subtitle: None,
                ..self.clone()
            }
        )
    }

    /// Whether subtitles are burned into the picture (then they're part of the video).
    pub fn burns_subtitles(&self) -> bool {
        matches!(&self.video, VideoPlan::Encode(e) if e.burn.is_some())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum VideoPlan {
    Copy { index: u32 },
    Encode(VideoEncode),
}

#[derive(Debug, Clone, PartialEq)]
pub struct VideoEncode {
    pub index: u32,
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    /// Changed frame rate, if the source's is too high.
    pub fps: Option<Rational>,
    /// Whether the size changes.
    pub scale: bool,
    pub crf: u8,
    pub preset: String,
    pub level: Option<Level>,
    /// Reference frames, within the level's limit at the output size.
    pub refs: u32,
    /// Peak bitrate and buffer, in bits per second / bits.
    pub maxrate: Option<u64>,
    pub bufsize: Option<u64>,
    /// Subtitles to burn into the picture.
    pub burn: Option<Burn>,
}

/// Subtitles burned into the video.
#[derive(Debug, Clone, PartialEq)]
pub enum Burn {
    /// Text subtitles (SRT, ASS...), rendered with libass from a prepared file. For an
    /// embedded track, the file is extracted first; for a sidecar, it's the sidecar.
    Text { source: SubtitleRef },
    /// Bitmap subtitles (PGS, DVD) from the source, overlaid on the picture.
    Image { index: u32 },
}

#[derive(Debug, Clone, PartialEq)]
pub enum SubtitleRef {
    Embedded { index: u32 },
    External { file_name: String },
}

#[derive(Debug, Clone, PartialEq)]
pub enum AudioPlan {
    Copy {
        index: u32,
    },
    Encode {
        index: u32,
        codec: AudioCodec,
        channels: u32,
        bitrate: u64,
    },
}

/// A soft subtitle track, flagged default.
#[derive(Debug, Clone, PartialEq)]
pub struct SubtitlePlan {
    pub source: SubtitleRef,
    /// FFmpeg encoder to convert with (e.g. `mov_text` for MP4), or `None` to copy.
    pub convert_to: Option<&'static str>,
    pub language: Option<String>,
}

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum PlanError {
    #[error("the file has no usable video stream")]
    NoVideo,
    #[error("the device supports no codec makeplay can encode (only H.264 for now)")]
    NoVideoTarget,
    #[error("the device supports no audio codec makeplay can encode (AAC, AC-3 or MP3)")]
    NoAudioTarget,
    #[error("the device supports neither MP4 nor Matroska, the containers makeplay writes")]
    NoContainer,
}

/// Decide what to do with a file, given canplay's selection and report for `device`.
pub fn plan(
    probe: &Probe,
    selection: &Selection,
    report: &Report,
    device: &DeviceProfile,
    settings: &Settings,
) -> Result<Decision, PlanError> {
    if report.verdict == Verdict::Compatible {
        return Ok(Decision::Link);
    }
    let video_stream = selection
        .video
        .as_ref()
        .and_then(|v| probe.stream(v.index))
        .ok_or(PlanError::NoVideo)?;
    let audio_stream = selection.audio.as_ref().and_then(|a| probe.stream(a.index));

    // Subtitles decide the container, and may force burning if no container can hold them.
    let mut container = preferred_container(device, settings)?;
    let mut burn = report.subtitle == SubtitleAction::Burn;
    let mut soft = None;
    if let (Some(pick), SubtitleAction::Soft | SubtitleAction::AsIs | SubtitleAction::Sidecar) =
        (&selection.subtitle, report.subtitle)
    {
        let (source, format, kind) = match &pick.source {
            SubtitleSource::Embedded { index, codec, kind } => (
                SubtitleRef::Embedded { index: *index },
                codec.clone().unwrap_or_default(),
                *kind,
            ),
            SubtitleSource::External { file_name, format } => (
                SubtitleRef::External {
                    file_name: file_name.clone(),
                },
                format.clone(),
                SubtitleKind::Text,
            ),
        };
        let mkv_ok = device.supports_container(Container::Matroska);
        let mov_text_ok =
            kind == SubtitleKind::Text && device.supports_soft_subtitle(SubtitleCodec::MovText);
        // ASS/SSA carry positions, styles and drawn signs that mov_text can't hold, so
        // converting them is a last resort, used only when Matroska isn't an option.
        let styled = matches!(format.as_str(), "ass" | "ssa");
        let fits_mp4 = format == "mov_text" || (mov_text_ok && !styled);
        if container == OutputContainer::Mp4 && !fits_mp4 && mkv_ok {
            container = OutputContainer::Matroska;
        }
        let convert_to = match container {
            OutputContainer::Mp4 if format == "mov_text" => Some(None),
            OutputContainer::Mp4 if mov_text_ok => Some(Some("mov_text")),
            OutputContainer::Mp4 => None, // can't be soft in MP4: burn instead
            // Matroska holds everything except MP4's own format
            OutputContainer::Matroska if format == "mov_text" => Some(Some("srt")),
            OutputContainer::Matroska => Some(None),
        };
        match convert_to {
            Some(convert_to) => {
                soft = Some(SubtitlePlan {
                    source,
                    convert_to,
                    language: pick.language.clone(),
                })
            }
            None => burn = true,
        }
    }

    // Copied audio must fit the container too; otherwise switch to Matroska or re-encode.
    let mut audio_encode = report.audio == StreamAction::Transcode;
    if let Some(a) = audio_stream.filter(|_| !audio_encode) {
        let codec = a.codec_name.as_deref().and_then(AudioCodec::from_ffprobe);
        if container == OutputContainer::Mp4 && !codec.is_some_and(mp4_audio) {
            if device.supports_container(Container::Matroska)
                && soft
                    .as_ref()
                    .is_none_or(|s| s.convert_to != Some("mov_text"))
            {
                container = OutputContainer::Matroska;
            } else {
                audio_encode = true;
            }
        }
    }

    let video = if report.video == StreamAction::Transcode || burn {
        let burn = burn.then(|| burn_source(selection)).flatten();
        VideoPlan::Encode(encode_video(probe, video_stream, device, settings, burn)?)
    } else {
        VideoPlan::Copy {
            index: video_stream.index,
        }
    };

    let audio = match audio_stream {
        None => None,
        Some(a) if audio_encode => Some(encode_audio(a, device, settings)?),
        Some(a) => Some(AudioPlan::Copy { index: a.index }),
    };

    Ok(Decision::Convert(Plan {
        container,
        video,
        audio,
        subtitle: soft,
    }))
}

fn preferred_container(
    device: &DeviceProfile,
    settings: &Settings,
) -> Result<OutputContainer, PlanError> {
    settings
        .container
        .into_iter()
        .chain([OutputContainer::Mp4, OutputContainer::Matroska])
        .find(|c| device.supports_container(c.as_device()))
        .ok_or(PlanError::NoContainer)
}

/// Audio codecs the MP4 muxer writes in a widely playable way.
fn mp4_audio(c: AudioCodec) -> bool {
    matches!(
        c,
        AudioCodec::Aac
            | AudioCodec::Mp3
            | AudioCodec::Ac3
            | AudioCodec::Eac3
            | AudioCodec::Opus
            | AudioCodec::Flac
            | AudioCodec::Alac
    )
}

fn burn_source(selection: &Selection) -> Option<Burn> {
    Some(match &selection.subtitle.as_ref()?.source {
        SubtitleSource::Embedded {
            index,
            kind: SubtitleKind::Image,
            ..
        } => Burn::Image { index: *index },
        SubtitleSource::Embedded { index, .. } => Burn::Text {
            source: SubtitleRef::Embedded { index: *index },
        },
        SubtitleSource::External { file_name, .. } => Burn::Text {
            source: SubtitleRef::External {
                file_name: file_name.clone(),
            },
        },
    })
}

fn encode_video(
    probe: &Probe,
    s: &Stream,
    device: &DeviceProfile,
    settings: &Settings,
    burn: Option<Burn>,
) -> Result<VideoEncode, PlanError> {
    let support = device
        .video_support(VideoCodec::H264)
        .ok_or(PlanError::NoVideoTarget)?;
    let (src_w, src_h) = (s.width.unwrap_or(1920), s.height.unwrap_or(1080));
    let src_fps = s.frame_rate();
    let t = target::choose(src_w, src_h, src_fps, support, settings.prefer);

    let refs = target::preset_refs(&settings.preset);
    let refs = match support.max_level {
        Some(l) => refs.min(target::level_max_refs(l, t.width, t.height)),
        None => refs,
    };

    // Peak bitrate: the tightest of the level, the device and what the source justifies.
    let level_limits = support.max_level.map(target::level_max_bitrate);
    let device_cap = [support.max_bitrate, device.max_bitrate]
        .into_iter()
        .flatten()
        .map(|b| b.0)
        .min();
    let maxrate = [
        level_limits.map(|(br, _)| br),
        device_cap,
        source_cap(probe, s, &t),
    ]
    .into_iter()
    .flatten()
    .min();
    let bufsize = maxrate.map(|m| {
        let buf = m * 2;
        level_limits.map_or(buf, |(_, cpb)| buf.min(cpb))
    });

    Ok(VideoEncode {
        index: s.index,
        codec: VideoCodec::H264,
        width: t.width,
        height: t.height,
        fps: t.fps,
        scale: (t.width, t.height) != (src_w, src_h),
        crf: settings.crf,
        preset: settings.preset.clone(),
        level: support.max_level,
        refs,
        maxrate,
        bufsize,
        burn,
    })
}

/// A re-encode can't look better than its source, so cap the bitrate at what the source
/// used, adjusted for codec efficiency (HEVC, VP9 and AV1 need ~1.5x the bits in H.264) and
/// for any reduction in pixels per second. `None` if the source bitrate is unknown.
fn source_cap(probe: &Probe, s: &Stream, t: &target::VideoTarget) -> Option<u64> {
    let bitrate = s.bit_rate.or(probe.format.bit_rate)? as f64;
    let factor = match s.codec_name.as_deref() {
        Some("hevc" | "vp9" | "av1") => 1.5,
        Some("h264") => 1.1,
        _ => 1.0,
    };
    let src_px =
        f64::from(s.width?) * f64::from(s.height?) * s.frame_rate().map_or(1.0, Rational::as_f64);
    let out_px = f64::from(t.width)
        * f64::from(t.height)
        * t.fps.or(s.frame_rate()).map_or(1.0, Rational::as_f64);
    let ratio = (out_px / src_px).min(1.0);
    Some((bitrate * factor * ratio).max(1_000_000.0) as u64)
}

fn encode_audio(
    s: &Stream,
    device: &DeviceProfile,
    settings: &Settings,
) -> Result<AudioPlan, PlanError> {
    let (codec, codec_max) = [
        (AudioCodec::Aac, 8),
        (AudioCodec::Ac3, 6),
        (AudioCodec::Mp3, 2),
    ]
    .into_iter()
    .find(|(c, _)| device.audio_support(*c).is_some())
    .ok_or(PlanError::NoAudioTarget)?;
    let device_max = device
        .audio_support(codec)
        .and_then(|a| a.max_channels)
        .unwrap_or(u32::MAX);
    let channels = s
        .channels
        .unwrap_or(2)
        .min(device_max)
        .min(settings.max_audio_channels)
        .min(codec_max)
        .max(1);
    let bitrate = settings.audio_bitrate * u64::from(channels.div_ceil(2));
    Ok(AudioPlan::Encode {
        index: s.index,
        codec,
        channels,
        bitrate,
    })
}

#[cfg(test)]
mod tests;
