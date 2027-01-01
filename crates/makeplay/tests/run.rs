//! End-to-end: generate a small library with ffmpeg, run makeplay on it, and check the
//! outputs. Skipped when ffmpeg isn't installed.

use canplay::Probe;
use makeplay::config::Config;
use makeplay::run::{Outcome, Record, RunOptions, record, run_video};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// A small device: H.264 up to 640x480 at 30 fps, AAC audio, no soft subtitles.
const CONFIG: &str = r#"
library = "."
[profiles.small]
output_dir = "out"
device = { containers = ["mp4", "mkv"], video = [{ codec = "h264", max_level = "3.0", max_bit_depth = 8, modes = [{ max_width = 640, max_height = 480, max_fps = 30 }] }], audio = [{ codec = "aac", max_channels = 2 }] }
subtitles = { languages = ["en"] }
encode = { crf = 35, preset = "ultrafast" }
"#;

fn ffmpeg(args: &str) {
    let ok = Command::new("ffmpeg")
        .args(["-v", "error", "-y"])
        .args(args.split_whitespace())
        .status()
        .unwrap()
        .success();
    assert!(ok, "ffmpeg {args}");
}

fn has_ffmpeg() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn library() -> PathBuf {
    let root = std::env::temp_dir().join(format!("makeplay-run-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("shows")).unwrap();
    let src = "-f lavfi -i testsrc2=s=320x240:r=25:d=1 -f lavfi -i sine=d=1";
    let p = |name: &str| root.join(name).display().to_string();

    // plays as it is
    ffmpeg(&format!(
        "{src} -c:v libx264 -profile:v baseline -pix_fmt yuv420p -c:a aac {}",
        p("plays.mp4")
    ));
    // too big: downscale
    ffmpeg(&format!(
        "-f lavfi -i testsrc2=s=1280x720:r=25:d=1 -f lavfi -i sine=d=1 -c:v libx264 -pix_fmt yuv420p -c:a aac {}",
        p("shows/big.mkv")
    ));
    // AC-3 audio: re-encode the audio only
    ffmpeg(&format!(
        "{src} -c:v libx264 -profile:v baseline -pix_fmt yuv420p -c:a ac3 {}",
        p("shows/ac3.mkv")
    ));
    // English sidecar on a device without soft subtitles: burn in
    ffmpeg(&format!(
        "{src} -c:v libx264 -profile:v baseline -pix_fmt yuv420p -c:a aac {}",
        p("subs.mp4")
    ));
    std::fs::write(
        root.join("subs.en.srt"),
        "1\n00:00:00,000 --> 00:00:01,000\nHello\n",
    )
    .unwrap();
    root
}

fn probe(p: &Path) -> Probe {
    Probe::run(p).unwrap()
}

#[test]
fn links_converts_and_remembers() {
    if !has_ffmpeg() {
        eprintln!("ffmpeg not found, skipping");
        return;
    }
    let root = library();
    let config = Config::parse(CONFIG, &root).unwrap();
    let run = |name: &str| -> Outcome {
        let mut r = run_video(&config, &root.join(name), RunOptions::default(), |_| {}).unwrap();
        assert_eq!(r.len(), 1);
        r.remove(0).1
    };

    // compatible: hard link to the same file
    assert_eq!(
        run("plays.mp4"),
        Outcome::Linked(root.join("out/plays.mp4"))
    );
    let (a, b) = (
        std::fs::metadata(root.join("plays.mp4")).unwrap(),
        std::fs::metadata(root.join("out/plays.mp4")).unwrap(),
    );
    assert_eq!(a.ino(), b.ino());

    // downscaled into the mirrored folder
    assert!(matches!(run("shows/big.mkv"), Outcome::Converted { .. }));
    let big = probe(&root.join("out/shows/big.mp4"));
    let v = big
        .streams
        .iter()
        .find(|s| s.codec_name.as_deref() == Some("h264"))
        .unwrap();
    assert_eq!((v.width, v.height), (Some(640), Some(360)));

    // only the audio re-encoded
    assert!(matches!(run("shows/ac3.mkv"), Outcome::Converted { .. }));
    let ac3 = probe(&root.join("out/shows/ac3.mp4"));
    let codecs: Vec<_> = ac3
        .streams
        .iter()
        .filter_map(|s| s.codec_name.clone())
        .collect();
    assert_eq!(codecs, ["h264", "aac"]);

    // subtitles burned in: no subtitle stream in the output
    assert!(matches!(run("subs.mp4"), Outcome::Converted { .. }));
    let subs = probe(&root.join("out/subs.mp4"));
    assert!(
        subs.streams
            .iter()
            .all(|s| s.codec_name.as_deref() != Some("mov_text"))
    );
    assert_eq!(subs.streams.len(), 2);

    // nothing to do the second time, even though linking changed plays.mp4's ctime
    for name in ["plays.mp4", "shows/big.mkv", "shows/ac3.mkv", "subs.mp4"] {
        assert_eq!(run(name), Outcome::UpToDate, "{name}");
    }

    // editing the sidecar redoes the video
    std::fs::write(
        root.join("subs.en.srt"),
        "1\n00:00:00,000 --> 00:00:01,000\nHi\n",
    )
    .unwrap();
    assert!(matches!(run("subs.mp4"), Outcome::Converted { .. }));

    // no partial files or temporary directories left behind
    let leftovers: Vec<_> = walk(&root.join("out"))
        .into_iter()
        .filter(|p| p.to_string_lossy().contains(".partial"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn failures_are_remembered() {
    if !has_ffmpeg() {
        return;
    }
    let root = std::env::temp_dir().join(format!("makeplay-fail-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    // AC-3 audio on a device whose only audio codec makeplay can't encode: can't convert
    ffmpeg(&format!(
        "-f lavfi -i testsrc2=s=320x240:r=25:d=1 -f lavfi -i sine=d=1 -c:v libx264 -pix_fmt yuv420p -c:a ac3 {}",
        root.join("a.mkv").display()
    ));
    let config = Config::parse(
        &CONFIG.replace(r#"codec = "aac""#, r#"codec = "opus""#),
        &root,
    )
    .unwrap();
    let run = |opts| {
        run_video(&config, &root.join("a.mkv"), opts, |_| {})
            .unwrap()
            .remove(0)
            .1
    };

    assert!(matches!(run(RunOptions::default()), Outcome::Failed(e) if e.contains("audio codec")));
    // not retried while the file is unchanged...
    assert!(matches!(
        run(RunOptions::default()),
        Outcome::FailedBefore(_)
    ));
    // ...unless asked
    assert!(matches!(
        run(RunOptions {
            retry_failed: true,
            ..Default::default()
        }),
        Outcome::Failed(_)
    ));

    // unreadable files are errors, without state
    std::fs::write(root.join("broken.mkv"), b"not a video").unwrap();
    assert!(
        run_video(
            &config,
            &root.join("broken.mkv"),
            RunOptions::default(),
            |_| {}
        )
        .is_err()
    );
    std::fs::remove_dir_all(&root).unwrap();
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(walk(&p));
        } else {
            out.push(p);
        }
    }
    out
}

/// Hash of the video stream's packets, to tell whether video was re-encoded.
fn video_hash(p: &Path) -> String {
    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(p)
        .args(["-map", "0:v", "-c", "copy", "-f", "md5", "-"])
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn subtitle_changes_reuse_the_conversion() {
    if !has_ffmpeg() {
        return;
    }
    let root = std::env::temp_dir().join(format!("makeplay-subs-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    ffmpeg(&format!(
        "-f lavfi -i testsrc2=s=1280x720:r=25:d=1 -f lavfi -i sine=d=1 -c:v libx264 -pix_fmt yuv420p -c:a aac {}",
        root.join("big.mkv").display()
    ));
    // the same small device, but its player shows SRT and mov_text subtitles
    let soft = CONFIG.replace(
        r#"audio = [{ codec = "aac", max_channels = 2 }] }"#,
        r#"audio = [{ codec = "aac", max_channels = 2 }], subtitles = { soft = ["subrip", "mov_text"] } }"#,
    );
    let config = Config::parse(&soft, &root).unwrap();
    let run = || {
        run_video(
            &config,
            &root.join("big.mkv"),
            RunOptions::default(),
            |_| {},
        )
        .unwrap()
        .remove(0)
        .1
    };
    let out = root.join("out/big.mp4");
    let srt = root.join("big.en.srt");
    let subtitle_streams = || {
        probe(&out)
            .streams
            .iter()
            .filter(|s| s.codec_name.as_deref() == Some("mov_text"))
            .count()
    };

    assert!(matches!(run(), Outcome::Converted { .. }));
    let encoded = video_hash(&out);
    assert_eq!(subtitle_streams(), 0);

    // adding a sidecar: remux the output, video untouched
    std::fs::write(&srt, "1\n00:00:00,000 --> 00:00:01,000\nHello\n").unwrap();
    assert!(matches!(run(), Outcome::SubtitlesUpdated { .. }));
    assert_eq!(subtitle_streams(), 1);
    assert_eq!(video_hash(&out), encoded);

    // editing it: the same
    std::fs::write(&srt, "1\n00:00:00,000 --> 00:00:01,000\nHello again\n").unwrap();
    assert!(matches!(run(), Outcome::SubtitlesUpdated { .. }));
    assert_eq!(video_hash(&out), encoded);

    // removing it: the subtitle track goes too
    std::fs::remove_file(&srt).unwrap();
    assert!(matches!(run(), Outcome::SubtitlesUpdated { .. }));
    assert_eq!(subtitle_streams(), 0);
    assert_eq!(video_hash(&out), encoded);
    assert_eq!(run(), Outcome::UpToDate);

    // a file in a language the profile doesn't use: nothing to do
    let unused = root.join("big.de.srt");
    std::fs::write(&unused, "1\n00:00:00,000 --> 00:00:01,000\nHallo\n").unwrap();
    assert_eq!(run(), Outcome::UpToDate);
    // removing one: it might have been in the output, so the output is remuxed to be sure
    // (only added files are certainly unused when subtitles aren't burned in)
    std::fs::remove_file(&unused).unwrap();
    assert!(matches!(run(), Outcome::SubtitlesUpdated { .. }));
    assert_eq!(video_hash(&out), encoded);
    assert_eq!(run(), Outcome::UpToDate);

    // the history has the conversion and the four subtitle updates
    let history = makeplay::history::load(&config.history);
    let tasks: Vec<_> = history.iter().map(|e| e.task).collect();
    use makeplay::history::Task;
    assert_eq!(
        tasks,
        [
            Task::Convert,
            Task::Subtitles,
            Task::Subtitles,
            Task::Subtitles,
            Task::Subtitles
        ]
    );
    assert!(
        history[1..]
            .iter()
            .all(|e| e.kind.is_none() && e.worker == "here")
    );

    // an adopted output has no plan key; a new subtitle still only remuxes it
    let state = root.join("out/.makeplay/big.mkv.json");
    let mut json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap();
    json["plan_key"] = serde_json::Value::Null;
    std::fs::write(&state, json.to_string()).unwrap();
    std::fs::write(&srt, "1\n00:00:00,000 --> 00:00:01,000\nAdopted\n").unwrap();
    assert!(matches!(run(), Outcome::SubtitlesUpdated { .. }));
    assert_eq!(video_hash(&out), encoded);
    std::fs::remove_file(&srt).unwrap();
    assert!(matches!(run(), Outcome::SubtitlesUpdated { .. }));

    // replacing the video itself: a full conversion
    ffmpeg(&format!(
        "-f lavfi -i testsrc=s=1280x720:r=25:d=1 -f lavfi -i sine=d=1 -c:v libx264 -pix_fmt yuv420p -c:a aac {}",
        root.join("big.mkv").display()
    ));
    assert!(matches!(run(), Outcome::Converted { .. }));
    assert_ne!(video_hash(&out), encoded);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn adopting_existing_outputs() {
    if !has_ffmpeg() {
        return;
    }
    use makeplay::run::{Adopted, adopt_video};
    let root = std::env::temp_dir().join(format!("makeplay-adopt-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("out/shows")).unwrap();
    std::fs::create_dir_all(root.join("shows")).unwrap();
    for name in ["shows/done.mkv", "shows/new.mkv"] {
        ffmpeg(&format!(
            "-f lavfi -i testsrc2=s=1280x720:r=25:d=1 -f lavfi -i sine=d=1 -c:v libx264 -pix_fmt yuv420p -c:a aac {}",
            root.join(name).display()
        ));
    }
    // an output made by an old script, with the mirrored path
    std::fs::write(root.join("out/shows/done.mp4"), b"made elsewhere").unwrap();
    let config = Config::parse(CONFIG, &root).unwrap();
    let adopt = |name: &str| {
        adopt_video(&config, &root.join(name), false)
            .unwrap()
            .remove(0)
            .1
    };
    let run = |name: &str| {
        run_video(&config, &root.join(name), RunOptions::default(), |_| {})
            .unwrap()
            .remove(0)
            .1
    };

    assert_eq!(
        adopt("shows/done.mkv"),
        Adopted::Adopted(root.join("out/shows/done.mp4"))
    );
    assert_eq!(adopt("shows/done.mkv"), Adopted::AlreadyRecorded);
    assert_eq!(adopt("shows/new.mkv"), Adopted::NoOutput);

    // the adopted output is left alone; the other video is converted
    assert_eq!(run("shows/done.mkv"), Outcome::UpToDate);
    assert_eq!(
        std::fs::read(root.join("out/shows/done.mp4")).unwrap(),
        b"made elsewhere"
    );
    assert!(matches!(run("shows/new.mkv"), Outcome::Converted { .. }));
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn relinking_replaces_copies() {
    if !has_ffmpeg() {
        return;
    }
    use makeplay::run::{Adopted, adopt_video};
    let root = std::env::temp_dir().join(format!("makeplay-relink-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("out")).unwrap();
    let small = "-f lavfi -i testsrc2=s=320x240:r=25:d=1 -f lavfi -i sine=d=1 -c:v libx264 -profile:v baseline -pix_fmt yuv420p -c:a aac";
    // plays as it is, but an old script left a re-encoded copy under another extension
    ffmpeg(&format!("{small} {}", root.join("plays.mkv").display()));
    std::fs::write(root.join("out/plays.mp4"), b"re-encoded copy").unwrap();
    // plays as it is, with a copy under its own name
    ffmpeg(&format!("{small} {}", root.join("same.mp4").display()));
    std::fs::write(root.join("out/same.mp4"), b"plain copy").unwrap();
    // needs converting: its existing output is adopted, not touched
    ffmpeg(&format!(
        "-f lavfi -i testsrc2=s=1280x720:r=25:d=1 -f lavfi -i sine=d=1 -c:v libx264 -pix_fmt yuv420p -c:a aac {}",
        root.join("big.mkv").display()
    ));
    std::fs::write(root.join("out/big.mp4"), b"converted earlier").unwrap();

    let config = Config::parse(CONFIG, &root).unwrap();
    let adopt = |name: &str| {
        adopt_video(&config, &root.join(name), true)
            .unwrap()
            .remove(0)
            .1
    };
    let inode = |p: &str| std::fs::metadata(root.join(p)).unwrap().ino();

    assert_eq!(
        adopt("plays.mkv"),
        Adopted::Relinked {
            output: root.join("out/plays.mkv"),
            replaced: vec![root.join("out/plays.mp4")]
        }
    );
    assert!(!root.join("out/plays.mp4").exists());
    assert_eq!(inode("out/plays.mkv"), inode("plays.mkv"));

    assert_eq!(
        adopt("same.mp4"),
        Adopted::Relinked {
            output: root.join("out/same.mp4"),
            replaced: vec![root.join("out/same.mp4")]
        }
    );
    assert_eq!(inode("out/same.mp4"), inode("same.mp4"));

    assert_eq!(adopt("big.mkv"), Adopted::Adopted(root.join("out/big.mp4")));
    assert_eq!(
        std::fs::read(root.join("out/big.mp4")).unwrap(),
        b"converted earlier"
    );

    // nothing left to do
    assert_eq!(adopt("plays.mkv"), Adopted::AlreadyRecorded);
    for name in ["plays.mkv", "same.mp4", "big.mkv"] {
        let r = run_video(&config, &root.join(name), RunOptions::default(), |_| {})
            .unwrap()
            .remove(0)
            .1;
        assert_eq!(r, Outcome::UpToDate, "{name}");
    }
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn embedding_subtitles_into_originals() {
    if !has_ffmpeg() {
        return;
    }
    let root = std::env::temp_dir().join(format!("makeplay-embed-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let small = "-f lavfi -i testsrc2=s=320x240:r=25:d=1 -f lavfi -i sine=d=1 -c:v libx264 -profile:v baseline -pix_fmt yuv420p -c:a aac";
    for name in ["a.mp4", "b.mkv", "c.mp4", "broken.mp4"] {
        ffmpeg(&format!("{small} {}", root.join(name).display()));
    }
    let srt = "1\n00:00:00,000 --> 00:00:01,000\nHello\n";
    for name in ["a.en.srt", "b.en.srt", "c.en.srt"] {
        std::fs::write(root.join(name), srt).unwrap();
    }
    std::fs::write(root.join("broken.en.srt"), [0u8, 159, 146, 150, 0, 1]).unwrap();

    let soft = |embed: bool| {
        CONFIG.replace(
            r#"audio = [{ codec = "aac", max_channels = 2 }] }"#,
            r#"audio = [{ codec = "aac", max_channels = 2 }], subtitles = { soft = ["subrip", "mov_text"] } }"#,
        ) + &format!("\n[profiles.small.subtitles]\nlanguages = [\"en\"]\nembed_into_original = {embed}\n")
    };
    let soft = |embed: bool| soft(embed).replace("subtitles = { languages = [\"en\"] }\n", "");
    let config = Config::parse(&soft(true), &root).unwrap();
    let run = |c: &Config, name: &str| {
        run_video(c, &root.join(name), RunOptions::default(), |_| {})
            .unwrap()
            .remove(0)
            .1
    };
    let inode = |p: &str| std::fs::metadata(root.join(p)).unwrap().ino();
    let subs = |p: &str| {
        probe(&root.join(p))
            .streams
            .into_iter()
            .filter(|s| s.kind == canplay::StreamKind::Subtitle)
            .map(|s| {
                let language = s.language().map(str::to_owned);
                (s.codec_name.unwrap(), language, s.disposition.default)
            })
            .collect::<Vec<_>>()
    };

    // MP4: the sidecar becomes a default mov_text track in the original, and goes away
    assert_eq!(
        run(&config, "a.mp4"),
        Outcome::Embedded {
            output: root.join("out/a.mp4"),
            sidecar: "a.en.srt".into()
        }
    );
    assert_eq!(
        subs("a.mp4"),
        [("mov_text".to_owned(), Some("eng".to_owned()), true)]
    );
    assert!(!root.join("a.en.srt").exists());
    assert_eq!(inode("out/a.mp4"), inode("a.mp4"));
    assert_eq!(run(&config, "a.mp4"), Outcome::UpToDate);

    // Matroska keeps it as SRT
    assert!(matches!(run(&config, "b.mkv"), Outcome::Embedded { .. }));
    assert_eq!(
        subs("b.mkv"),
        [("subrip".to_owned(), Some("eng".to_owned()), true)]
    );

    // off by default: a remuxed copy, the original untouched
    let config_off = Config::parse(&soft(false), &root).unwrap();
    assert!(matches!(
        run(&config_off, "c.mp4"),
        Outcome::Converted { .. }
    ));
    assert!(subs("c.mp4").is_empty());
    assert!(root.join("c.en.srt").exists());

    // a broken sidecar: the original and the sidecar stay as they were
    let before = std::fs::read(root.join("broken.mp4")).unwrap();
    assert!(matches!(run(&config, "broken.mp4"), Outcome::Failed(e) if e.contains("can't embed")));
    assert_eq!(std::fs::read(root.join("broken.mp4")).unwrap(), before);
    assert!(root.join("broken.en.srt").exists());
    let leftovers: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.contains("makeplay-embed"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn subtitle_files_are_linked_next_to_links() {
    if !has_ffmpeg() {
        return;
    }
    let root = std::env::temp_dir().join(format!("makeplay-sidecar-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let small = "-f lavfi -i testsrc2=s=320x240:r=25:d=1 -f lavfi -i sine=d=1 -c:v libx264 -profile:v baseline -pix_fmt yuv420p -c:a aac";
    for name in ["plays.mp4", "embed.mp4"] {
        ffmpeg(&format!("{small} {}", root.join(name).display()));
    }
    ffmpeg(&format!(
        "-f lavfi -i testsrc2=s=1280x720:r=25:d=1 -f lavfi -i sine=d=1 -c:v libx264 -pix_fmt yuv420p -c:a aac {}",
        root.join("big.mkv").display()
    ));
    let srt = "1\n00:00:00,000 --> 00:00:01,000\nHello\n";
    for name in ["plays.en.srt", "embed.en.srt", "big.en.srt"] {
        std::fs::write(root.join(name), srt).unwrap();
    }
    // a player that loads .srt files next to the video
    let device = CONFIG.replace(
        r#"audio = [{ codec = "aac", max_channels = 2 }] }"#,
        r#"audio = [{ codec = "aac", max_channels = 2 }], subtitles = { soft = ["subrip", "mov_text"], sidecars = ["subrip"] } }"#,
    );
    let config = Config::parse(&device, &root).unwrap();
    let run = |c: &Config, name: &str| {
        run_video(c, &root.join(name), RunOptions::default(), |_| {})
            .unwrap()
            .remove(0)
            .1
    };
    let inode = |p: &str| std::fs::metadata(root.join(p)).unwrap().ino();

    // the video and its subtitle file are both linked
    assert_eq!(
        run(&config, "plays.mp4"),
        Outcome::LinkedWithSubtitles {
            output: root.join("out/plays.mp4"),
            subtitles: root.join("out/plays.en.srt")
        }
    );
    assert_eq!(inode("out/plays.mp4"), inode("plays.mp4"));
    assert_eq!(inode("out/plays.en.srt"), inode("plays.en.srt"));
    assert_eq!(run(&config, "plays.mp4"), Outcome::UpToDate);

    // a missing subtitle link is restored
    std::fs::remove_file(root.join("out/plays.en.srt")).unwrap();
    assert!(matches!(
        run(&config, "plays.mp4"),
        Outcome::LinkedWithSubtitles { .. }
    ));

    // removing the subtitle file removes its link
    std::fs::remove_file(root.join("plays.en.srt")).unwrap();
    assert_eq!(
        run(&config, "plays.mp4"),
        Outcome::Linked(root.join("out/plays.mp4"))
    );
    assert!(!root.join("out/plays.en.srt").exists());

    // a video that needs converting gets the subtitle inside, not next to it
    assert!(matches!(run(&config, "big.mkv"), Outcome::Converted { .. }));
    assert!(
        probe(&root.join("out/big.mp4"))
            .streams
            .iter()
            .any(|s| s.codec_name.as_deref() == Some("mov_text"))
    );
    assert!(!root.join("out/big.en.srt").exists());

    // with embed_into_original, embedding wins
    let embedding = Config::parse(
        &device.replace(
            "subtitles = { languages = [\"en\"] }",
            "subtitles = { languages = [\"en\"], embed_into_original = true }",
        ),
        &root,
    )
    .unwrap();
    assert!(matches!(
        run(&embedding, "embed.mp4"),
        Outcome::Embedded { .. }
    ));
    assert!(!root.join("embed.en.srt").exists());
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn styled_subtitles_keep_or_burn() {
    if !has_ffmpeg() {
        return;
    }
    let root = std::env::temp_dir().join(format!("makeplay-ass-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let ass = root.join("s.ass");
    std::fs::write(
        &ass,
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 320\nPlayResY: 240\n\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,0,2,10,10,10,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,{\\pos(160,40)}Sign\n",
    )
    .unwrap();
    let srt = root.join("s.srt");
    std::fs::write(&srt, "1\n00:00:00,000 --> 00:00:01,000\nHello\n").unwrap();
    // too big for the device, so both need converting; one has ASS, the other SRT
    let big = "-f lavfi -i testsrc2=s=1280x720:r=25:d=1 -f lavfi -i sine=d=1";
    for (name, sub) in [("styled.mkv", &ass), ("plain.mkv", &srt)] {
        ffmpeg(&format!(
            "{big} -i {} -map 0 -map 1 -map 2 -c:v libx264 -pix_fmt yuv420p -c:a aac -c:s {} -metadata:s:s:0 language=eng {}",
            sub.display(),
            if name == "styled.mkv" { "ass" } else { "srt" },
            root.join(name).display()
        ));
    }
    let device = CONFIG.replace(
        r#"audio = [{ codec = "aac", max_channels = 2 }] }"#,
        r#"audio = [{ codec = "aac", max_channels = 2 }], subtitles = { soft = ["subrip", "ass", "mov_text"] } }"#,
    );
    let run = |c: &Config, name: &str| {
        run_video(c, &root.join(name), RunOptions::default(), |_| {})
            .unwrap()
            .remove(0)
            .1
    };
    let codecs = |p: &str| -> Vec<String> {
        probe(&root.join(p))
            .streams
            .iter()
            .filter_map(|s| s.codec_name.clone())
            .collect()
    };

    // ASS stays ASS, in Matroska
    let config = Config::parse(&device, &root).unwrap();
    assert!(matches!(
        run(&config, "styled.mkv"),
        Outcome::Converted { .. }
    ));
    assert!(codecs("out/styled.mkv").contains(&"ass".to_string()));
    assert!(matches!(
        run(&config, "plain.mkv"),
        Outcome::Converted { .. }
    ));
    assert!(codecs("out/plain.mp4").contains(&"mov_text".to_string()));

    // burn_styled burns the ASS one in and leaves the SRT one soft
    std::fs::remove_dir_all(root.join("out")).unwrap();
    let burning = Config::parse(
        &device.replace(
            "subtitles = { languages = [\"en\"] }",
            "subtitles = { languages = [\"en\"], burn_styled = true }",
        ),
        &root,
    )
    .unwrap();
    assert!(matches!(
        run(&burning, "styled.mkv"),
        Outcome::Converted { .. }
    ));
    let burned = codecs("out/styled.mp4");
    assert!(
        !burned.iter().any(|c| c == "ass" || c == "mov_text"),
        "{burned:?}"
    );
    assert!(matches!(
        run(&burning, "plain.mkv"),
        Outcome::Converted { .. }
    ));
    assert!(codecs("out/plain.mp4").contains(&"mov_text".to_string()));

    // A new subtitle file in another language doesn't touch the burned output: it's
    // burned from the embedded track. The record catches up without converting again.
    let out = root.join("out/styled.mp4");
    let before = std::fs::metadata(&out).unwrap().modified().unwrap();
    std::fs::write(
        root.join("styled.fi.srt"),
        "1\n00:00:00,000 --> 00:00:01,000\nHei\n",
    )
    .unwrap();
    let styled = root.join("styled.mkv");
    let profile = &burning.profiles[0];
    assert_eq!(record(&burning, profile, &styled), Record::Todo("changed"));
    // status doesn't count it as work left
    let summary = makeplay::status::summarize(&burning).unwrap();
    assert_eq!(summary.profiles[0].todo.len(), 1);
    assert_eq!(
        summary.profiles[0].todo[0].1,
        "changed (subtitle files only, keeps its output)"
    );
    assert_eq!(summary.estimate.to_convert, 0);
    assert_eq!(run(&burning, "styled.mkv"), Outcome::UpToDate);
    assert_eq!(std::fs::metadata(&out).unwrap().modified().unwrap(), before);
    assert_eq!(record(&burning, profile, &styled), Record::Converted);
    assert_eq!(run(&burning, "styled.mkv"), Outcome::UpToDate);

    // burning a subtitle file: a change to that file means converting again
    let burn_all = Config::parse(
        &device.replace(
            "subtitles = { languages = [\"en\"] }",
            "subtitles = { languages = [\"en\"], burn = true }",
        ),
        &root,
    )
    .unwrap();
    ffmpeg(&format!(
        "{big} -map 0 -map 1 -c:v libx264 -pix_fmt yuv420p -c:a aac {}",
        root.join("side.mkv").display()
    ));
    let side_srt = root.join("side.en.srt");
    std::fs::write(&side_srt, "1\n00:00:00,000 --> 00:00:01,000\nOne\n").unwrap();
    assert!(matches!(
        run(&burn_all, "side.mkv"),
        Outcome::Converted { .. }
    ));
    // another language's file: unused, nothing to do
    std::fs::write(
        root.join("side.fi.srt"),
        "1\n00:00:00,000 --> 00:00:01,000\nYksi\n",
    )
    .unwrap();
    assert_eq!(run(&burn_all, "side.mkv"), Outcome::UpToDate);
    // the burned file itself
    std::fs::write(&side_srt, "1\n00:00:00,000 --> 00:00:01,000\nTwo\n").unwrap();
    assert!(matches!(
        run(&burn_all, "side.mkv"),
        Outcome::Converted { .. }
    ));
    std::fs::remove_dir_all(&root).unwrap();
}
