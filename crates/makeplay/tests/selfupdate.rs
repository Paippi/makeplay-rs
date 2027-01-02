//! End-to-end: `makeplay watch` and `makeplay worker` switch to a new version when their
//! program file is replaced (ADR-0019), staying the same process.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct Running {
    child: Child,
    lines: Arc<Mutex<Vec<String>>>,
}

impl Running {
    fn start(program: &Path, args: &[&str], dir: &Path) -> Self {
        let mut child = Command::new(program)
            .args(args)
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

    fn still_running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn watch_and_worker_switch_to_a_replaced_program() {
    let root = std::env::temp_dir().join(format!("makeplay-switch-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("lib")).unwrap();
    std::fs::create_dir_all(root.join("bin")).unwrap();
    // a copy of makeplay that can be replaced, as an install does
    let program = root.join("bin/makeplay");
    std::fs::copy(env!("CARGO_BIN_EXE_makeplay"), &program).unwrap();
    std::fs::write(root.join("token"), "0123456789abcdef0123\n").unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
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
device = "raspberry-pi-3+kodi"
"#
        ),
    )
    .unwrap();

    let mut coordinator = Running::start(&program, &["-c", "makeplay.toml", "watch"], &root);
    let server = format!("http://127.0.0.1:{port}");
    let mut worker = Running::start(
        &program,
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
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    wait_for(
        &|| coordinator.output().contains("worker pc runs makeplay"),
        30,
        &|| coordinator.output(),
    );

    // install "a new version": a new file renamed into place
    let new = root.join("bin/makeplay.new");
    std::fs::copy(env!("CARGO_BIN_EXE_makeplay"), &new).unwrap();
    std::fs::rename(&new, &program).unwrap();

    let both = || {
        format!(
            "coordinator:\n{}\nworker:\n{}",
            coordinator.output(),
            worker.output()
        )
    };
    // the coordinator within seconds (once the file has settled), the idle worker once
    // its request for a job ends
    wait_for(
        &|| {
            coordinator.output().matches("watching ").count() == 2
                && worker.output().matches("taking jobs from").count() == 2
        },
        60,
        &both,
    );
    let c = coordinator.output();
    let w = worker.output();
    assert!(
        c.contains("makeplay was updated; switching to the new version"),
        "{}",
        both()
    );
    assert!(
        w.contains("makeplay was updated; switching to the new version"),
        "{}",
        both()
    );
    // and the worker is back with the new coordinator
    wait_for(
        &|| coordinator.output().matches("worker pc connected").count() >= 2,
        40,
        &both,
    );
    // the same processes, still running
    let context = both();
    assert!(coordinator.still_running(), "{context}");
    assert!(worker.still_running(), "{context}");
    drop((coordinator, worker));
    let _ = std::fs::remove_dir_all(&root);
}
