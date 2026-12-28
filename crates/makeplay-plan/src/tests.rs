use super::*;
use crate::args::{ArgsError, Prepared, ffmpeg_args, subtitle_update_args};
use canplay::{CheckOptions, SelectOptions, check, find_sidecars, select};
use std::path::Path;

fn pi3() -> DeviceProfile {
    canplay::catalog::get("raspberry-pi-3+kodi")
        .unwrap()
        .profile
        .clone()
}

/// The Pi 3 with a player that doesn't load subtitle files, so they're muxed in.
fn no_sidecars() -> DeviceProfile {
    let mut d = pi3();
    d.subtitles.sidecars.clear();
    d
}

/// The Pi 3 without soft subtitle support, so subtitles get burned in.
fn pi3_burn() -> DeviceProfile {
    let mut d = pi3();
    d.subtitles.soft.clear();
    d
}

/// A probe from a container format name and stream JSON objects.
fn probe(format: &str, bitrate: u64, streams: &[&str]) -> Probe {
    Probe::from_json(&format!(
        r#"{{"format":{{"format_name":"{format}","bit_rate":"{bitrate}"}},"streams":[{}]}}"#,
        streams.join(",")
    ))
    .unwrap()
}

/// An H.264 1080p stream; `extra` is a JSON fragment whose fields override the defaults.
fn h264(extra: &str) -> String {
    let mut v: serde_json::Value = serde_json::from_str(
        r#"{"index":0,"codec_type":"video","codec_name":"h264","profile":"High","level":41,
            "width":1920,"height":1080,"pix_fmt":"yuv420p","avg_frame_rate":"24000/1001"}"#,
    )
    .unwrap();
    if !extra.is_empty() {
        let o: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&format!("{{{}}}", &extra[1..])).unwrap();
        v.as_object_mut().unwrap().extend(o);
    }
    v.to_string()
}

fn audio(index: u32, codec: &str, channels: u32, extra: &str) -> String {
    format!(
        r#"{{"index":{index},"codec_type":"audio","codec_name":"{codec}","channels":{channels}{extra}}}"#
    )
}

fn sub(index: u32, codec: &str, extra: &str) -> String {
    format!(
        r#"{{"index":{index},"codec_type":"subtitle","codec_name":"{codec}","tags":{{"language":"eng"}}{extra}}}"#
    )
}

fn decide(p: &Probe, device: &DeviceProfile, sidecars: &[canplay::Sidecar]) -> Decision {
    let sel = select(
        p,
        sidecars,
        &SelectOptions {
            subtitle_languages: vec!["en".into()],
            ..Default::default()
        },
    );
    let report = check(p, &sel, device, &CheckOptions::default());
    plan(p, &sel, &report, device, &Settings::default()).unwrap()
}

fn convert(d: Decision) -> Plan {
    match d {
        Decision::Convert(p) => p,
        Decision::Link => panic!("expected a conversion"),
    }
}

fn args_string(plan: &Plan, prepared: &Prepared) -> String {
    let args = ffmpeg_args(
        plan,
        Path::new("/lib/in.mkv"),
        prepared,
        Path::new("/out/x.mp4"),
    )
    .unwrap();
    args.iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn compatible_files_are_linked() {
    let p = probe(
        "mov,mp4",
        8_000_000,
        &[
            &h264(""),
            &audio(1, "aac", 2, r#","disposition":{"default":1}"#),
        ],
    );
    assert_eq!(decide(&p, &pi3(), &[]), Decision::Link);
}

#[test]
fn default_dub_is_remuxed() {
    let p = probe(
        "matroska,webm",
        8_000_000,
        &[
            &h264(""),
            &audio(
                1,
                "aac",
                2,
                r#","tags":{"title":"Finnish Dub"},"disposition":{"default":1}"#,
            ),
            &audio(2, "ac3", 6, r#","tags":{"language":"jpn"}"#),
        ],
    );
    let plan = convert(decide(&p, &pi3(), &[]));
    assert_eq!(plan.video, VideoPlan::Copy { index: 0 });
    assert_eq!(plan.audio, Some(AudioPlan::Copy { index: 2 }));
    assert_eq!(plan.container, OutputContainer::Mp4);
    let a = args_string(&plan, &Prepared::default());
    assert!(
        a.contains("-map 0:0 -c:v copy -map 0:2 -c:a copy -disposition:a:0 default"),
        "{a}"
    );
}

#[test]
fn hevc_with_soft_subtitles() {
    let p = probe(
        "matroska,webm",
        6_000_000,
        &[
            r#"{"index":0,"codec_type":"video","codec_name":"hevc","profile":"Main 10","width":1920,"height":800,
                "pix_fmt":"yuv420p10le","avg_frame_rate":"24000/1001","bit_rate":"5000000"}"#,
            &audio(
                1,
                "aac",
                2,
                r#","tags":{"language":"jpn"},"disposition":{"default":1}"#,
            ),
            &sub(2, "subrip", ""),
        ],
    );
    let plan = convert(decide(&p, &pi3(), &[]));
    let VideoPlan::Encode(v) = &plan.video else {
        panic!("expected an encode")
    };
    assert_eq!(
        (v.width, v.height, v.fps, v.scale),
        (1920, 800, None, false)
    );
    assert_eq!(v.level, Some(Level { major: 4, minor: 2 }));
    assert_eq!(v.refs, 5, "slower uses 8, level 4.2 allows 5 at 1920x800");
    assert_eq!(
        v.maxrate,
        Some(7_500_000),
        "HEVC at 5 Mbps justifies 7.5 Mbps of H.264"
    );
    assert_eq!(v.burn, None);
    // Kodi shows mov_text, so the subtitles stay soft in MP4
    assert_eq!(plan.container, OutputContainer::Mp4);
    assert_eq!(plan.subtitle.as_ref().unwrap().convert_to, Some("mov_text"));
    let a = args_string(&plan, &Prepared::default());
    assert!(a.contains("[0:0]format=yuv420p[vout]"), "{a}");
    assert!(
        a.contains("-c:v libx264 -preset slower -crf 19 -profile:v high -level:v 4.2 -refs 5"),
        "{a}"
    );
    assert!(
        a.contains("-map 0:2 -c:s mov_text -disposition:s:0 default -metadata:s:s:0 language=eng"),
        "{a}"
    );
}

#[test]
fn burned_subtitles() {
    let p = probe(
        "matroska,webm",
        8_000_000,
        &[
            &h264(""),
            &audio(1, "aac", 2, r#","disposition":{"default":1}"#),
            &sub(2, "ass", ""),
        ],
    );
    let plan = convert(decide(&p, &pi3_burn(), &[]));
    let VideoPlan::Encode(v) = &plan.video else {
        panic!("burning needs an encode")
    };
    assert_eq!(
        v.burn,
        Some(Burn::Text {
            source: SubtitleRef::Embedded { index: 2 }
        })
    );
    assert_eq!(plan.subtitle, None);

    let prepared = Prepared {
        burn_file: Some("/tmp/wp1/sub.ass".into()),
        fonts_dir: Some("/tmp/wp1/fonts".into()),
        ..Default::default()
    };
    let a = args_string(&plan, &prepared);
    assert!(
        a.contains(
            "[0:0]subtitles=filename=/tmp/wp1/sub.ass:fontsdir=/tmp/wp1/fonts,format=yuv420p[vout]"
        ),
        "{a}"
    );
    assert!(a.contains(" -sn "), "{a}");

    // the file to burn must be prepared, and its path safe for a filter graph
    let e = ffmpeg_args(
        &plan,
        Path::new("in.mkv"),
        &Prepared::default(),
        Path::new("o.mp4"),
    );
    assert!(matches!(e, Err(ArgsError::Missing(_))));
    let bad = Prepared {
        burn_file: Some("/tmp/a:b.ass".into()),
        ..Default::default()
    };
    assert!(matches!(
        ffmpeg_args(&plan, Path::new("in.mkv"), &bad, Path::new("o.mp4")),
        Err(ArgsError::UnsafePath(_))
    ));
}

#[test]
fn bitmap_subtitles_are_overlaid() {
    let p = probe(
        "matroska,webm",
        8_000_000,
        &[
            &h264(r#","avg_frame_rate":"60/1""#),
            &audio(1, "aac", 2, ""),
            &sub(2, "hdmv_pgs_subtitle", ""),
        ],
    );
    let plan = convert(decide(&p, &pi3_burn(), &[]));
    let VideoPlan::Encode(v) = &plan.video else {
        panic!()
    };
    assert_eq!(v.burn, Some(Burn::Image { index: 2 }));
    let a = args_string(&plan, &Prepared::default());
    assert!(
        a.contains("[0:0][0:2]overlay,fps=60/2,format=yuv420p[vout]"),
        "{a}"
    );
}

#[test]
fn high_frame_rate_and_4k() {
    let p60 = probe(
        "matroska,webm",
        20_000_000,
        &[
            &h264(r#","avg_frame_rate":"60000/1001""#),
            &audio(1, "aac", 2, ""),
        ],
    );
    let VideoPlan::Encode(v) = convert(decide(&p60, &pi3(), &[])).video else {
        panic!()
    };
    assert_eq!(
        (v.width, v.height, v.fps),
        (
            1920,
            1080,
            Some(Rational {
                num: 60000,
                den: 2002
            })
        )
    );
    assert_eq!(v.refs, 4);

    let p4k = probe(
        "matroska,webm",
        40_000_000,
        &[
            &h264(r#","width":3840,"height":2160,"level":51,"avg_frame_rate":"24/1""#),
            &audio(1, "aac", 2, ""),
        ],
    );
    let plan = convert(decide(&p4k, &pi3(), &[]));
    let VideoPlan::Encode(v) = &plan.video else {
        panic!()
    };
    assert!(v.scale);
    assert_eq!((v.width, v.height), (1920, 1080));
    // 40 Mbps x 1.1 for a quarter of the pixels = 11 Mbps
    assert_eq!(v.maxrate, Some(11_000_000));
    assert!(args_string(&plan, &Prepared::default()).contains("scale=1920:1080,format=yuv420p"));
}

#[test]
fn audio_only_transcode() {
    let mut device = pi3();
    device.audio.retain(|a| a.codec != AudioCodec::Dts);
    let p = probe(
        "matroska,webm",
        8_000_000,
        &[&h264(""), &audio(1, "dts", 6, "")],
    );
    let plan = convert(decide(&p, &device, &[]));
    assert_eq!(plan.video, VideoPlan::Copy { index: 0 });
    assert_eq!(
        plan.audio,
        Some(AudioPlan::Encode {
            index: 1,
            codec: AudioCodec::Aac,
            channels: 6,
            bitrate: 576_000
        })
    );
}

#[test]
fn styled_subtitles_stay_ass_in_matroska() {
    // Anime: HEVC needs an encode, and the ASS subtitles have signs and positions that
    // mov_text would turn into garbage, so they're copied into Matroska with their fonts.
    let p = probe(
        "matroska,webm",
        6_000_000,
        &[
            r#"{"index":0,"codec_type":"video","codec_name":"hevc","profile":"Main 10","width":1920,"height":1080,
                "pix_fmt":"yuv420p10le","avg_frame_rate":"24000/1001"}"#,
            &audio(1, "aac", 2, r#","disposition":{"default":1}"#),
            &sub(2, "ass", ""),
        ],
    );
    let plan = convert(decide(&p, &pi3(), &[]));
    assert_eq!(plan.container, OutputContainer::Matroska);
    let s = plan.subtitle.as_ref().unwrap();
    assert_eq!(s.convert_to, None);
    let a = args_string(&plan, &Prepared::default());
    assert!(a.contains("-map 0:2 -c:s copy"), "{a}");
    assert!(a.contains("-map 0:t? -c:t copy"), "{a}");

    // a subtitle-only update copies the fonts from the source too
    let u = subtitle_update_args(
        &plan,
        Path::new("/out/old.mkv"),
        Path::new("/lib/in.mkv"),
        &Prepared::default(),
        Path::new("/out/new.mkv"),
    )
    .unwrap()
    .iter()
    .map(|s| s.to_string_lossy().into_owned())
    .collect::<Vec<_>>()
    .join(" ");
    assert!(u.contains("-map 1:2 -c:s copy"), "{u}");
    assert!(u.contains("-map 1:t? -c:t copy"), "{u}");

    // plain text still goes to mov_text in MP4, without attachments
    let p = probe(
        "matroska,webm",
        6_000_000,
        &[
            r#"{"index":0,"codec_type":"video","codec_name":"hevc","profile":"Main","width":1920,"height":1080,
                "pix_fmt":"yuv420p","avg_frame_rate":"24000/1001"}"#,
            &audio(1, "aac", 2, r#","disposition":{"default":1}"#),
            &sub(2, "subrip", ""),
        ],
    );
    let plan = convert(decide(&p, &pi3(), &[]));
    assert_eq!(plan.container, OutputContainer::Mp4);
    assert_eq!(plan.subtitle.as_ref().unwrap().convert_to, Some("mov_text"));
    assert!(!args_string(&plan, &Prepared::default()).contains("0:t"));
}

#[test]
fn audio_mp4_cant_hold_switches_to_matroska() {
    // FLV needs a remux; Vorbis is fine on the Pi, but MP4 can't hold it: use Matroska
    let p = probe("flv", 8_000_000, &[&h264(""), &audio(1, "vorbis", 2, "")]);
    let plan = convert(decide(&p, &pi3(), &[]));
    assert_eq!(plan.container, OutputContainer::Matroska);
    assert_eq!(plan.audio, Some(AudioPlan::Copy { index: 1 }));
}

#[test]
fn external_soft_subtitles() {
    let p = probe(
        "mov,mp4",
        8_000_000,
        &[
            &h264(""),
            &audio(1, "aac", 2, r#","disposition":{"default":1}"#),
        ],
    );
    let cars = find_sidecars("in.mp4", ["in.en.srt"]);
    let plan = convert(decide(&p, &no_sidecars(), &cars));
    assert_eq!(plan.video, VideoPlan::Copy { index: 0 });
    let s = plan.subtitle.as_ref().unwrap();
    assert_eq!(
        s.source,
        SubtitleRef::External {
            file_name: "in.en.srt".into()
        }
    );
    let prepared = Prepared {
        sidecar: Some("/lib/in.en.srt".into()),
        ..Default::default()
    };
    let a = args_string(&plan, &prepared);
    assert!(a.contains("-i /lib/in.mkv -i /lib/in.en.srt"), "{a}");
    assert!(a.contains("-map 1:0 -c:s mov_text"), "{a}");
}

#[test]
fn no_encodable_target() {
    let mut device = pi3();
    device.video.retain(|v| v.codec != VideoCodec::H264);
    let p = probe(
        "matroska,webm",
        8_000_000,
        &[&h264(r#","codec_name":"hevc""#), &audio(1, "aac", 2, "")],
    );
    let sel = select(&p, &[], &SelectOptions::default());
    let report = check(&p, &sel, &device, &CheckOptions::default());
    assert_eq!(
        plan(&p, &sel, &report, &device, &Settings::default()),
        Err(PlanError::NoVideoTarget)
    );
}

#[test]
fn subtitle_only_changes_keep_the_key() {
    let streams = [
        r#"{"index":0,"codec_type":"video","codec_name":"hevc","width":1920,"height":1080,"pix_fmt":"yuv420p","avg_frame_rate":"24/1"}"#.to_owned(),
        audio(1, "aac", 2, r#","disposition":{"default":1}"#),
    ];
    let without = probe("matroska,webm", 8_000_000, &[&streams[0], &streams[1]]);
    let before = convert(decide(&without, &pi3(), &[]));
    let cars = find_sidecars("in.mkv", ["in.en.srt"]);
    let after = convert(decide(&without, &pi3(), &cars));
    assert!(before.subtitle.is_none() && after.subtitle.is_some());
    assert_eq!(
        before.key_without_subtitles(),
        after.key_without_subtitles()
    );
    assert!(!after.burns_subtitles());

    let prepared = Prepared {
        sidecar: Some("/lib/in.en.srt".into()),
        ..Default::default()
    };
    let args = subtitle_update_args(
        &after,
        Path::new("/out/in.mp4"),
        Path::new("/lib/in.mkv"),
        &prepared,
        Path::new("/out/.in.mp4.partial"),
    )
    .unwrap()
    .iter()
    .map(|a| a.to_string_lossy().into_owned())
    .collect::<Vec<_>>()
    .join(" ");
    assert!(
        args.contains("-i /out/in.mp4 -i /lib/in.en.srt -map 0:v:0 -c:v copy -map 0:a:0 -c:a copy"),
        "{args}"
    );
    assert!(
        args.contains("-map 1:0 -c:s mov_text -disposition:s:0 default"),
        "{args}"
    );

    // a different encode is a different key
    let mut other = after.clone();
    if let VideoPlan::Encode(e) = &mut other.video {
        e.crf = 23;
    }
    assert_ne!(other.key_without_subtitles(), after.key_without_subtitles());
}

#[test]
fn loadable_subtitle_files_keep_the_link() {
    // Kodi loads Movie.en.srt by itself: a compatible video stays a link
    let p = probe(
        "mov,mp4",
        8_000_000,
        &[
            &h264(""),
            &audio(1, "aac", 2, r#","disposition":{"default":1}"#),
        ],
    );
    let cars = find_sidecars("in.mp4", ["in.en.srt"]);
    assert_eq!(decide(&p, &pi3(), &cars), Decision::Link);

    // a video that needs converting gets the subtitle inside its output
    let hevc = probe(
        "matroska,webm",
        8_000_000,
        &[&h264(r#","codec_name":"hevc""#), &audio(1, "aac", 2, "")],
    );
    let plan = convert(decide(
        &hevc,
        &pi3(),
        &find_sidecars("in.mkv", ["in.en.srt"]),
    ));
    assert_eq!(
        plan.subtitle.unwrap().source,
        SubtitleRef::External {
            file_name: "in.en.srt".into()
        }
    );
}
