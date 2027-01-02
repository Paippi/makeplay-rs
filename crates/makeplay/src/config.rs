//! The configuration file.
//!
//! ```toml
//! library = "~/Videos"         # ~ is your home folder
//!
//! [profiles.livingroom]
//! device = "raspberry-pi-3+kodi"      # catalog id, { file = "my-device.toml" } or an inline profile
//! output_dir = "rp3"             # relative to the library, or absolute
//!
//! [profiles.livingroom.audio]
//! language = "fi"                # omit to use the original-language track
//!
//! [profiles.livingroom.subtitles]
//! languages = ["en"]
//! variants = ["full", "sdh", "forced"]
//! burn = true                    # burn in even if the device could show them softly
//! burn_styled = true             # burn in only styled (ASS/SSA) subtitles; others stay soft
//!
//! [profiles.livingroom.encode]
//! crf = 19
//! preset = "slower"
//! audio_bitrate = "192k"         # per two channels
//! container = "mp4"              # or "mkv"
//! prefer = "resolution"          # or "frame_rate": what to keep when a video exceeds the device
//! ```

use canplay::profile::{Bitrate, DeviceProfile};
use canplay::{AudioPreference, CheckOptions, SelectOptions, SubtitleVariant};
use makeplay_plan::{OutputContainer, Prefer, Settings};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("can't read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{path}: {source}")]
    Parse {
        path: PathBuf,
        source: toml::de::Error,
    },
    #[error("profile {profile}: {message}")]
    Profile { profile: String, message: String },
    #[error("no profiles configured")]
    NoProfiles,
    #[error("{0} starts with ~, but HOME isn't set")]
    NoHome(PathBuf),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    library: PathBuf,
    #[serde(default)]
    profiles: BTreeMap<String, RawProfile>,
    coordinator: Option<RawCoordinator>,
    history: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCoordinator {
    listen: String,
    token_file: PathBuf,
    #[serde(default = "one")]
    local_jobs: usize,
    jobs_dir: Option<PathBuf>,
}

fn one() -> usize {
    1
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProfile {
    device: DeviceRef,
    output_dir: PathBuf,
    #[serde(default)]
    audio: AudioConfig,
    #[serde(default)]
    subtitles: SubtitleConfig,
    #[serde(default)]
    encode: EncodeConfig,
}

/// `"raspberry-pi-3+kodi"`, `{ file = "device.toml" }`, or a full device profile table.
#[derive(Debug)]
enum DeviceRef {
    Catalog(String),
    File(PathBuf),
    Inline(Box<DeviceProfile>),
}

impl<'de> Deserialize<'de> for DeviceRef {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let value = toml::Value::deserialize(d)?;
        match value {
            toml::Value::String(id) => Ok(Self::Catalog(id)),
            toml::Value::Table(t) if t.len() == 1 && t.contains_key("file") => match &t["file"] {
                toml::Value::String(f) => Ok(Self::File(f.into())),
                _ => Err(D::Error::custom("device.file must be a path")),
            },
            other => other
                .try_into()
                .map(|p| Self::Inline(Box::new(p)))
                .map_err(D::Error::custom),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct AudioConfig {
    /// Preferred audio language; the original-language track if unset.
    language: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct SubtitleConfig {
    languages: Vec<String>,
    variants: Vec<String>,
    burn: bool,
    burn_styled: bool,
    prefer_external: bool,
    embed_into_original: bool,
}

impl Default for SubtitleConfig {
    fn default() -> Self {
        Self {
            languages: Vec::new(),
            variants: vec!["full".into(), "sdh".into(), "forced".into()],
            burn: false,
            burn_styled: false,
            prefer_external: true,
            embed_into_original: false,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct EncodeConfig {
    crf: u8,
    preset: String,
    audio_bitrate: Bitrate,
    max_audio_channels: u32,
    container: Option<String>,
    prefer: String,
}

impl Default for EncodeConfig {
    fn default() -> Self {
        let s = Settings::default();
        Self {
            crf: s.crf,
            preset: s.preset,
            audio_bitrate: Bitrate(s.audio_bitrate),
            max_audio_channels: s.max_audio_channels,
            container: None,
            prefer: "resolution".into(),
        }
    }
}

/// A loaded, validated configuration.
#[derive(Debug)]
pub struct Config {
    pub library: PathBuf,
    pub profiles: Vec<Profile>,
    /// Hand conversions to workers too (watch mode only).
    pub coordinator: Option<Coordinator>,
    /// The record of finished conversions (ADR-0015).
    pub history: PathBuf,
}

/// `[coordinator]`: let other machines convert (ADR-0012).
#[derive(Debug, Clone)]
pub struct Coordinator {
    /// Address to listen on, e.g. `0.0.0.0:8740`. Keep it to the home network.
    pub listen: String,
    /// Absolute path of the file holding the shared token.
    pub token_file: PathBuf,
    /// Workers built into the coordinator's process (ADR-0018), reaching it over HTTP
    /// like any other (0: only `makeplay worker`s convert).
    pub local_jobs: usize,
    /// Where jobs handed to workers are saved, to carry on after a restart.
    pub jobs_dir: PathBuf,
}

/// One output target: a device, where its files go, and how to choose and encode.
#[derive(Debug)]
pub struct Profile {
    pub name: String,
    /// Catalog id or file name, for messages.
    pub device_label: String,
    pub device: DeviceProfile,
    /// Absolute output directory.
    pub output_dir: PathBuf,
    pub select: SelectOptions,
    pub check: CheckOptions,
    pub settings: Settings,
    /// Burn styled (ASS/SSA) subtitles in, even when the device could render them: their
    /// effects can be too heavy for a slow player. Other subtitles follow `check`.
    pub burn_styled: bool,
    /// Put sidecar subtitles into the original video (and delete the sidecar) when that's
    /// all that keeps it from being linked. Off by default: it changes the library.
    pub embed_into_original: bool,
}

/// `path` without `.` and `..` components (`/a/b/../c/.` -> `/a/c`), without looking at
/// the file system.
pub fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.into(),
            source,
        })?;
        let raw: RawConfig = toml::from_str(&text).map_err(|source| ConfigError::Parse {
            path: path.into(),
            source,
        })?;
        let base = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        // absolute, so paths given on the command line can be matched against the library
        let base =
            std::env::current_dir().map_or(base.to_path_buf(), |cwd| lexical(&cwd.join(base)));
        Self::from_raw(raw, &base)
    }

    pub fn parse(text: &str, base: &Path) -> Result<Self, ConfigError> {
        let raw = toml::from_str(text).map_err(|source| ConfigError::Parse {
            path: "<config>".into(),
            source,
        })?;
        Self::from_raw(raw, base)
    }

    fn from_raw(raw: RawConfig, base: &Path) -> Result<Self, ConfigError> {
        if raw.profiles.is_empty() {
            return Err(ConfigError::NoProfiles);
        }
        let library = base.join(expand_home(&raw.library)?);
        let mut profiles = Vec::new();
        for (name, p) in raw.profiles {
            let err = |message: String| ConfigError::Profile {
                profile: name.clone(),
                message,
            };

            let (device_label, device) = match p.device {
                DeviceRef::Catalog(id) => {
                    let entry = canplay::catalog::get(&id).ok_or_else(|| {
                        err(format!(
                            "unknown device {id:?}; known: {}",
                            canplay::catalog::ids().collect::<Vec<_>>().join(", ")
                        ))
                    })?;
                    (id, entry.profile.clone())
                }
                DeviceRef::File(file) => {
                    let path = base.join(expand_home(&file)?);
                    let text = std::fs::read_to_string(&path)
                        .map_err(|e| err(format!("can't read {}: {e}", path.display())))?;
                    let profile = toml::from_str(&text)
                        .map_err(|e| err(format!("{}: {e}", path.display())))?;
                    (file.display().to_string(), profile)
                }
                DeviceRef::Inline(profile) => (
                    profile.name.clone().unwrap_or_else(|| "inline".into()),
                    *profile,
                ),
            };

            let variants = p
                .subtitles
                .variants
                .iter()
                .map(|v| match v.as_str() {
                    "full" => Ok(SubtitleVariant::Full),
                    "sdh" => Ok(SubtitleVariant::Sdh),
                    "forced" => Ok(SubtitleVariant::Forced),
                    other => Err(err(format!(
                        "unknown subtitle variant {other:?} (full, sdh or forced)"
                    ))),
                })
                .collect::<Result<Vec<_>, _>>()?;

            let prefer = match p.encode.prefer.as_str() {
                "resolution" => Prefer::Resolution,
                "frame_rate" => Prefer::FrameRate,
                other => {
                    return Err(err(format!(
                        "unknown prefer {other:?} (resolution or frame_rate)"
                    )));
                }
            };

            let container = match p.encode.container.as_deref() {
                None => None,
                Some("mp4") => Some(OutputContainer::Mp4),
                Some("mkv" | "matroska") => Some(OutputContainer::Matroska),
                Some(other) => {
                    return Err(err(format!("unknown container {other:?} (mp4 or mkv)")));
                }
            };

            profiles.push(Profile {
                name: name.clone(),
                device_label,
                device,
                output_dir: library.join(expand_home(&p.output_dir)?),
                select: SelectOptions {
                    subtitle_languages: p.subtitles.languages,
                    subtitle_variants: variants,
                    prefer_external_subtitles: p.subtitles.prefer_external,
                    audio: p
                        .audio
                        .language
                        .map_or(AudioPreference::Original, AudioPreference::Language),
                    ..Default::default()
                },
                check: CheckOptions {
                    burn_subtitles: p.subtitles.burn,
                },
                settings: Settings {
                    crf: p.encode.crf,
                    preset: p.encode.preset,
                    audio_bitrate: p.encode.audio_bitrate.0,
                    max_audio_channels: p.encode.max_audio_channels,
                    container,
                    prefer,
                },
                burn_styled: p.subtitles.burn_styled,
                embed_into_original: p.subtitles.embed_into_original,
            });
        }

        for (i, a) in profiles.iter().enumerate() {
            if let Some(b) = profiles[..i].iter().find(|b| b.output_dir == a.output_dir) {
                return Err(ConfigError::Profile {
                    profile: a.name.clone(),
                    message: format!("uses the same output_dir as profile {}", b.name),
                });
            }
        }
        let coordinator = match raw.coordinator {
            None => None,
            Some(c) => Some(Coordinator {
                listen: c.listen,
                token_file: base.join(expand_home(&c.token_file)?),
                local_jobs: c.local_jobs,
                jobs_dir: base.join(expand_home(
                    c.jobs_dir.as_deref().unwrap_or(Path::new("worker-jobs")),
                )?),
            }),
        };
        let history = base.join(expand_home(
            raw.history.as_deref().unwrap_or(Path::new("history.jsonl")),
        )?);
        Ok(Config {
            library,
            profiles,
            coordinator,
            history,
        })
    }
}

/// Replace a leading `~` with the home folder.
fn expand_home(path: &Path) -> Result<PathBuf, ConfigError> {
    let Ok(rest) = path.strip_prefix("~") else {
        return Ok(path.to_path_buf());
    };
    let home = std::env::var_os("HOME").ok_or_else(|| ConfigError::NoHome(path.into()))?;
    Ok(PathBuf::from(home).join(rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_example() {
        let c = Config::parse(
            r#"
            library = "/videos"
            [profiles.livingroom]
            device = "raspberry-pi-3+kodi"
            output_dir = "rp3"
            audio = { language = "fi" }
            subtitles = { languages = ["en"], variants = ["sdh", "full"], burn = true }
            encode = { crf = 21, preset = "slow", audio_bitrate = "160k", container = "mkv", prefer = "frame_rate" }

            [profiles.phone]
            device = { containers = ["mp4"], video = [{ codec = "h264" }], audio = [{ codec = "aac" }] }
            output_dir = "/srv/phone"
            "#,
            Path::new("/etc"),
        )
        .unwrap();

        assert_eq!(c.library, Path::new("/videos"));
        let [pi, phone] = &c.profiles[..] else {
            panic!()
        };
        assert_eq!(pi.name, "livingroom");
        assert_eq!(pi.output_dir, Path::new("/videos/rp3"));
        assert_eq!(pi.select.audio, AudioPreference::Language("fi".into()));
        assert_eq!(
            pi.select.subtitle_variants,
            [SubtitleVariant::Sdh, SubtitleVariant::Full]
        );
        assert!(pi.check.burn_subtitles);
        assert_eq!(pi.settings.audio_bitrate, 160_000);
        assert_eq!(pi.settings.container, Some(OutputContainer::Matroska));
        assert_eq!(pi.settings.prefer, Prefer::FrameRate);

        assert_eq!(phone.output_dir, Path::new("/srv/phone"));
        assert_eq!(phone.select.audio, AudioPreference::Original);
        assert_eq!(phone.settings, Settings::default());
    }

    #[test]
    fn home_is_expanded() {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        let c = Config::parse(
            "library = \"~/Videos\"\n[profiles.p]\ndevice = \"raspberry-pi-3+kodi\"\noutput_dir = \"~/out\"",
            Path::new("/etc"),
        )
        .unwrap();
        assert_eq!(c.library, home.join("Videos"));
        assert_eq!(c.profiles[0].output_dir, home.join("out"));
        assert_eq!(
            expand_home(Path::new("/abs/~x")).unwrap(),
            Path::new("/abs/~x")
        );
        assert_eq!(expand_home(Path::new("~x")).unwrap(), Path::new("~x")); // ~user isn't expanded
    }

    #[test]
    fn example_config_is_valid() {
        let c = Config::parse(
            include_str!("../../../makeplay.example.toml"),
            Path::new("/"),
        )
        .unwrap();
        assert_eq!(c.profiles[0].device_label, "raspberry-pi-3+kodi");
        assert!(!c.profiles[0].check.burn_subtitles);
        assert!(!c.profiles[0].embed_into_original);
    }

    #[test]
    fn mistakes_are_reported() {
        let err = |profile: &str| {
            Config::parse(
                &format!("library = \"/v\"\n[profiles.p]\noutput_dir = \"o\"\n{profile}"),
                Path::new("/"),
            )
            .unwrap_err()
            .to_string()
        };
        assert!(err("device = \"raspberry-pi-9\"").contains("unknown device"));
        assert!(
            err("device = \"raspberry-pi-3+kodi\"\nencode = { crf = 19, presett = \"slow\" }")
                .contains("presett")
        );
        assert!(
            err("device = \"raspberry-pi-3+kodi\"\nsubtitles = { variants = [\"cc\"] }")
                .contains("subtitle variant")
        );
        assert!(
            err("device = { containers = [\"mp4\"], video = [{ codec = \"h266\" }], audio = [] }")
                .contains("h266")
        );
        let dup = "library = \"/v\"\n[profiles.a]\ndevice = \"raspberry-pi-3+kodi\"\noutput_dir = \"o\"\n\
                   [profiles.b]\ndevice = \"raspberry-pi-3+kodi\"\noutput_dir = \"o\"";
        assert!(
            Config::parse(dup, Path::new("/"))
                .unwrap_err()
                .to_string()
                .contains("same output_dir")
        );
    }

    #[test]
    fn coordinator_section() {
        let base = Path::new("/srv/cfg");
        let profile = "[profiles.p]\ndevice = \"raspberry-pi-3+kodi\"\noutput_dir = \"rp3\"\n";
        let c = Config::parse(&format!("library = \"/v\"\n{profile}"), base).unwrap();
        assert!(c.coordinator.is_none());
        let c = Config::parse(
            &format!(
                "library = \"/v\"\n{profile}[coordinator]\nlisten = \"0.0.0.0:8740\"\ntoken_file = \"token\"\n"
            ),
            base,
        )
        .unwrap();
        let co = c.coordinator.unwrap();
        assert_eq!(co.listen, "0.0.0.0:8740");
        assert_eq!(co.token_file, Path::new("/srv/cfg/token"));
        assert_eq!(co.local_jobs, 1);
        assert_eq!(co.jobs_dir, Path::new("/srv/cfg/worker-jobs"));
    }
}
