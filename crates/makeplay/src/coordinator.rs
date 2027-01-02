//! The coordinator's HTTP server, for workers (ADR-0012).
//!
//! All requests need `Authorization: Bearer <token>`.
//!
//! - `POST /v1/next` with `{"protocol": 1, "worker": "pc"}`: waits up to 25 s for a job;
//!   200 with an [`Offer`], or 204.
//! - `POST /v1/bye` with the same body: the worker is stopping.
//! - `GET /v1/status`: workers, running jobs and the queue ([`crate::pool::Status`]).
//! - `GET /v1/leases/<lease>/inputs/<n>/<name>`: an input, with range requests (FFmpeg reads
//!   the source this way).
//! - `GET /v1/leases/<lease>/files/<n>`: a prepared file.
//! - `POST /v1/leases/<lease>/heartbeat` (body: optionally the [`crate::job::Progress`]),
//!   `/release`, `/fail` (body: the error),
//!   `/warnings` (body: a JSON list, e.g. fonts that were replaced).
//! - `PUT /v1/leases/<lease>/output` with `X-Makeplay-Size`: the output.
//!
//! A lease that's no longer the worker's gets 410 Gone.

use crate::fonts::Lack;
use crate::job::PROTOCOL;
use crate::pool::{Offer, Pool};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

/// How long `POST /v1/next` waits for a job.
pub const POLL: Duration = Duration::from_secs(25);

#[derive(Debug, Serialize, Deserialize)]
pub struct Hello {
    pub protocol: u32,
    pub worker: String,
    /// What the worker lacks: it gets no jobs that need it.
    #[serde(default)]
    pub lacks: Vec<Lack>,
    /// The worker's own description of its problems, for the log.
    #[serde(default)]
    pub problems: Vec<String>,
    /// Its makeplay version, for the log and `status`.
    #[serde(default)]
    pub version: String,
}

/// Read the shared token from a file (its first line).
pub fn read_token(path: &Path) -> Result<String, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("can't read the token from {}: {e}", path.display()))?;
    let token = text.lines().next().unwrap_or_default().trim().to_owned();
    if token.len() < 16 {
        return Err(format!(
            "the token in {} is missing or shorter than 16 characters",
            path.display()
        ));
    }
    Ok(token)
}

/// Listen on `listen` and serve workers from `pool` in the background. Returns the
/// address it listens on (with the port chosen, for port 0).
pub fn start(listen: &str, token: String, pool: Arc<Pool>) -> Result<String, String> {
    let server = Server::http(listen).map_err(|e| format!("can't listen on {listen}: {e}"))?;
    let address = server
        .server_addr()
        .to_ip()
        .map_or_else(|| listen.to_owned(), |a| a.to_string());
    let token = Arc::new(token);
    // notice workers that went away without saying so (switched off)
    let p = Arc::clone(&pool);
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_secs(10));
            p.prune();
        }
    });
    std::thread::spawn(move || {
        for request in server.incoming_requests() {
            let (pool, token) = (Arc::clone(&pool), Arc::clone(&token));
            std::thread::spawn(move || handle(request, &pool, &token));
        }
    });
    Ok(address)
}

/// Where a process on this machine reaches a coordinator listening on `listen`: an
/// unspecified address (all interfaces) becomes the loopback address of the same family.
/// Host names are used as they are.
pub fn local_address(listen: &str) -> String {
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

/// Start `n` workers built into this process (ADR-0018), reaching the coordinator at
/// `address` (as it listens) with `token`. Named `here`, `here 2`, … in the log and the
/// history.
pub fn start_builtin_workers(address: &str, token: &str, n: usize) {
    for i in 1..=n {
        crate::worker::start_builtin(crate::worker::WorkerOptions {
            server: format!("http://{}", local_address(address)),
            token: token.to_owned(),
            name: if i == 1 {
                crate::history::HERE.to_owned()
            } else {
                format!("{} {i}", crate::history::HERE)
            },
            // it switches with the coordinator it's part of
            switch: false,
        });
    }
}

/// A random token for a coordinator only this process uses.
fn random_token() -> String {
    let mut bytes = [0u8; 16];
    let read = File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes));
    if read.is_err() {
        // no /dev/urandom: the address and time still make it hard to guess, and it's
        // only reachable from this machine
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        bytes = (t ^ u128::from(std::process::id())).to_le_bytes();
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A coordinator only this process uses, on this machine's loopback address, with one
/// built-in worker: for `makeplay run`, and `makeplay watch` without a `[coordinator]`
/// section (ADR-0018). Started on first use; the same one after that.
pub fn local_pool() -> Arc<Pool> {
    static POOL: std::sync::OnceLock<Arc<Pool>> = std::sync::OnceLock::new();
    Arc::clone(POOL.get_or_init(|| {
        let pool = Arc::new(Pool::new(|_| {}));
        let token = random_token();
        match start("127.0.0.1:0", token.clone(), Arc::clone(&pool)) {
            Ok(address) => start_builtin_workers(&address, &token, 1),
            Err(e) => eprintln!("error: can't start the built-in worker: {e}"),
        }
        pool
    }))
}

fn status(code: u16) -> Response<std::io::Empty> {
    Response::empty(StatusCode(code))
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("valid header")
}

fn header_value<'r>(request: &'r Request, name: &'static str) -> Option<&'r str> {
    request
        .headers()
        .iter()
        .find(|h| h.field.equiv(name))
        .map(|h| h.value.as_str())
}

/// Compare without leaking where the first difference is.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

fn handle(mut request: Request, pool: &Pool, token: &str) {
    let authorized = header_value(&request, "Authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|t| same(t, token));
    if !authorized {
        let _ = request.respond(status(401));
        return;
    }
    let url = request
        .url()
        .split('?')
        .next()
        .unwrap_or_default()
        .to_owned();
    let parts: Vec<&str> = url.trim_matches('/').split('/').collect();
    let method = request.method().clone();
    match (&method, parts.as_slice()) {
        (Method::Post, ["v1", "next"]) => next(request, pool),
        (Method::Get, ["v1", "status"]) => {
            let body = serde_json::to_string(&pool.status()).expect("status serializes");
            let response =
                Response::from_string(body).with_header(header("Content-Type", "application/json"));
            let _ = request.respond(response);
        }
        (Method::Post, ["v1", "bye"]) => {
            if let Some(hello) = hello(&mut request) {
                pool.worker_bye(&hello.worker);
            }
            let _ = request.respond(status(200));
        }
        (_, ["v1", "leases", lease, rest @ ..]) => {
            let Ok(lease) = lease.parse::<u64>() else {
                let _ = request.respond(status(404));
                return;
            };
            match (&method, rest) {
                (Method::Get, ["inputs", n, ..]) | (Method::Get, ["files", n]) => {
                    let input = rest[0] == "inputs";
                    match n
                        .parse()
                        .ok()
                        .and_then(|n| pool.worker_file(lease, input, n))
                    {
                        Some(path) => serve_file(request, &path),
                        None => {
                            let _ = request.respond(status(410));
                        }
                    }
                }
                (Method::Post, ["heartbeat"]) => {
                    let mut body = String::new();
                    let _ = request.as_reader().take(4096).read_to_string(&mut body);
                    let progress = serde_json::from_str(&body).ok();
                    let ok = pool.worker_heartbeat(lease, progress);
                    let _ = request.respond(status(if ok { 200 } else { 410 }));
                }
                (Method::Post, ["release"]) => {
                    pool.worker_release(lease);
                    let _ = request.respond(status(200));
                }
                (Method::Post, ["fail"]) => {
                    let mut error = String::new();
                    let _ = request.as_reader().take(4096).read_to_string(&mut error);
                    pool.worker_failed(lease, error.trim().to_owned());
                    let _ = request.respond(status(200));
                }
                (Method::Post, ["warnings"]) => {
                    let mut body = String::new();
                    let _ = request
                        .as_reader()
                        .take(64 * 1024)
                        .read_to_string(&mut body);
                    let warnings: Vec<String> = serde_json::from_str(&body).unwrap_or_default();
                    pool.worker_warnings(lease, &warnings);
                    let _ = request.respond(status(200));
                }
                (Method::Put, ["output"]) => upload(request, pool, lease),
                _ => {
                    let _ = request.respond(status(404));
                }
            }
        }
        _ => {
            let _ = request.respond(status(404));
        }
    }
}

/// Read a worker's greeting, with its name cleaned up for logs.
fn hello(request: &mut Request) -> Option<Hello> {
    let mut body = String::new();
    let _ = request.as_reader().take(4096).read_to_string(&mut body);
    let mut hello = serde_json::from_str::<Hello>(&body).ok()?;
    let name: String = hello
        .worker
        .chars()
        .filter(|c| c.is_alphanumeric() || "-_.".contains(*c))
        .take(64)
        .collect();
    hello.worker = if name.is_empty() {
        "worker".into()
    } else {
        name
    };
    Some(hello)
}

fn next(mut request: Request, pool: &Pool) {
    let Some(hello) = hello(&mut request) else {
        let _ = request.respond(status(400));
        return;
    };
    if hello.protocol != PROTOCOL {
        let message = format!(
            "this coordinator speaks protocol {PROTOCOL}, the worker {}: update both to the same makeplay version",
            hello.protocol
        );
        let _ = request.respond(Response::from_string(message).with_status_code(409));
        return;
    }
    pool.worker_problems(&hello.worker, &hello.problems);
    pool.worker_version(&hello.worker, &hello.version);
    match pool.worker_next(&hello.worker, &hello.lacks, POLL) {
        None => {
            let _ = request.respond(status(204));
        }
        Some(offer) => {
            let body = serde_json::to_string(&offer).expect("offer serializes");
            let response =
                Response::from_string(body).with_header(header("Content-Type", "application/json"));
            // The worker hung up while waiting: give the job straight back.
            if request.respond(response).is_err() {
                let Offer { lease, .. } = offer;
                pool.worker_release(lease);
            }
        }
    }
}

/// `bytes=a-b` or `bytes=a-` for a file of `size` bytes: the inclusive range, `Err` if
/// it's unsatisfiable, `None` for the whole file.
fn parse_range(value: Option<&str>, size: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(spec) = value.and_then(|v| v.strip_prefix("bytes=")) else {
        return Ok(None);
    };
    let Some((a, b)) = spec.split_once('-') else {
        return Ok(None);
    };
    if spec.contains(',') {
        return Ok(None);
    }
    let (start, end) = match (a.trim(), b.trim()) {
        ("", "") => return Ok(None),
        ("", n) => {
            let n: u64 = n.parse().map_err(|_| ())?;
            (size.saturating_sub(n), size.saturating_sub(1))
        }
        (a, b) => {
            let start: u64 = a.parse().map_err(|_| ())?;
            let end = match b {
                "" => size.saturating_sub(1),
                b => b
                    .parse::<u64>()
                    .map_err(|_| ())?
                    .min(size.saturating_sub(1)),
            };
            (start, end)
        }
    };
    if start >= size || end < start {
        return Err(());
    }
    Ok(Some((start, end)))
}

fn serve_file(request: Request, path: &Path) {
    let Ok(mut file) = File::open(path) else {
        let _ = request.respond(status(404));
        return;
    };
    let size = file.metadata().map(|m| m.len()).unwrap_or(0);
    let accept = header("Accept-Ranges", "bytes");
    match parse_range(header_value(&request, "Range"), size) {
        Err(()) => {
            let response = status(416)
                .with_header(header("Content-Range", &format!("bytes */{size}")))
                .with_header(accept);
            let _ = request.respond(response);
        }
        Ok(None) => {
            let response = Response::new(
                StatusCode(200),
                vec![accept, header("Content-Type", "application/octet-stream")],
                file,
                Some(size as usize),
                None,
            );
            let _ = request.respond(response);
        }
        Ok(Some((start, end))) => {
            if file.seek(SeekFrom::Start(start)).is_err() {
                let _ = request.respond(status(500));
                return;
            }
            let len = end - start + 1;
            let response = Response::new(
                StatusCode(206),
                vec![
                    accept,
                    header("Content-Type", "application/octet-stream"),
                    header("Content-Range", &format!("bytes {start}-{end}/{size}")),
                ],
                file.take(len),
                Some(len as usize),
                None,
            );
            let _ = request.respond(response);
        }
    }
}

fn upload(mut request: Request, pool: &Pool, lease: u64) {
    let Some(size) = header_value(&request, "X-Makeplay-Size").and_then(|s| s.parse::<u64>().ok())
    else {
        let _ = request.respond(status(400));
        return;
    };
    let result = pool.worker_upload(lease, |path| {
        let mut file =
            File::create(path).map_err(|e| format!("can't create {}: {e}", path.display()))?;
        let copied = std::io::copy(&mut request.as_reader(), &mut file)
            .map_err(|e| format!("upload interrupted: {e}"))?;
        file.flush().map_err(|e| e.to_string())?;
        if copied != size {
            return Err(format!("upload incomplete: {copied} of {size} bytes"));
        }
        Ok(())
    });
    let response = match result {
        Ok(()) => Response::from_string("ok").with_status_code(200),
        Err(e) if e.contains("no longer yours") => Response::from_string(e).with_status_code(410),
        Err(e) => Response::from_string(e).with_status_code(500),
    };
    let _ = request.respond(response);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range(None, 100), Ok(None));
        assert_eq!(parse_range(Some("bytes=0-"), 100), Ok(Some((0, 99))));
        assert_eq!(parse_range(Some("bytes=10-19"), 100), Ok(Some((10, 19))));
        assert_eq!(parse_range(Some("bytes=90-200"), 100), Ok(Some((90, 99))));
        assert_eq!(parse_range(Some("bytes=-10"), 100), Ok(Some((90, 99))));
        assert_eq!(parse_range(Some("bytes=100-"), 100), Err(()));
        assert_eq!(parse_range(Some("bytes=5-1"), 100), Err(()));
        assert_eq!(parse_range(Some("bytes=x-"), 100), Err(()));
        assert_eq!(parse_range(Some("items=0-"), 100), Ok(None));
    }

    #[test]
    fn tokens_compare() {
        assert!(same("abc", "abc"));
        assert!(!same("abc", "abd"));
        assert!(!same("abc", "abcd"));
    }
}
