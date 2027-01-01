//! End-to-end: outputs of deleted and renamed videos are removed, by `makeplay prune` and
//! by `makeplay watch` as it happens. Skipped without ffmpeg.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn has_ffmpeg() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn ffmpeg(args: &str, output: &Path) {
    let ok = Command::new("ffmpeg")
        .args(["-v", "error", "-y"])
        .args(args.split_whitespace())
        .arg(output)
        .status()
        .unwrap()
        .success();
    assert!(ok, "ffmpeg {args}");
}

fn makeplay(dir: &Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_makeplay"))
        .args(["-c", "makeplay.toml"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
}

#[test]
fn outputs_of_gone_videos_are_removed() {
    if !has_ffmpeg() {
        eprintln!("ffmpeg not found, skipping");
        return;
    }
    let root = std::env::temp_dir().join(format!("makeplay-prune-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let lib = root.join("lib");
    std::fs::create_dir_all(lib.join("show/S01")).unwrap();
    std::fs::write(
        root.join("makeplay.toml"),
        r#"library = "lib"
# the big videos are converted for "small"; Kodi plays everything, with subtitle files
[profiles.small]
output_dir = "out"
device = { containers = ["mp4"], video = [{ codec = "h264", max_level = "3.0", max_bit_depth = 8, modes = [{ max_width = 640, max_height = 480, max_fps = 30 }] }], audio = [{ codec = "aac", max_channels = 2 }] }
encode = { crf = 35, preset = "ultrafast" }

[profiles.kodi]
output_dir = "kodi"
device = "raspberry-pi-3+kodi"
subtitles = { languages = ["en"] }
"#,
    )
    .unwrap();
    let small = "-f lavfi -i testsrc2=s=320x240:r=25:d=1 -f lavfi -i sine=d=1 -c:v libx264 -profile:v baseline -pix_fmt yuv420p -c:a aac";
    let big = "-f lavfi -i testsrc2=s=1280x720:r=25:d=1 -f lavfi -i sine=d=1 -c:v libx264 -pix_fmt yuv420p -c:a aac";
    let p = |n: &str| lib.join(n);
    for e in ["e1 720p", "e2 720p"] {
        ffmpeg(big, &p(&format!("show/S01/{e}.mkv")));
    }
    ffmpeg(small, &p("plays.mp4"));
    ffmpeg(small, &p("old.mp4"));
    std::fs::write(
        lib.join("plays.en.srt"),
        "1\n00:00:00,000 --> 00:00:01,000\nHi\n",
    )
    .unwrap();
    // relative library path: conversions run in their own working directory
    let log = makeplay(&root, &["run"]);
    assert!(log.contains("4 videos: 8 linked or converted"), "{log}");
    let out = |n: &str| lib.join("out").join(n);
    let kodi = |n: &str| lib.join("kodi").join(n);
    for f in [
        out("show/S01/e1 720p.mp4"),
        out("show/S01/e2 720p.mp4"),
        out("plays.mp4"),
        kodi("plays.mp4"),
        kodi("plays.en.srt"),
        out("old.mp4"),
    ] {
        assert!(f.exists(), "{}", f.display());
    }

    // a subtitle file in another language next to a linked video: nothing to convert
    std::fs::write(
        lib.join("plays.fi.srt"),
        "1\n00:00:00,000 --> 00:00:01,000\nMoi\n",
    )
    .unwrap();
    let log = makeplay(&root, &["status", "--todo"]);
    assert!(
        log.contains("plays.mp4: changed (subtitle files only, keeps its output)"),
        "{log}"
    );
    makeplay(&root, &["run"]);
    std::fs::remove_file(lib.join("plays.fi.srt")).unwrap();
    makeplay(&root, &["run"]);

    // makeplay prune: a deleted video
    std::fs::remove_file(lib.join("old.mp4")).unwrap();
    let log = makeplay(&root, &["prune", "--dry-run"]);
    assert!(
        log.contains("old.mp4 is gone: would remove out/old.mp4"),
        "{log}"
    );
    assert!(out("old.mp4").exists());
    let log = makeplay(&root, &["prune"]);
    assert!(
        log.contains("removed 2 outputs of videos that are gone"),
        "{log}"
    );
    assert!(!out("old.mp4").exists() && !kodi("old.mp4").exists());

    // makeplay watch: an upgrade (old file replaced by one under a new name), and a
    // linked video with its subtitles renamed
    let mut watch = Command::new(env!("CARGO_BIN_EXE_makeplay"))
        .args(["-c", "makeplay.toml", "watch", "--settle", "1"])
        .current_dir(&root)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_secs(2));
    ffmpeg(big, &p("show/S01/.tmp.mkv"));
    std::fs::rename(
        lib.join("show/S01/.tmp.mkv"),
        lib.join("show/S01/e1 1080p.mkv"),
    )
    .unwrap();
    std::fs::remove_file(lib.join("show/S01/e1 720p.mkv")).unwrap();
    std::fs::rename(lib.join("plays.mp4"), lib.join("renamed.mp4")).unwrap();
    std::fs::rename(lib.join("plays.en.srt"), lib.join("renamed.en.srt")).unwrap();

    let started = Instant::now();
    let done = || {
        out("show/S01/e1 1080p.mp4").exists()
            && !out("show/S01/e1 720p.mp4").exists()
            && kodi("renamed.mp4").exists()
            && kodi("renamed.en.srt").exists()
            && !kodi("plays.mp4").exists()
            && !kodi("plays.en.srt").exists()
            && !out("plays.mp4").exists()
    };
    while !done() {
        assert!(started.elapsed() < Duration::from_secs(60), "timed out");
        std::thread::sleep(Duration::from_millis(200));
    }
    let _ = watch.kill();
    let _ = watch.wait();
    assert!(out("show/S01/e2 720p.mp4").exists(), "untouched");
    assert!(!kodi(".makeplay/plays.mp4.json").exists());
    assert!(!out(".makeplay/show/S01/e1 720p.mkv.json").exists());

    // a whole show deleted: its folders go too
    std::fs::remove_dir_all(lib.join("show")).unwrap();
    makeplay(&root, &["prune"]);
    for o in ["out", "kodi"] {
        assert!(!lib.join(o).join("show").exists());
        assert!(!lib.join(o).join(".makeplay/show").exists());
    }
    std::fs::remove_dir_all(&root).unwrap();
}
