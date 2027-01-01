//! Where makeplay finds its configuration.

use std::path::Path;
use std::process::Command;

fn makeplay(dir: &Path, home: &Path, xdg: Option<&Path>, args: &[&str]) -> String {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_makeplay"));
    cmd.args(args)
        .current_dir(dir)
        .env("HOME", home)
        .env_remove("MAKEPLAY_CONFIG")
        .env_remove("XDG_CONFIG_HOME");
    if let Some(x) = xdg {
        cmd.env("XDG_CONFIG_HOME", x);
    }
    let out = cmd.output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
}

fn config(path: &Path, library: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        path,
        format!(
            "library = \"{library}\"\n[profiles.p]\ndevice = \"raspberry-pi-3+kodi\"\noutput_dir = \"out\"\n"
        ),
    )
    .unwrap();
}

#[test]
fn the_config_is_found() {
    let root = std::env::temp_dir().join(format!("makeplay-cli-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (home, elsewhere, project) = (
        root.join("home"),
        root.join("elsewhere"),
        root.join("project"),
    );
    for d in [&home, &elsewhere, &project, &root.join("lib-home")] {
        std::fs::create_dir_all(d).unwrap();
    }
    let lib = |n: &str| root.join(n).display().to_string();

    // nothing anywhere: the error names the user's config file
    let out = makeplay(&elsewhere, &home, None, &["prune", "--dry-run"]);
    assert!(out.contains(".config/makeplay/makeplay.toml"), "{out}");

    // ~/.config/makeplay/makeplay.toml
    config(
        &home.join(".config/makeplay/makeplay.toml"),
        &lib("lib-home"),
    );
    let out = makeplay(&elsewhere, &home, None, &["prune", "--dry-run"]);
    assert!(
        out.contains("not removing outputs: the library is missing or empty"),
        "{out}"
    );

    // $XDG_CONFIG_HOME wins over ~/.config
    let xdg = root.join("xdg");
    config(
        &xdg.join("makeplay/makeplay.toml"),
        "/nonexistent-xdg-library",
    );
    let out = makeplay(&elsewhere, &home, Some(&xdg), &["plan"]);
    assert!(out.contains("nonexistent-xdg-library"), "{out}");

    // ./makeplay.toml wins over both
    config(&project.join("makeplay.toml"), "/nonexistent-local-library");
    let out = makeplay(&project, &home, Some(&xdg), &["plan"]);
    assert!(out.contains("nonexistent-local-library"), "{out}");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn history_is_imported_from_the_journal() {
    let has_ffmpeg = Command::new("ffmpeg").arg("-version").output().is_ok();
    if !has_ffmpeg {
        return;
    }
    let root = std::env::temp_dir().join(format!("makeplay-import-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let lib = root.join("lib");
    std::fs::create_dir_all(lib.join("tv")).unwrap();
    std::fs::create_dir_all(root.join("out/tv")).unwrap();
    let make = |path: &Path, size: &str| {
        let ok = Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!("testsrc2=s={size}:r=25:d=3"))
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
            .arg(path)
            .status()
            .unwrap()
            .success();
        assert!(ok);
    };
    make(&lib.join("tv/a.mkv"), "1280x720");
    make(&root.join("out/tv/a.mp4"), "640x360");
    std::fs::write(
        root.join("makeplay.toml"),
        "library = \"lib\"\n[profiles.small]\noutput_dir = \"../out\"\ndevice = { containers = [\"mp4\"], video = [{ codec = \"h264\", max_level = \"3.0\", max_bit_depth = 8, modes = [{ max_width = 640, max_height = 480, max_fps = 30 }] }], audio = [] }\n",
    )
    .unwrap();
    let out = root.join("out/tv/a.mp4").display().to_string();
    let journal = format!(
        "-- Boot 1 --\n\
         1766862000.5 host makeplay[1]: [1/2] tv/a.mkv: small transcode ...\n\
         1766862858.5 host makeplay[1]: [1/2] tv/a.mkv: small converted in 3m 0s -> {out}\n\
         1766869999.5 host makeplay[1]: tv/gone.mkv: small converted on pc in 2h 10m -> /nonexistent/gone.mp4\n\
         1766870500.5 host makeplay[1]: tv/a.mkv: small converted on pc in 1m 0s -> /nonexistent/redone.mp4\n\
         1766871000.5 host makeplay[1]: [5/9] tv/a.mkv: small subtitles updated in 2m 0s -> {out}\n"
    );
    let import = || {
        let mut child = Command::new(env!("CARGO_BIN_EXE_makeplay"))
            .args(["-c", "makeplay.toml", "history", "import"])
            .current_dir(&root)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(journal.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let first = import();
    // the redone one's output is gone, but its video is there to measure
    assert!(first.contains("added 3 entries"), "{first}");
    assert!(
        first.contains("1 skipped: output and video gone"),
        "{first}"
    );
    // a conversion the service records meanwhile is kept
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(root.join("history.jsonl"))
            .unwrap();
        writeln!(
            f,
            r#"{{"finished":1766900000,"video":"tv/new.mkv","profile":"small","worker":"pc","duration":1.0,"secs":1.0,"kind":null}}"#
        )
        .unwrap();
    }
    // importing again adds nothing
    let again = import();
    assert!(
        again.contains("added 0 entries") && again.contains("3 already there"),
        "{again}"
    );
    let history = std::fs::read_to_string(root.join("history.jsonl")).unwrap();
    assert!(history.contains("tv/new.mkv"), "{history}");
    let e: serde_json::Value = serde_json::from_str(history.lines().next().unwrap()).unwrap();
    assert_eq!(e["finished"], 1_766_862_858u64);
    assert_eq!(e["worker"], "here");
    assert_eq!(e["secs"], 180.0);
    assert!((e["duration"].as_f64().unwrap() - 3.0).abs() < 0.1, "{e}");
    assert_eq!(e["kind"]["height"], 720);
    // measured from the video
    let redone: serde_json::Value = serde_json::from_str(history.lines().nth(1).unwrap()).unwrap();
    assert_eq!(redone["worker"], "pc");
    assert!(
        (redone["duration"].as_f64().unwrap() - 3.0).abs() < 0.1,
        "{redone}"
    );
    // a subtitle update: its time, marked as such
    let subtitles: serde_json::Value =
        serde_json::from_str(history.lines().nth(2).unwrap()).unwrap();
    assert_eq!(subtitles["task"], "subtitles");
    assert_eq!(subtitles["secs"], 120.0);
    assert_eq!(subtitles["kind"], serde_json::Value::Null);
    std::fs::remove_dir_all(&root).unwrap();
}
