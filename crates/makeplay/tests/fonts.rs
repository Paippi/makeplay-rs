//! The font store (ADR-0016): an episode whose release forgot a font gets it from its
//! siblings; fonts still missing are recorded, and the episode is converted again once the
//! font can be found. Skipped without ffmpeg or libass.

use makeplay::config::Config;
use makeplay::run::{Outcome, Record, RunOptions, record, run_video};
use std::path::{Path, PathBuf};
use std::process::Command;

fn ok(cmd: &mut Command) -> bool {
    cmd.output().is_ok_and(|o| o.status.success())
}

fn has_libass() -> bool {
    Command::new("ffmpeg")
        .args(["-hide_banner", "-filters"])
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains(" subtitles "))
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/makeplay-test-bold.ttf")
}

/// A short video with styled subtitles in the bold "Makeplay Test" font, with or without
/// that font attached.
fn episode(path: &Path, ass: &Path, attach: bool) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-v",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=s=1280x720:r=25:d=1",
    ])
    .arg("-i")
    .arg(ass);
    if attach {
        cmd.arg("-attach")
            .arg(fixture())
            .args(["-metadata:s:t", "mimetype=font/ttf"]);
    }
    cmd.args([
        "-map", "0", "-map", "1", "-c:v", "libx264", "-pix_fmt", "yuv420p",
    ])
    .args(["-c:s", "ass", "-metadata:s:s:0", "language=eng"])
    .arg(path);
    assert!(ok(&mut cmd), "ffmpeg for {}", path.display());
}

#[test]
fn forgotten_fonts_come_from_siblings_or_are_recorded() {
    let has_fc = ok(Command::new("fc-scan").arg("--version"));
    if !ok(Command::new("ffmpeg").arg("-version")) || !has_libass() || !has_fc {
        eprintln!("ffmpeg with libass and fontconfig needed, skipping");
        return;
    }
    let root = std::env::temp_dir().join(format!("makeplay-fonts-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let lib = root.join("lib");
    let ass = root.join("s.ass");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        &ass,
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 320\nPlayResY: 240\n\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Makeplay Test,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,-1,0,0,0,100,100,0,0,1,1,0,2,10,10,10,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Hello there\n",
    )
    .unwrap();
    // one season: E01 attaches the font, E02 forgot it; another show has no copy at all
    episode(&lib.join("tv/Show/Season 1/Show - S01E01.mkv"), &ass, true);
    episode(&lib.join("tv/Show/Season 1/Show - S01E02.mkv"), &ass, false);
    episode(
        &lib.join("tv/Other/Season 1/Other - S01E01.mkv"),
        &ass,
        false,
    );
    std::fs::write(
        root.join("makeplay.toml"),
        r#"library = "lib"
[profiles.small]
output_dir = "../out"
device = { containers = ["mp4", "mkv"], video = [{ codec = "h264", max_level = "3.0", max_bit_depth = 8, modes = [{ max_width = 640, max_height = 480, max_fps = 30 }] }], audio = [] }
subtitles = { languages = ["en"], burn_styled = true }
encode = { crf = 35, preset = "ultrafast" }
"#,
    )
    .unwrap();
    let config = Config::parse(
        &std::fs::read_to_string(root.join("makeplay.toml")).unwrap(),
        &root,
    )
    .unwrap();
    let run = |rel: &str| {
        run_video(&config, &lib.join(rel), RunOptions::default(), |_| {})
            .unwrap()
            .remove(0)
            .1
    };
    let missing = |o: &Outcome| match o {
        Outcome::Converted { missing_fonts, .. } => missing_fonts.clone(),
        other => panic!("not converted: {other:?}"),
    };

    // the forgotten font comes from the episode next to it
    let out = run("tv/Show/Season 1/Show - S01E02.mkv");
    assert_eq!(missing(&out), Vec::<String>::new());
    let store = root.join("font-store");
    let stored: Vec<_> = std::fs::read_dir(&store)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".ttf"))
        .collect();
    assert_eq!(stored.len(), 1, "one font, kept once: {stored:?}");

    // no sibling has it: converted anyway, the missing font recorded
    let other = "tv/Other/Season 1/Other - S01E01.mkv";
    assert_eq!(missing(&run(other)), ["Makeplay Test"]);
    let profile = &config.profiles[0];
    assert_eq!(
        record(&config, profile, &lib.join(other)),
        Record::MissingFonts(vec!["Makeplay Test".into()])
    );
    assert_eq!(run(other), Outcome::UpToDate);
    let status = makeplay::status::summarize(&config).unwrap();
    assert_eq!(
        status.profiles[0].missing_fonts,
        [(other.to_string(), vec!["Makeplay Test".to_string()])]
    );
    let text = makeplay::status::render(&status, false, false, true);
    assert!(
        text.contains("fonts missing   1\n    tv/Other/Season 1/Other - S01E01.mkv: Makeplay Test"),
        "{text}"
    );

    // put the font in your own folder: status sees it, and the next run converts again
    std::fs::create_dir_all(root.join("fonts")).unwrap();
    std::fs::copy(fixture(), root.join("fonts/makeplay-test-bold.ttf")).unwrap();
    let status = makeplay::status::summarize(&config).unwrap();
    assert!(
        status.profiles[0]
            .todo
            .contains(&(other.to_string(), "missing fonts found".to_string())),
        "{:?}",
        status.profiles[0].todo
    );
    assert_eq!(missing(&run(other)), Vec::<String>::new());
    assert_eq!(
        record(&config, profile, &lib.join(other)),
        Record::Converted
    );
    assert_eq!(run(other), Outcome::UpToDate);
    std::fs::remove_dir_all(&root).unwrap();
}
