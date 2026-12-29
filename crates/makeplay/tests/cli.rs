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
