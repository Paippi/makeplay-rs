//! End-to-end: `makeplay watch` as a coordinator that doesn't convert itself, and a
//! `makeplay worker` doing every conversion over HTTP. Skipped without ffmpeg.

use canplay::Probe;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn ffmpeg(args: &[&str]) {
    let ok = Command::new("ffmpeg")
        .args(["-v", "error", "-y"])
        .args(args)
        .status()
        .unwrap()
        .success();
    assert!(ok, "ffmpeg {args:?}");
}

fn has_ffmpeg() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success())
}

/// A free local port.
fn port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Run makeplay, collecting its output lines.
struct Running {
    child: Child,
    lines: Arc<Mutex<Vec<String>>>,
}

impl Running {
    fn start(args: &[&str], dir: &Path) -> Self {
        Self::start_with(args, dir, &[])
    }

    fn start_with(args: &[&str], dir: &Path, env: &[(&str, &Path)]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_makeplay"))
            .args(args)
            .envs(env.iter().copied())
            .current_dir(dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let lines = Arc::new(Mutex::new(Vec::new()));
        for stream in [
            Box::new(child.stdout.take().unwrap()) as Box<dyn std::io::Read + Send>,
            Box::new(child.stderr.take().unwrap()),
        ] {
            let lines = Arc::clone(&lines);
            std::thread::spawn(move || {
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    lines.lock().unwrap().push(line);
                }
            });
        }
        Self { child, lines }
    }

    fn output(&self) -> String {
        self.lines.lock().unwrap().join("\n")
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn streams(p: &Path) -> Vec<(String, Option<u32>)> {
    Probe::run(p)
        .unwrap()
        .streams
        .iter()
        .map(|s| (s.codec_name.clone().unwrap_or_default(), s.width))
        .collect()
}

#[test]
fn a_worker_converts_for_the_coordinator() {
    if !has_ffmpeg() {
        eprintln!("ffmpeg not found, skipping");
        return;
    }
    let root = std::env::temp_dir().join(format!("makeplay-workers-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let lib = root.join("lib");
    std::fs::create_dir_all(lib.join("shows")).unwrap();
    let p = |name: &str| lib.join(name).display().to_string();
    let big = [
        "-f",
        "lavfi",
        "-i",
        "testsrc2=s=1280x720:r=25:d=1",
        "-f",
        "lavfi",
        "-i",
        "sine=d=1",
    ];

    // too big: downscale
    let out = p("shows/big file.mkv");
    let mut args = big.to_vec();
    args.extend([
        "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac", &out,
    ]);
    ffmpeg(&args);

    // too big, with a sidecar: burned in for "small", soft for "soft"
    let out = p("subs.mkv");
    let mut args = big.to_vec();
    args.extend([
        "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac", &out,
    ]);
    ffmpeg(&args);
    std::fs::write(
        lib.join("subs.en.srt"),
        "1\n00:00:00,000 --> 00:00:01,000\nHello\n",
    )
    .unwrap();

    // styled subtitles with an attached font: burned in, with the font
    let ass = root.join("s.ass");
    std::fs::write(
        &ass,
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 320\nPlayResY: 240\n\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Test Font,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,0,2,10,10,10,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,{\\pos(160,40)}Sign\n",
    )
    .unwrap();
    let font = root.join("font.ttf");
    std::fs::write(&font, b"not really a font").unwrap();
    let (ass, font, out) = (
        ass.display().to_string(),
        font.display().to_string(),
        p("styled.mkv"),
    );
    let mut args = big.to_vec();
    args.extend([
        "-i",
        &ass,
        "-attach",
        &font,
        "-metadata:s:t",
        "mimetype=font/ttf",
        "-map",
        "0",
        "-map",
        "1",
        "-map",
        "2",
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        "-c:s",
        "ass",
        "-metadata:s:s:0",
        "language=eng",
        &out,
    ]);
    ffmpeg(&args);

    std::fs::write(root.join("token"), "0123456789abcdef0123\n").unwrap();
    let port = port();
    let device = r#"{ containers = ["mp4", "mkv"], video = [{ codec = "h264", max_level = "3.0", max_bit_depth = 8, modes = [{ max_width = 640, max_height = 480, max_fps = 30 }] }], audio = [{ codec = "aac", max_channels = 2 }] }"#;
    let soft = device.replace(
        r#"max_channels = 2 }] }"#,
        r#"max_channels = 2 }], subtitles = { soft = ["subrip"] } }"#,
    );
    std::fs::write(
        root.join("makeplay.toml"),
        format!(
            r#"library = "lib"

[coordinator]
listen = "127.0.0.1:{port}"
token_file = "token"
local_jobs = 0

[profiles.small]
output_dir = "small"
device = {device}
subtitles = {{ languages = ["en"], burn_styled = true }}
encode = {{ crf = 35, preset = "ultrafast" }}

[profiles.soft]
output_dir = "soft"
device = {soft}
subtitles = {{ languages = ["en"] }}
encode = {{ crf = 35, preset = "ultrafast", container = "mkv" }}
"#
        ),
    )
    .unwrap();

    let coordinator = Running::start(&["-c", "makeplay.toml", "watch"], &root);
    let server = format!("http://127.0.0.1:{port}");
    let worker = Running::start(
        &[
            "worker",
            "--server",
            &server,
            "--token-file",
            "token",
            "--name",
            "pc",
        ],
        &root,
    );

    let expected: Vec<PathBuf> = [
        "small/shows/big file.mp4",
        "soft/shows/big file.mkv",
        "small/subs.mp4",
        "soft/subs.mkv",
        "small/styled.mp4",
        "soft/styled.mkv",
    ]
    .iter()
    .map(|f| lib.join(f))
    .collect();
    let started = Instant::now();
    let mut coordinator = coordinator;
    while !expected.iter().all(|f| f.exists()) {
        assert!(
            started.elapsed() < Duration::from_secs(120)
                && coordinator.child.try_wait().unwrap().is_none(),
            "timed out\ncoordinator:\n{}\nworker:\n{}",
            coordinator.output(),
            worker.output()
        );
        std::thread::sleep(Duration::from_millis(200));
    }

    let log = coordinator.output();
    eprintln!("coordinator:\n{log}\nworker:\n{}", worker.output());
    assert_eq!(
        log.matches("converted on pc").count(),
        6,
        "coordinator:\n{log}\nworker:\n{}",
        worker.output()
    );
    for f in &expected {
        let s = streams(f);
        assert!(
            s.iter()
                .any(|(c, w)| c == "h264" && w.is_some_and(|w| w <= 640)),
            "{}: {s:?}",
            f.display()
        );
    }
    // the attached "font" isn't one, so libass drew the text with another font
    assert!(
        log.contains("styled.mkv: small: on pc: \"Test Font\" was drawn with"),
        "{log}"
    );
    // burned in for the small device, soft for the other
    let codecs =
        |f: &str| -> Vec<String> { streams(&lib.join(f)).into_iter().map(|(c, _)| c).collect() };
    assert!(!codecs("small/subs.mp4").iter().any(|c| c == "mov_text"));
    assert!(codecs("soft/subs.mkv").iter().any(|c| c == "subrip"));
    assert!(!codecs("small/styled.mp4").iter().any(|c| c == "ass"));
    // no partial files or worker leftovers
    let partials = walk(&lib)
        .into_iter()
        .filter(|f| f.to_string_lossy().ends_with(".partial"))
        .count();
    assert_eq!(partials, 0);

    // a wrong token is refused
    std::fs::write(root.join("bad"), "fedcba9876543210fedc\n").unwrap();
    let mut bad = Running::start(
        &["worker", "--server", &server, "--token-file", "bad"],
        &root,
    );
    let status = bad.child.wait().unwrap();
    assert!(!status.success());
    assert!(
        bad.output().contains("rejected the token"),
        "{}",
        bad.output()
    );

    // connections are logged, and a stopped worker says goodbye
    assert!(coordinator.output().contains("worker pc connected"));
    let mut worker = worker;
    let pid = worker.child.id().to_string();
    Command::new("kill").args(["-TERM", &pid]).status().unwrap();
    assert!(worker.child.wait().unwrap().success());
    let started = Instant::now();
    while !coordinator.output().contains("worker pc disconnected") {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{}",
            coordinator.output()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    drop((worker, coordinator));
    std::fs::remove_dir_all(&root).unwrap();
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(walk(&p));
        } else {
            out.push(p);
        }
    }
    out
}

#[test]
fn fonts_and_subtitles_are_read_over_http() {
    use makeplay::job::{Job, JobSpec, dump_fonts};
    use makeplay::pool::Pool;
    if !has_ffmpeg() {
        return;
    }
    let root = std::env::temp_dir().join(format!("makeplay-http-fonts-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    for (name, content) in [("a.ttf", "one"), ("b.ttf", "two")] {
        std::fs::write(root.join(name), content).unwrap();
    }
    std::fs::write(
        root.join("s.srt"),
        "1\n00:00:00,000 --> 00:00:01,000\nHello\n",
    )
    .unwrap();
    let video = root.join("v.mkv");
    let ok = Command::new("ffmpeg")
        .current_dir(&root)
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=d=1:s=64x64",
        ])
        .args(["-i", "s.srt", "-attach", "a.ttf", "-attach", "b.ttf"])
        .args([
            "-metadata:s:t",
            "mimetype=font/ttf",
            "-c:v",
            "mpeg4",
            "-c:s",
            "ass",
        ])
        .arg(&video)
        .status()
        .unwrap()
        .success();
    assert!(ok);

    let port = port();
    let token = "0123456789abcdef0123".to_string();
    let pool = Arc::new(Pool::new(|_| {}));
    makeplay::coordinator::start(
        &format!("127.0.0.1:{port}"),
        token.clone(),
        Arc::clone(&pool),
    )
    .unwrap();
    let p = Arc::clone(&pool);
    let work = root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let job = Job {
        spec: JobSpec {
            args: vec![],
            inputs: vec!["v.mkv".into()],
            files: vec![],
            prepare: vec![],
            output_ext: "mkv".into(),
            label: "v".into(),
            duration: None,
        },
        inputs: vec![video.clone()],
        work: work.clone(),
        output: root.join("out.mkv"),
        finish: None,
    };
    std::thread::spawn(move || p.convert(job));
    let offer = loop {
        if let Some(o) = pool.worker_next("t", &[], Duration::from_secs(1)) {
            break o;
        }
    };
    let url = format!(
        "http://127.0.0.1:{port}/v1/leases/{}/inputs/0/v.mkv",
        offer.lease
    );
    let options = vec![
        "-headers".to_string(),
        format!("Authorization: Bearer {token}\r\n"),
    ];
    let fonts = root.join("fonts");
    dump_fonts(&url, &options, &fonts).unwrap();
    let mut found: Vec<String> = std::fs::read_dir(&fonts)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    found.sort();
    assert_eq!(found, ["0-a.ttf", "1-b.ttf"]);
    assert_eq!(
        std::fs::read_to_string(fonts.join("1-b.ttf")).unwrap(),
        "two"
    );

    // the subtitle track, extracted over HTTP as a worker's prepare step does
    let ok = Command::new("ffmpeg")
        .args(["-v", "error", "-y"])
        .args(&options)
        .args(["-i", &url, "-map", "0:1", "-c:s", "ass"])
        .arg(root.join("s.ass"))
        .status()
        .unwrap()
        .success();
    assert!(ok);
    assert!(
        std::fs::read_to_string(root.join("s.ass"))
            .unwrap()
            .contains("Hello")
    );

    // without the token: refused
    assert!(dump_fonts(&url, &[], &root.join("nofonts")).is_err());
    pool.worker_release(offer.lease);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_worker_carries_on_through_a_coordinator_restart() {
    if !has_ffmpeg() {
        return;
    }
    let root = std::env::temp_dir().join(format!("makeplay-restart-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let lib = root.join("lib");
    std::fs::create_dir_all(&lib).unwrap();
    // long enough to restart the coordinator while the worker converts it
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=s=1280x720:r=25:d=60",
        "-f",
        "lavfi",
        "-i",
        "sine=d=60",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        &lib.join("long.mkv").display().to_string(),
    ]);
    std::fs::write(root.join("token"), "0123456789abcdef0123\n").unwrap();
    let port = port();
    std::fs::write(
        root.join("makeplay.toml"),
        format!(
            r#"library = "lib"

[coordinator]
listen = "127.0.0.1:{port}"
token_file = "token"
local_jobs = 0

[profiles.small]
output_dir = "small"
device = {{ containers = ["mp4"], video = [{{ codec = "h264", max_level = "3.0", max_bit_depth = 8, modes = [{{ max_width = 640, max_height = 480, max_fps = 30 }}] }}], audio = [{{ codec = "aac", max_channels = 2 }}] }}
encode = {{ crf = 30, preset = "slower" }}
"#
        ),
    )
    .unwrap();

    let coordinator = Running::start(&["-c", "makeplay.toml", "watch"], &root);
    let server = format!("http://127.0.0.1:{port}");
    let worker = Running::start(
        &[
            "worker",
            "--server",
            &server,
            "--token-file",
            "token",
            "--name",
            "pc",
        ],
        &root,
    );
    let wait_for = |what: &dyn Fn() -> bool, secs: u64, context: &dyn Fn() -> String| {
        let started = Instant::now();
        while !what() {
            assert!(
                started.elapsed() < Duration::from_secs(secs),
                "{}",
                context()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    wait_for(
        &|| worker.output().contains("converting long.mkv"),
        30,
        &|| worker.output(),
    );
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(
        std::fs::read_dir(root.join("worker-jobs")).unwrap().count(),
        1
    );

    // restart the coordinator in the middle of the conversion
    let first = coordinator.output();
    drop(coordinator);
    // longer than a heartbeat, so the worker notices; FFmpeg waits for its input
    std::thread::sleep(Duration::from_secs(12));
    let coordinator = Running::start(&["-c", "makeplay.toml", "watch"], &root);

    let output = lib.join("small/long.mp4");
    wait_for(&|| output.exists(), 120, &|| {
        format!(
            "coordinator before:\n{first}\nafter:\n{}\nworker:\n{}",
            coordinator.output(),
            worker.output()
        )
    });
    let log = coordinator.output();
    let w = worker.output();
    assert!(log.contains("still converting it"), "{log}");
    assert!(
        log.contains("continuing on pc") || log.contains("finished after a restart"),
        "{log}"
    );
    assert!(!w.contains("took") && !w.contains("FAILED"), "{w}");
    assert_eq!(w.matches("converting long.mkv").count(), 1, "{w}");
    assert!(w.contains("the coordinator is back; carrying on"), "{w}");
    // recorded as done, and not converted again
    std::thread::sleep(Duration::from_secs(1));
    assert!(lib.join("small/.makeplay/long.mkv.json").exists());
    assert_eq!(
        std::fs::read_dir(root.join("worker-jobs")).unwrap().count(),
        0
    );
    eprintln!("coordinator before:\n{first}\nafter:\n{log}\nworker:\n{w}");
    drop((worker, coordinator));
    std::fs::remove_dir_all(&root).unwrap();
}

/// The evening of duplicate conversions (0.2.5–0.2.8): a prioritized video whose worker
/// carries on through a coordinator restart, while a subtitle file it doesn't use
/// arrives, and a second worker is free. It's converted once, by the first worker.
#[test]
fn a_restart_doesnt_convert_a_video_twice() {
    if !has_ffmpeg() {
        return;
    }
    let root = std::env::temp_dir().join(format!("makeplay-twice-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let lib = root.join("lib");
    std::fs::create_dir_all(&lib).unwrap();
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=s=1280x720:r=25:d=60",
        "-f",
        "lavfi",
        "-i",
        "sine=d=60",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        &lib.join("long.mkv").display().to_string(),
    ]);
    std::fs::write(root.join("token"), "0123456789abcdef0123\n").unwrap();
    let port = port();
    std::fs::write(
        root.join("makeplay.toml"),
        format!(
            r#"library = "lib"

[coordinator]
listen = "127.0.0.1:{port}"
token_file = "token"
local_jobs = 0

[profiles.small]
output_dir = "small"
device = {{ containers = ["mp4"], video = [{{ codec = "h264", max_level = "3.0", max_bit_depth = 8, modes = [{{ max_width = 640, max_height = 480, max_fps = 30 }}] }}], audio = [{{ codec = "aac", max_channels = 2 }}] }}
encode = {{ crf = 30, preset = "slower" }}
"#
        ),
    )
    .unwrap();

    let coordinator = Running::start(&["-c", "makeplay.toml", "watch"], &root);
    let server = format!("http://127.0.0.1:{port}");
    let worker = |name: &str| {
        Running::start(
            &[
                "worker",
                "--server",
                &server,
                "--token-file",
                "token",
                "--name",
                name,
            ],
            &root,
        )
    };
    let pc = worker("pc");
    let wait_for = |what: &dyn Fn() -> bool, secs: u64, context: &dyn Fn() -> String| {
        let started = Instant::now();
        while !what() {
            assert!(
                started.elapsed() < Duration::from_secs(secs),
                "{}",
                context()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    wait_for(&|| pc.output().contains("converting long.mkv"), 30, &|| {
        pc.output()
    });
    // asked for (so it's first after a restart, and found by the scan too), and a
    // subtitle file it doesn't use arrives: after the restart its run is other work
    let asked = Command::new(env!("CARGO_BIN_EXE_makeplay"))
        .args(["-c", "makeplay.toml", "prioritize", "lib/long.mkv"])
        .current_dir(&root)
        .status()
        .unwrap();
    assert!(asked.success());
    std::thread::sleep(Duration::from_secs(2));
    std::fs::write(
        lib.join("long.fi.srt"),
        "1\n00:00:00,000 --> 00:00:01,000\nMoi\n",
    )
    .unwrap();

    drop(coordinator);
    let coordinator = Running::start(&["-c", "makeplay.toml", "watch"], &root);
    // a second worker, free the whole time
    let server_worker = worker("server");

    let output = lib.join("small/long.mp4");
    let context = || {
        format!(
            "coordinator:\n{}\npc:\n{}\nserver:\n{}",
            coordinator.output(),
            pc.output(),
            server_worker.output()
        )
    };
    wait_for(&|| output.exists(), 120, &context);
    // the run decides again once the pc's job has made the output
    let state = lib.join("small/.makeplay/long.mkv.json");
    wait_for(
        &|| std::fs::read_to_string(&state).is_ok_and(|s| s.contains("long.fi.srt")),
        30,
        &context,
    );
    let log = coordinator.output();
    assert_eq!(
        log.matches("long.mkv: small transcode").count(),
        1,
        "one run after the restart: {}",
        context()
    );
    assert!(
        !server_worker.output().contains("converting long.mkv"),
        "{}",
        context()
    );
    assert_eq!(
        pc.output().matches("converting long.mkv").count(),
        1,
        "{}",
        context()
    );
    drop((pc, server_worker, coordinator));
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn burning_goes_to_workers_with_fonts() {
    if !has_ffmpeg() {
        return;
    }
    let root = std::env::temp_dir().join(format!("makeplay-lacks-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let lib = root.join("lib");
    std::fs::create_dir_all(&lib).unwrap();
    for name in ["a", "b", "c"] {
        ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=1280x720:r=25:d=2",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            &lib.join(format!("{name}.mkv")).display().to_string(),
        ]);
        std::fs::write(
            lib.join(format!("{name}.en.srt")),
            "1\n00:00:00,000 --> 00:00:01,000\nHello\n",
        )
        .unwrap();
    }
    // a fontconfig without fonts
    let bare = root.join("fonts.conf");
    std::fs::write(
        &bare,
        format!(
            "<?xml version=\"1.0\"?>\n<fontconfig><cachedir>{}</cachedir></fontconfig>\n",
            root.join("fc-cache").display()
        ),
    )
    .unwrap();
    std::fs::write(root.join("token"), "0123456789abcdef0123\n").unwrap();
    let port = port();
    std::fs::write(
        root.join("makeplay.toml"),
        format!(
            r#"library = "lib"

[coordinator]
listen = "127.0.0.1:{port}"
token_file = "token"
local_jobs = 0

[profiles.small]
output_dir = "small"
device = {{ containers = ["mp4"], video = [{{ codec = "h264", max_level = "3.0", max_bit_depth = 8, modes = [{{ max_width = 640, max_height = 480, max_fps = 30 }}] }}], audio = [] }}
subtitles = {{ languages = ["en"] }}
encode = {{ crf = 35, preset = "ultrafast" }}
"#
        ),
    )
    .unwrap();
    let server = format!("http://127.0.0.1:{port}");
    let worker = |name: &str, env: &[(&str, &Path)]| {
        Running::start_with(
            &[
                "worker",
                "--server",
                &server,
                "--token-file",
                "token",
                "--name",
                name,
            ],
            &root,
            env,
        )
    };
    // the worker without fonts connects first and is always waiting
    let coordinator = Running::start(&["-c", "makeplay.toml", "watch"], &root);
    let bare_worker = worker("bare", &[("FONTCONFIG_FILE", &bare)]);
    std::thread::sleep(Duration::from_secs(2));
    let full_worker = worker("full", &[]);

    let outputs: Vec<_> = ["a", "b", "c"]
        .iter()
        .map(|n| lib.join(format!("small/{n}.mp4")))
        .collect();
    let started = Instant::now();
    while !outputs.iter().all(|o| o.exists()) {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "{}\nbare:\n{}\nfull:\n{}",
            coordinator.output(),
            bare_worker.output(),
            full_worker.output()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    let log = coordinator.output();
    assert!(log.contains("worker bare: Arial falls back to"), "{log}");
    assert!(
        log.contains("worker bare gets only jobs it can do properly"),
        "{log}"
    );
    assert_eq!(log.matches("converted on full").count(), 3, "{log}");
    assert!(!log.contains("converting on bare"), "{log}");
    assert!(
        bare_worker
            .output()
            .contains("problem: Arial falls back to")
    );
    drop((bare_worker, full_worker, coordinator));
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn status_shows_progress_and_records() {
    if !has_ffmpeg() {
        return;
    }
    let root = std::env::temp_dir().join(format!("makeplay-status-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let lib = root.join("lib");
    std::fs::create_dir_all(&lib).unwrap();
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=s=1920x1080:r=25:d=300",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-pix_fmt",
        "yuv420p",
        &lib.join("long.mkv").display().to_string(),
    ]);
    std::fs::write(lib.join("broken.mkv"), b"not a video").unwrap();
    std::fs::write(root.join("token"), "0123456789abcdef0123\n").unwrap();
    let port = port();
    std::fs::write(
        root.join("makeplay.toml"),
        format!(
            r#"library = "lib"

[coordinator]
listen = "0.0.0.0:{port}"
token_file = "token"
local_jobs = 0

[profiles.small]
output_dir = "small"
device = {{ containers = ["mp4"], video = [{{ codec = "h264", max_level = "3.0", max_bit_depth = 8, modes = [{{ max_width = 640, max_height = 480, max_fps = 30 }}] }}], audio = [] }}
encode = {{ crf = 30, preset = "veryslow" }}
"#
        ),
    )
    .unwrap();
    let status = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_makeplay"))
            .args(["-c", "makeplay.toml", "status"])
            .args(args)
            .current_dir(&root)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
    };

    // nothing running yet
    let out = status(&[]);
    // the library as an absolute path, though the configuration gives it relatively
    let heading = format!("library {}: 2 videos", lib.display());
    assert!(out.contains(&heading), "{out}");
    assert!(out.contains("to do           2"), "{out}");
    assert!(out.contains("can't reach the coordinator"), "{out}");

    let coordinator = Running::start(&["-c", "makeplay.toml", "watch"], &root);
    let server = format!("http://127.0.0.1:{port}");
    let worker = Running::start(
        &[
            "worker",
            "--server",
            &server,
            "--token-file",
            "token",
            "--name",
            "pc",
        ],
        &root,
    );
    // progress, then an estimate of the time left
    let started = Instant::now();
    let mut seen_percent = false;
    loop {
        let out = status(&[]);
        seen_percent |= out.contains("%  (running");
        // a running job's time left: "  50%  ~25s left"
        if out.contains("%  ~") {
            eprintln!("{out}");
            assert!(out.contains("  pc  "), "{out}");
            assert!(out.contains("long  "), "{out}");
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "{out}\n{}\n{}",
            coordinator.output(),
            worker.output()
        );
        std::thread::sleep(Duration::from_secs(1));
    }
    assert!(seen_percent);
    let json: serde_json::Value = serde_json::from_str(&status(&["--json"])).unwrap();
    let running = &json["coordinator"]["running"][0];
    assert_eq!(running["on"], "pc");
    assert!(running["percent"].as_f64().unwrap() > 0.0);

    // The long one finishes. The broken file can't be probed, which isn't recorded (yet),
    // so it stays to do.
    let output = lib.join("small/long.mp4");
    while !output.exists() {
        assert!(
            started.elapsed() < Duration::from_secs(180),
            "{}",
            worker.output()
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    std::thread::sleep(Duration::from_secs(1));
    let out = status(&["--todo"]);
    assert!(
        out.contains("up to date      1   (0 linked, 1 converted)"),
        "{out}"
    );
    assert!(
        out.contains("to do           1\n    broken.mkv: new"),
        "{out}"
    );
    assert!(out.contains("  pc       idle"), "{out}");

    // the conversion is in the history, and status learned the worker's speed from it
    let history = std::fs::read_to_string(root.join("history.jsonl")).unwrap();
    let entry: serde_json::Value = serde_json::from_str(history.lines().next().unwrap()).unwrap();
    assert_eq!(entry["worker"], "pc");
    assert_eq!(entry["video"], "long.mkv");
    assert!(
        (entry["duration"].as_f64().unwrap() - 300.0).abs() < 1.0,
        "{entry}"
    );
    assert!(entry["secs"].as_f64().unwrap() > 0.0);
    assert_eq!(
        entry["kind"],
        serde_json::json!({"burn": false, "height": 1080, "hevc": false})
    );
    assert!(
        out.contains("busy for") && out.contains(": 1 converted, 5m 0s of video (pc 1)"),
        "{out}"
    );
    assert!(
        out.contains("all time: 1 converted, 5m 0s of video, busy ") && out.contains("work: pc "),
        "{out}"
    );

    // a new video: estimated at the worker's measured speed
    std::fs::copy(lib.join("long.mkv"), lib.join("again.mkv")).unwrap();
    let out = status(&[]);
    assert!(out.contains("left to convert: 1 (5m 0s of video)"), "{out}");
    assert!(out.contains(" with pc"), "{out}");
    drop((worker, coordinator));
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_worker_gets_fonts_from_the_store() {
    if !has_ffmpeg() {
        return;
    }
    let root = std::env::temp_dir().join(format!("makeplay-store-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let season = root.join("lib/tv/Show/Season 1");
    std::fs::create_dir_all(&season).unwrap();
    let font = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/makeplay-test-bold.ttf");
    let ass = root.join("s.ass");
    std::fs::write(
        &ass,
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 320\nPlayResY: 240\n\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Makeplay Test,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,-1,0,0,0,100,100,0,0,1,1,0,2,10,10,10,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Hello there\n",
    )
    .unwrap();
    let (ass, font) = (ass.display().to_string(), font.display().to_string());
    for (name, attach) in [("Show - S01E01.mkv", true), ("Show - S01E02.mkv", false)] {
        let out = season.join(name).display().to_string();
        let mut args = vec![
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=1280x720:r=25:d=1",
            "-i",
            &ass,
        ];
        if attach {
            args.extend(["-attach", &font, "-metadata:s:t", "mimetype=font/ttf"]);
        }
        args.extend([
            "-map",
            "0",
            "-map",
            "1",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:s",
            "ass",
            "-metadata:s:s:0",
            "language=eng",
            &out,
        ]);
        ffmpeg(&args);
    }
    std::fs::write(root.join("token"), "0123456789abcdef0123\n").unwrap();
    let port = port();
    std::fs::write(
        root.join("makeplay.toml"),
        format!(
            r#"library = "lib"

[coordinator]
listen = "127.0.0.1:{port}"
token_file = "token"
local_jobs = 0

[profiles.small]
output_dir = "../out"
device = {{ containers = ["mp4"], video = [{{ codec = "h264", max_level = "3.0", max_bit_depth = 8, modes = [{{ max_width = 640, max_height = 480, max_fps = 30 }}] }}], audio = [] }}
subtitles = {{ languages = ["en"], burn_styled = true }}
encode = {{ crf = 35, preset = "ultrafast" }}
"#
        ),
    )
    .unwrap();
    let coordinator = Running::start(&["-c", "makeplay.toml", "watch"], &root);
    let server = format!("http://127.0.0.1:{port}");
    let worker = Running::start(
        &[
            "worker",
            "--server",
            &server,
            "--token-file",
            "token",
            "--name",
            "pc",
        ],
        &root,
    );
    let outputs = [
        root.join("out/tv/Show/Season 1/Show - S01E01.mp4"),
        root.join("out/tv/Show/Season 1/Show - S01E02.mp4"),
    ];
    let started = Instant::now();
    while !outputs.iter().all(|o| o.exists()) {
        assert!(
            started.elapsed() < Duration::from_secs(90),
            "{}\n{}",
            coordinator.output(),
            worker.output()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    std::thread::sleep(Duration::from_millis(500));
    let log = coordinator.output();
    assert_eq!(log.matches("converted on pc").count(), 2, "{log}");
    // E02's release forgot the font; the worker got it from E01 through the store
    assert!(!log.contains("was drawn with"), "{log}");
    assert!(!log.contains("fonts missing"), "{log}");
    drop((worker, coordinator));
    std::fs::remove_dir_all(&root).unwrap();
}
