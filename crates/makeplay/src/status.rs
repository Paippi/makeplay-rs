//! `makeplay status`: where the library stands, and what the coordinator is doing.

use crate::config::Config;
use crate::coordinator::read_token;
use crate::library;
use crate::pool::{JobStatus, Status};
use crate::report::duration;
use crate::run::{Record, record};
use serde::{Deserialize, Serialize};
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Records of one profile.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProfileSummary {
    pub name: String,
    pub output_dir: PathBuf,
    pub linked: usize,
    pub converted: usize,
    /// Videos to do, with why.
    pub todo: Vec<(String, String)>,
    /// Failed videos, with the error.
    pub failed: Vec<(String, String)>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    pub library: PathBuf,
    pub videos: usize,
    pub profiles: Vec<ProfileSummary>,
    /// What the coordinator reports, if it's configured and running.
    pub coordinator: Option<Status>,
    /// Why there's nothing from the coordinator, if it's configured.
    pub coordinator_error: Option<String>,
}

/// Read every video's records (no probing) and ask the coordinator.
pub fn summarize(config: &Config) -> Result<Summary, String> {
    let exclude: Vec<PathBuf> = config
        .profiles
        .iter()
        .map(|p| p.output_dir.clone())
        .collect();
    let videos = library::scan(&config.library, &exclude)
        .map_err(|e| format!("can't scan {}: {e}", config.library.display()))?;
    let rel = |v: &Path| {
        v.strip_prefix(&config.library)
            .unwrap_or(v)
            .display()
            .to_string()
    };
    let profiles = config
        .profiles
        .iter()
        .map(|p| {
            let mut s = ProfileSummary {
                name: p.name.clone(),
                output_dir: p.output_dir.clone(),
                ..Default::default()
            };
            for v in &videos {
                match record(config, p, v) {
                    Record::Linked => s.linked += 1,
                    Record::Converted => s.converted += 1,
                    Record::Todo(why) => s.todo.push((rel(v), why.to_owned())),
                    Record::Failed(e) => s.failed.push((rel(v), e)),
                }
            }
            s
        })
        .collect();
    let (coordinator, coordinator_error) = match ask(config) {
        None => (None, None),
        Some(Ok(s)) => (Some(s), None),
        Some(Err(e)) => (None, Some(e)),
    };
    Ok(Summary {
        library: config.library.clone(),
        videos: videos.len(),
        profiles,
        coordinator,
        coordinator_error,
    })
}

/// Ask the running coordinator, if one is configured.
fn ask(config: &Config) -> Option<Result<Status, String>> {
    let c = config.coordinator.as_ref()?;
    Some((|| {
        let token = read_token(&c.token_file)?;
        let address = local_address(&c.listen);
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .build()
            .into();
        agent
            .get(format!("http://{address}/v1/status"))
            .header("Authorization", format!("Bearer {token}"))
            .call()
            .map_err(|e| format!("can't reach the coordinator ({e}); is makeplay watch running?"))?
            .body_mut()
            .read_json::<Status>()
            .map_err(|e| format!("bad answer from the coordinator: {e}"))
    })())
}

/// Where to reach a coordinator listening on `listen` from the same machine: an
/// unspecified address (all interfaces) becomes the loopback address of the same family.
/// Host names are used as they are.
fn local_address(listen: &str) -> String {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
    match listen.parse::<SocketAddr>() {
        Ok(mut a) if a.ip().is_unspecified() => {
            a.set_ip(match a.ip() {
                IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
            });
            a.to_string()
        }
        Ok(a) => a.to_string(),
        Err(_) => listen.to_owned(),
    }
}

/// `tv/Show/Season 1/Show - S01E04 - Title.mkv: profile` -> `Show - S01E04 - Title`
/// (with the profile when there are several), at most `width` characters.
fn short(label: &str, profiles: usize, width: usize) -> String {
    let (path, profile) = label.rsplit_once(": ").unwrap_or((label, ""));
    let stem = Path::new(path)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_owned());
    let text = if profiles > 1 && !profile.is_empty() {
        format!("{stem} ({profile})")
    } else {
        stem
    };
    if text.chars().count() <= width {
        text
    } else {
        let cut: String = text.chars().take(width.saturating_sub(1)).collect();
        format!("{cut}…")
    }
}

/// How far a running job is, in words.
fn progress(j: &JobStatus) -> String {
    let running = format!("running {}", duration(Duration::from_secs(j.elapsed_secs)));
    if j.uploading {
        return format!("uploading ({running})");
    }
    if j.preparing {
        return format!("preparing subtitles ({running})");
    }
    match (j.percent, j.left_secs) {
        (Some(p), Some(left)) => format!(
            "{p:>3.0}%  ~{} left",
            duration(Duration::from_secs_f64(left))
        ),
        (Some(p), None) => format!("{p:>3.0}%  ({running})"),
        _ => running,
    }
}

/// The summary as text. `failed` and `todo` list those videos.
pub fn render(s: &Summary, failed: bool, todo: bool) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "library {}: {} videos", s.library.display(), s.videos);
    let several = s.profiles.len();
    for p in &s.profiles {
        let _ = writeln!(out, "\n{} -> {}", p.name, p.output_dir.display());
        let _ = writeln!(
            out,
            "  up to date {:>6}   ({} linked, {} converted)",
            p.linked + p.converted,
            p.linked,
            p.converted
        );
        let hint = |n: usize, flag: &str| {
            if n > 0 {
                format!("   (makeplay status {flag})")
            } else {
                String::new()
            }
        };
        let _ = writeln!(
            out,
            "  to do      {:>6}{}",
            p.todo.len(),
            if todo {
                String::new()
            } else {
                hint(p.todo.len(), "--todo")
            }
        );
        if todo {
            for (v, why) in &p.todo {
                let _ = writeln!(out, "    {v}: {why}");
            }
        }
        let _ = writeln!(
            out,
            "  failed     {:>6}{}",
            p.failed.len(),
            if failed {
                String::new()
            } else {
                hint(p.failed.len(), "--failed")
            }
        );
        if failed {
            for (v, e) in &p.failed {
                let _ = writeln!(out, "    {v}: {e}");
            }
        }
    }

    if let Some(e) = &s.coordinator_error {
        let _ = writeln!(out, "\ncoordinator: {e}");
    }
    let Some(c) = &s.coordinator else {
        return out;
    };
    let _ = writeln!(out, "\nworkers");
    if c.workers.is_empty() && c.running.is_empty() {
        let _ = writeln!(out, "  none connected");
    }
    let width = c
        .workers
        .iter()
        .map(|w| w.name.len())
        .chain(
            c.running
                .iter()
                .map(|j| j.on.as_deref().map_or(4, str::len)),
        )
        .max()
        .unwrap_or(4)
        .max(7);
    let line = |out: &mut String, name: &str, j: Option<&JobStatus>| {
        let _ = match j {
            Some(j) => writeln!(
                out,
                "  {name:<width$}  {:<48}  {}",
                short(&j.label, several, 48),
                progress(j)
            ),
            None => writeln!(out, "  {name:<width$}  idle"),
        };
    };
    for w in &c.workers {
        let jobs: Vec<&JobStatus> = c
            .running
            .iter()
            .filter(|j| j.on.as_deref() == Some(&w.name))
            .collect();
        if jobs.is_empty() {
            line(&mut out, &w.name, None);
        }
        for j in jobs {
            line(&mut out, &w.name, Some(j));
        }
    }
    // the coordinator itself, and workers that haven't been heard from since a restart
    for j in &c.running {
        match &j.on {
            None => line(&mut out, "here", Some(j)),
            Some(w) if !c.workers.iter().any(|x| &x.name == w) => line(&mut out, w, Some(j)),
            Some(_) => {}
        }
    }
    if !c.waiting.is_empty() {
        let next: Vec<String> = c
            .waiting
            .iter()
            .take(3)
            .map(|l| short(l, several, 40))
            .collect();
        let more = if c.waiting.len() > 3 { ", …" } else { "" };
        let _ = writeln!(
            out,
            "  waiting: {}   next: {}{more}",
            c.waiting.len(),
            next.join(", ")
        );
    }
    let problems: Vec<_> = c
        .workers
        .iter()
        .filter(|w| !w.problems.is_empty())
        .collect();
    if !problems.is_empty() {
        let _ = writeln!(out, "\nproblems");
        for w in problems {
            for p in &w.problems {
                let _ = writeln!(out, "  {:<width$}  {p}", w.name);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool::WorkerStatus;

    #[test]
    fn local_addresses() {
        assert_eq!(local_address("0.0.0.0:8740"), "127.0.0.1:8740");
        assert_eq!(local_address("[::]:8740"), "[::1]:8740");
        assert_eq!(local_address("192.168.0.9:8740"), "192.168.0.9:8740");
        assert_eq!(local_address("[fd00::9]:8740"), "[fd00::9]:8740");
        assert_eq!(
            local_address("server.example.org:8740"),
            "server.example.org:8740"
        );
    }

    #[test]
    fn labels_are_shortened() {
        let l = "tv/Fire Force/Season 1/Fire Force - S01E04 - The Hero and the Princess Bluray-1080p v2.mkv: livingroom";
        assert_eq!(
            short(l, 1, 100),
            "Fire Force - S01E04 - The Hero and the Princess Bluray-1080p v2"
        );
        assert_eq!(short(l, 1, 20), "Fire Force - S01E04…");
        assert_eq!(short("a/b.mkv: pi", 2, 40), "b (pi)");
    }

    #[test]
    fn rendering() {
        let job = |label: &str, on: Option<&str>| JobStatus {
            label: label.into(),
            on: on.map(String::from),
            preparing: false,
            uploading: false,
            elapsed_secs: 1500,
            percent: Some(43.4),
            left_secs: Some(720.0),
        };
        let s = Summary {
            library: "/lib".into(),
            videos: 5,
            profiles: vec![ProfileSummary {
                name: "livingroom".into(),
                output_dir: "/lib/rp3".into(),
                linked: 2,
                converted: 1,
                todo: vec![("a.mkv".into(), "new".into())],
                failed: vec![("b.mkv".into(), "ffmpeg failed: x".into())],
            }],
            coordinator: Some(Status {
                workers: vec![
                    WorkerStatus {
                        name: "pc".into(),
                        problems: vec![],
                    },
                    WorkerStatus {
                        name: "server".into(),
                        problems: vec!["Arial falls back to DejaVu Sans".into()],
                    },
                ],
                running: vec![
                    job("tv/S/E1.mkv: livingroom", Some("pc")),
                    JobStatus {
                        preparing: true,
                        percent: None,
                        left_secs: None,
                        elapsed_secs: 30,
                        ..job("tv/S/E2.mkv: livingroom", Some("laptop"))
                    },
                ],
                waiting: vec!["tv/S/E3.mkv: livingroom".into()],
            }),
            coordinator_error: None,
        };
        let text = render(&s, true, false);
        let expected = "\
library /lib: 5 videos

livingroom -> /lib/rp3
  up to date      3   (2 linked, 1 converted)
  to do           1   (makeplay status --todo)
  failed          1
    b.mkv: ffmpeg failed: x

workers
  pc       E1                                                 43%  ~12m 0s left
  server   idle
  laptop   E2                                                preparing subtitles (running 30s)
  waiting: 1   next: E3

problems
  server   Arial falls back to DejaVu Sans
";
        assert_eq!(text, expected, "\n{text}");
    }
}
