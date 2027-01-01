//! End-to-end: `makeplay watch` redoes videos whose output is gone before new ones, at
//! startup and when an output is deleted while it runs, and takes `makeplay prioritize`.
//! Skipped without ffmpeg.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

fn has_ffmpeg() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn ffmpeg(output: &Path) {
    let args = "-f lavfi -i testsrc2=s=1280x720:r=25:d=1 -f lavfi -i sine=d=1 -c:v libx264 -pix_fmt yuv420p -c:a aac";
    let ok = Command::new("ffmpeg")
        .args(["-v", "error", "-y"])
        .args(args.split_whitespace())
        .arg(output)
        .status()
        .unwrap()
        .success();
    assert!(ok);
}

fn makeplay(dir: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_makeplay"))
        .args(["-c", "makeplay.toml"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    (out.status.success(), text)
}

/// The next line mentioning `what`, skipping others, within a minute.
fn wait_for(lines: &mpsc::Receiver<String>, what: &str) -> String {
    loop {
        match lines.recv_timeout(Duration::from_secs(60)) {
            Ok(l) if l.contains(what) => return l,
            Ok(_) => {}
            Err(_) => panic!("no line with {what:?}"),
        }
    }
}

#[test]
fn gone_outputs_come_first() {
    if !has_ffmpeg() {
        eprintln!("ffmpeg not found, skipping");
        return;
    }
    let root = std::env::temp_dir().join(format!("makeplay-priority-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let lib = root.join("lib");
    let out = root.join("small"); // outside the library, as a Pi's folder usually is
    std::fs::create_dir_all(lib.join("show")).unwrap();
    std::fs::write(
        root.join("makeplay.toml"),
        format!(
            r#"library = "{}"
[profiles.small]
output_dir = "{}"
device = {{ containers = ["mp4"], video = [{{ codec = "h264", max_level = "3.0", max_bit_depth = 8, modes = [{{ max_width = 640, max_height = 480, max_fps = 30 }}] }}], audio = [{{ codec = "aac", max_channels = 2 }}] }}
encode = {{ crf = 35, preset = "ultrafast" }}
"#,
            lib.display(),
            out.display()
        ),
    )
    .unwrap();
    for e in ["a", "z"] {
        ffmpeg(&lib.join(format!("show/{e}.mkv")));
    }
    // a subtitle file, for prioritize later
    std::fs::write(
        lib.join("show/a.en.srt"),
        "1\n00:00:00,000 --> 00:00:01,000\nHi\n",
    )
    .unwrap();
    let (ok, log) = makeplay(&root, &["run"]);
    assert!(ok && log.contains("2 linked or converted"), "{log}");

    // paths relative to where you are (here the show's folder), as with a shell glob
    let out_of = |dir: &Path, args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_makeplay"))
            .args(["-c"])
            .arg(root.join("makeplay.toml"))
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        (
            o.status.success(),
            String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr),
        )
    };
    let (ok, log) = out_of(&lib.join("show"), &["plan", "a.mkv"]);
    assert!(
        ok && log.contains(&format!("{}", out.join("show/a.mp4").display())),
        "{log}"
    );
    let (ok, log) = out_of(&lib, &["plan", "show"]);
    assert!(ok && log.contains("2 videos"), "a folder: {log}");
    let (ok, log) = out_of(&root, &["plan", "makeplay.toml"]);
    assert!(!ok && log.contains("isn't in the library"), "{log}");

    // z's output deleted (watched, not yet redone) and a new video b: z comes first
    std::fs::remove_file(out.join("show/z.mp4")).unwrap();
    ffmpeg(&lib.join("show/b.mkv"));

    // prioritize: checked before anything is running
    let (ok, log) = makeplay(&root, &["prioritize", "/elsewhere/x.mkv"]);
    assert!(!ok && log.contains("isn't in the library"), "{log}");
    let (ok, log) = makeplay(&root, &["prioritize", "show/nothing.mkv"]);
    assert!(!ok, "{log}");
    std::fs::write(lib.join("notes.txt"), "").unwrap();
    let (ok, log) = makeplay(&root, &["prioritize", "notes.txt"]);
    assert!(!ok && log.contains("no videos given"), "{log}");
    std::fs::write(lib.join("show/gone.en.srt"), "").unwrap();
    let (ok, log) = makeplay(&root, &["prioritize", "show/gone.en.srt"]);
    assert!(
        !ok && log.contains("no video for this subtitle file"),
        "{log}"
    );

    let mut watch = Command::new(env!("CARGO_BIN_EXE_makeplay"))
        .args(["-c", "makeplay.toml", "watch", "--settle", "1"])
        .current_dir(&root)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let (tx, lines) = mpsc::channel();
    let stdout = watch.stdout.take().unwrap();
    std::thread::spawn(move || {
        for l in BufReader::new(stdout).lines().map_while(Result::ok) {
            let _ = tx.send(l);
        }
    });

    let first = wait_for(&lines, "show/");
    assert!(first.contains("show/z.mkv"), "z first: {first}");
    wait_for(&lines, "show/b.mkv: small");
    wait_for(&lines, "show/b.mkv: small converted");

    // while watching: a's output deleted, redone without waiting for a rescan
    std::fs::remove_file(out.join("show/a.mp4")).unwrap();
    wait_for(&lines, "show/a.mkv: small converted");
    assert!(out.join("show/a.mp4").exists());

    // prioritize (a folder, relative to the library): the running watch takes the file.
    // A shell glob like *a* also matches subtitle files: they stand for their video.
    let (ok, log) = makeplay(
        &root,
        &["prioritize", "show/a.mkv", "show/a.en.srt", "show"],
    );
    assert!(ok && log.matches("next: show/a.mkv").count() == 1, "{log}");
    let file = root.join("prioritize");
    for _ in 0..50 {
        if !file.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(!file.exists(), "taken");
    // kept until done; these are up to date, so done at once
    let kept = root.join("prioritized");
    for _ in 0..50 {
        if !kept.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(!kept.exists(), "all done");

    let _ = watch.kill();
    let _ = watch.wait();
    let _ = std::fs::remove_dir_all(&root);
}
