//! Choosing the output video format: size, frame rate, reference frames and bitrate.

use crate::Prefer;
use canplay::Rational;
use canplay::profile::{Level, VideoMode, VideoSupport};

/// The size and frame rate to encode at.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoTarget {
    pub width: u32,
    pub height: u32,
    /// `Some` when the frame rate has to be reduced.
    pub fps: Option<Rational>,
}

/// Pick the best size and frame rate the device supports for a `width`x`height` source at
/// `fps`. Never upscales. Each mode is fitted by scaling down (keeping the aspect ratio) and
/// dividing the frame rate by the smallest whole number that fits (60 -> 30, 50 -> 25), so
/// motion stays even. Among the modes, `prefer` decides: with [`Prefer::Resolution`] the
/// mode keeping the most pixels wins, then the higher frame rate (1080p60 -> 1080p30); with
/// [`Prefer::FrameRate`] the other way round (1080p60 -> 720p60).
pub fn choose(
    width: u32,
    height: u32,
    fps: Option<Rational>,
    support: &VideoSupport,
    prefer: Prefer,
) -> VideoTarget {
    let unlimited = [VideoMode {
        max_width: u32::MAX,
        max_height: u32::MAX,
        max_fps: f64::INFINITY,
    }];
    let modes: &[VideoMode] = if support.modes.is_empty() {
        &unlimited
    } else {
        &support.modes
    };

    modes
        .iter()
        .map(|m| fit(width, height, fps, m))
        .max_by(|a, b| {
            let px = |t: &VideoTarget| u64::from(t.width) * u64::from(t.height);
            let rate = |t: &VideoTarget| t.fps.or(fps).map_or(0.0, Rational::as_f64);
            match prefer {
                Prefer::Resolution => px(a).cmp(&px(b)).then(rate(a).total_cmp(&rate(b))),
                Prefer::FrameRate => rate(a).total_cmp(&rate(b)).then(px(a).cmp(&px(b))),
            }
        })
        .expect("at least one mode")
}

fn fit(width: u32, height: u32, fps: Option<Rational>, m: &VideoMode) -> VideoTarget {
    // Compare long side with long side, so portrait videos fit landscape modes.
    let (long, short) = (width.max(height) as f64, width.min(height) as f64);
    let (max_long, max_short) = (
        m.max_width.max(m.max_height) as f64,
        m.max_width.min(m.max_height) as f64,
    );
    let scale = (max_long / long).min(max_short / short).min(1.0);
    let even = |v: f64| (((v * scale) / 2.0).floor() as u32 * 2).max(2);
    let (w, h) = if scale < 1.0 {
        (even(width as f64), even(height as f64))
    } else {
        (width, height)
    };

    let fps = fps.and_then(|r| {
        let f = r.as_f64();
        if f <= m.max_fps * 1.005 {
            return None;
        }
        // Smallest divisor that fits; fall back to the mode's limit for odd rates.
        (2..=8u32)
            .find(|d| f / *d as f64 <= m.max_fps * 1.005)
            .map(|d| Rational {
                num: r.num,
                den: r.den * d,
            })
            .or(Some(Rational {
                num: m.max_fps.floor().max(1.0) as u32,
                den: 1,
            }))
    });
    VideoTarget {
        width: w,
        height: h,
        fps,
    }
}

/// Reference frames x264 uses by default for each preset.
pub fn preset_refs(preset: &str) -> u32 {
    match preset {
        "ultrafast" | "superfast" | "veryfast" => 1,
        "faster" | "fast" => 2,
        "medium" => 3,
        "slow" => 5,
        "slower" => 8,
        _ => 16, // veryslow, placebo
    }
}

/// The most reference frames an H.264 level allows at a frame size (from MaxDpbMbs, H.264
/// Table A-1). Encoders must stay within it: the Raspberry Pi 3 shows a corrupted picture
/// when a file uses more than its level 4.2 allows.
pub fn level_max_refs(level: Level, width: u32, height: u32) -> u32 {
    let frame_mbs = width.div_ceil(16) * height.div_ceil(16);
    (limits(level).max_dpb_mbs / frame_mbs.max(1)).clamp(1, 16)
}

/// The H.264 High profile bitrate and buffer limits of a level, in bits per second / bits.
pub fn level_max_bitrate(level: Level) -> (u64, u64) {
    let l = limits(level);
    // High profile allows 1.25 times the Main profile values in Table A-1.
    (l.max_br_kbps * 1250, l.max_cpb_kbits * 1250)
}

struct LevelLimits {
    max_dpb_mbs: u32,
    max_br_kbps: u64,
    max_cpb_kbits: u64,
}

fn limits(level: Level) -> LevelLimits {
    let (max_dpb_mbs, max_br_kbps, max_cpb_kbits) = match (level.major, level.minor) {
        (1, 0) => (396, 64, 175),
        (1, 1) => (900, 192, 500),
        (1, 2) => (2376, 384, 1000),
        (1, 3) => (2376, 768, 2000),
        (2, 0) => (2376, 2000, 2000),
        (2, 1) => (4752, 4000, 4000),
        (2, 2) => (8100, 4000, 4000),
        (3, 0) => (8100, 10000, 10000),
        (3, 1) => (18000, 14000, 14000),
        (3, 2) => (20480, 20000, 20000),
        (4, 0) => (32768, 20000, 25000),
        (4, 1) => (32768, 50000, 62500),
        (4, 2) => (34816, 50000, 62500),
        (5, 0) => (110400, 135000, 135000),
        (5, 1) | (5, 2) => (184320, 240000, 240000),
        _ => (696320, 240000, 240000),
    };
    LevelLimits {
        max_dpb_mbs,
        max_br_kbps,
        max_cpb_kbits,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canplay::profile::VideoCodec;

    fn pi3() -> VideoSupport {
        VideoSupport {
            codec: VideoCodec::H264,
            profiles: vec![],
            max_level: Some(Level { major: 4, minor: 2 }),
            max_bit_depth: Some(8),
            modes: vec![
                VideoMode {
                    max_width: 1920,
                    max_height: 1080,
                    max_fps: 30.0,
                },
                VideoMode {
                    max_width: 1280,
                    max_height: 720,
                    max_fps: 60.0,
                },
            ],
            max_bitrate: None,
        }
    }

    fn r(num: u32, den: u32) -> Option<Rational> {
        Some(Rational { num, den })
    }

    #[test]
    fn keeps_what_fits() {
        assert_eq!(
            choose(1920, 800, r(24000, 1001), &pi3(), Prefer::Resolution),
            VideoTarget {
                width: 1920,
                height: 800,
                fps: None
            }
        );
        assert_eq!(
            choose(1280, 720, r(60, 1), &pi3(), Prefer::Resolution),
            VideoTarget {
                width: 1280,
                height: 720,
                fps: None
            }
        );
        assert_eq!(
            choose(640, 480, r(25, 1), &pi3(), Prefer::Resolution).width,
            640
        ); // no upscaling
    }

    #[test]
    fn prefers_resolution_over_frame_rate() {
        // 1080p60 -> 1080p30, not 720p60
        let t = choose(1920, 1080, r(60, 1), &pi3(), Prefer::Resolution);
        assert_eq!(
            t,
            VideoTarget {
                width: 1920,
                height: 1080,
                fps: r(60, 2)
            }
        );
        // 59.94 -> 29.97
        assert_eq!(
            choose(1920, 1080, r(60000, 1001), &pi3(), Prefer::Resolution).fps,
            r(60000, 2002)
        );
    }

    #[test]
    fn prefer_frame_rate() {
        let t = choose(1920, 1080, r(60, 1), &pi3(), Prefer::FrameRate);
        assert_eq!(
            t,
            VideoTarget {
                width: 1280,
                height: 720,
                fps: None
            }
        );
        // nothing to choose between when the source fits
        assert_eq!(
            choose(1920, 1080, r(24, 1), &pi3(), Prefer::FrameRate).width,
            1920
        );
    }

    #[test]
    fn downscales() {
        // 4K30 -> 1080p30, 21:9 keeps its aspect ratio
        assert_eq!(
            choose(3840, 2160, r(30, 1), &pi3(), Prefer::Resolution),
            VideoTarget {
                width: 1920,
                height: 1080,
                fps: None
            }
        );
        assert_eq!(
            choose(3840, 1600, r(24, 1), &pi3(), Prefer::Resolution),
            VideoTarget {
                width: 1920,
                height: 800,
                fps: None
            }
        );
        // portrait 4K
        let t = choose(2160, 3840, r(30, 1), &pi3(), Prefer::Resolution);
        assert_eq!((t.width, t.height), (1080, 1920));
    }

    #[test]
    fn reference_frames() {
        let l42 = Level { major: 4, minor: 2 };
        assert_eq!(level_max_refs(l42, 1920, 1080), 4);
        assert_eq!(level_max_refs(l42, 1280, 720), 9);
        assert_eq!(level_max_refs(Level { major: 5, minor: 1 }, 1920, 1080), 16);
        assert_eq!(preset_refs("slower"), 8);
    }

    #[test]
    fn bitrate_limits() {
        assert_eq!(
            level_max_bitrate(Level { major: 4, minor: 1 }),
            (62_500_000, 78_125_000)
        );
    }
}
