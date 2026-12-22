//! Downloads of large files: continues interrupted ones, tries again after a
//! lost connection and reacts to "cancel" at once, even if the server has
//! stopped answering.

use crate::i18n::{tr, trf};
use anyhow::{anyhow, bail, Result};
use reqwest::blocking::{Client, Response};
use reqwest::{header, StatusCode};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant};

/// A connection that delivers nothing for this long is given up.
const STALL: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 45 });
/// Attempts in a row without receiving anything before giving up.
const ATTEMPTS: u32 = if cfg!(test) { 3 } else { 8 };
const LONGEST_PAUSE: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 30_000 });

/// The user stopped the operation. Not an error to report.
#[derive(Debug)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(tr("cancelled"))
    }
}

impl std::error::Error for Cancelled {}

pub fn is_cancelled(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<Cancelled>())
}

/// Fails with [`Cancelled`] once `cancel` is set.
pub fn check(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(anyhow!(Cancelled));
    }
    Ok(())
}

/// Waits, but not longer than the user wants to.
pub fn pause(time: Duration, cancel: &AtomicBool) -> Result<()> {
    let start = Instant::now();
    while start.elapsed() < time {
        check(cancel)?;
        std::thread::sleep(Duration::from_millis(50).min(time));
    }
    check(cancel)
}

/// How far a download has come.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct State {
    pub done: u64,
    /// 0 if unknown.
    pub total: u64,
    /// The connection was lost, trying again.
    pub reconnecting: bool,
}

enum Failure {
    /// Trying again makes no sense.
    Final(anyhow::Error),
    /// Lost connection or busy server.
    Temporary(anyhow::Error),
    /// What is already there does not belong to the file on the server.
    Mismatch,
}

enum Event {
    /// Where in the file the data starts, and its full size if known.
    Start(u64, Option<u64>),
    Data(Vec<u8>),
    End,
    Failed(Failure),
}

/// Downloads `url` into `part` and continues where an earlier attempt
/// stopped. `size` is the expected size, 0 if unknown. The caller has to
/// verify the content.
pub fn fetch(
    client: &Client,
    url: &str,
    part: &Path,
    size: u64,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(State),
) -> Result<()> {
    let mut total = size;
    let mut failures = 0;
    let mut restarted = false;
    loop {
        check(cancel)?;
        let start = length(part);
        if size > 0 && start == size {
            return Ok(());
        }
        if size > 0 && start > size {
            fs::remove_file(part).map_err(|e| write_error(e, part))?;
            continue;
        }
        let error = match transfer(client, url, part, start, &mut total, cancel, progress) {
            Ok(()) => return Ok(()),
            Err(Failure::Final(e)) => return Err(e),
            Err(Failure::Mismatch) if restarted => {
                return Err(anyhow!(tr("The server keeps sending a different file.")))
            }
            Err(Failure::Mismatch) => {
                restarted = true;
                fs::remove_file(part).map_err(|e| write_error(e, part))?;
                continue;
            }
            Err(Failure::Temporary(e)) => e,
        };
        let done = length(part);
        if done > start {
            failures = 0;
        }
        failures += 1;
        if failures >= ATTEMPTS {
            return Err(error);
        }
        progress(State {
            done,
            total,
            reconnecting: true,
        });
        pause(
            LONGEST_PAUSE.min(Duration::from_secs(1 << failures.min(5))),
            cancel,
        )?;
    }
}

fn length(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// One connection. The network is read on its own thread, so neither a
/// server that stops answering nor a slow name lookup can block this one.
fn transfer(
    client: &Client,
    url: &str,
    part: &Path,
    start: u64,
    total: &mut u64,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(State),
) -> Result<(), Failure> {
    let (tx, rx) = sync_channel(64);
    let (client, address, expected) = (client.clone(), url.to_string(), *total);
    std::thread::spawn(move || {
        if let Err(f) = request(&client, &address, start, expected, &tx) {
            let _ = tx.send(Event::Failed(f));
        }
    });

    let disk = |e| Failure::Final(write_error(e, part));
    let mut file: Option<File> = None;
    let mut done = start;
    let mut heard = Instant::now();
    loop {
        check(cancel).map_err(Failure::Final)?;
        let event = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(event) => event,
            Err(RecvTimeoutError::Timeout) if heard.elapsed() < STALL => continue,
            Err(_) => {
                return Err(Failure::Temporary(anyhow!(trf(
                    "{} has stopped sending data",
                    &[&host(url)]
                ))))
            }
        };
        heard = Instant::now();
        match event {
            Event::Start(offset, size) => {
                *total = size.unwrap_or(*total);
                done = offset;
                file = Some(
                    OpenOptions::new()
                        .create(true)
                        .write(true)
                        .append(offset > 0)
                        .truncate(offset == 0)
                        .open(part)
                        .map_err(disk)?,
                );
            }
            Event::Data(data) => {
                if let Some(file) = &mut file {
                    file.write_all(&data).map_err(disk)?;
                    done += data.len() as u64;
                }
            }
            Event::End => {
                if let Some(file) = &file {
                    file.sync_data().map_err(disk)?;
                }
                if *total > 0 && done < *total {
                    return Err(Failure::Temporary(anyhow!(trf(
                        "{} closed the connection too early",
                        &[&host(url)]
                    ))));
                }
                return Ok(());
            }
            Event::Failed(f) => return Err(f),
        }
        progress(State {
            done,
            total: *total,
            reconnecting: false,
        });
    }
}

/// `expected` is the size of the file, 0 if unknown.
fn request(
    client: &Client,
    url: &str,
    start: u64,
    expected: u64,
    tx: &SyncSender<Event>,
) -> Result<(), Failure> {
    let mut req = client.get(url);
    if start > 0 {
        req = req.header(header::RANGE, format!("bytes={start}-"));
    }
    let mut resp = req.send().map_err(|e| {
        // a certificate does not get better by trying again
        let last = trust_problem(&e);
        let e = net_error(e);
        if last {
            Failure::Final(e)
        } else {
            Failure::Temporary(e)
        }
    })?;
    let range = resp
        .headers()
        .get(header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_content_range);
    let status = resp.status();
    if status.is_success() {
        refuse_web_page(&resp, url).map_err(Failure::Final)?;
    }
    let (offset, size) = match status {
        StatusCode::PARTIAL_CONTENT => match range {
            Some((Some(from), size)) if from == start => (start, size),
            _ => return Err(Failure::Mismatch),
        },
        // the whole file: a new download, or the server can't continue
        s if s.is_success() => {
            let size = resp.content_length().filter(|n| *n > 0);
            if start > 0 && expected > 0 && size.is_some_and(|n| n != expected) {
                // something else; what is already there must not be lost for it
                return Err(Failure::Temporary(anyhow!(trf(
                    "{} sent an unexpected answer",
                    &[&host(url)]
                ))));
            }
            (0, size)
        }
        StatusCode::RANGE_NOT_SATISFIABLE => match range {
            Some((None, Some(size))) if size == start => (start, Some(size)),
            _ => return Err(Failure::Mismatch),
        },
        s => {
            let e = anyhow!(trf("{} answered: {}", &[&host(url), &s]));
            let busy = [408, 425, 429].contains(&s.as_u16()) || s.is_server_error();
            return Err(if busy {
                Failure::Temporary(e)
            } else {
                Failure::Final(e)
            });
        }
    };
    let gone = |_| Failure::Final(anyhow!(Cancelled));
    tx.send(Event::Start(offset, size)).map_err(gone)?;
    if status != StatusCode::RANGE_NOT_SATISFIABLE {
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            match resp.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => tx.send(Event::Data(buf[..n].to_vec())).map_err(gone)?,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    return Err(Failure::Temporary(anyhow!(trf(
                        "The connection to {} was lost ({})",
                        &[&host(url), &root_cause(&e)]
                    ))))
                }
            }
        }
    }
    tx.send(Event::End).map_err(gone)
}

/// `bytes 100-999/1000` or `bytes */1000`: start and total size.
fn parse_content_range(value: &str) -> Option<(Option<u64>, Option<u64>)> {
    let (range, total) = value.trim().strip_prefix("bytes")?.trim().split_once('/')?;
    let start = range.split('-').next().and_then(|s| s.trim().parse().ok());
    Some((start, total.trim().parse().ok()))
}

/// Guest networks answer every request with their login page.
pub fn refuse_web_page(answer: &Response, url: &str) -> Result<()> {
    let content = answer.headers().get(header::CONTENT_TYPE);
    if content.is_some_and(|t| t.as_bytes().starts_with(b"text/html")) {
        bail!(trf(
            "{} was answered with a web page. This network may want you to sign in first, open any web page in the browser.",
            &[&host(url)]
        ));
    }
    Ok(())
}

fn host(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(String::from))
        .unwrap_or_else(|| url.to_string())
}

fn root_cause(e: &(dyn std::error::Error + 'static)) -> String {
    let mut e = e;
    while let Some(source) = e.source() {
        e = source;
    }
    e.to_string()
}

fn trust_problem(e: &reqwest::Error) -> bool {
    let cause = root_cause(e).to_lowercase();
    cause.contains("certificate") || cause.contains("unknownissuer")
}

/// Says which server could not be reached and why.
pub fn net_error(e: reqwest::Error) -> anyhow::Error {
    let server = e
        .url()
        .and_then(|u| u.host_str())
        .unwrap_or("?")
        .to_string();
    if let Some(status) = e.status() {
        return anyhow!(trf("{} answered: {}", &[&server, &status]));
    }
    if e.is_decode() {
        return anyhow!(trf("{} sent an unexpected answer", &[&server]));
    }
    if trust_problem(&e) {
        return anyhow!(trf(
            "The connection to {} is not trusted ({}). A security program or company proxy may be intercepting it.",
            &[&server, &root_cause(&e)]
        ));
    }
    if e.is_timeout() {
        return anyhow!(trf("{} does not answer", &[&server]));
    }
    anyhow!(trf(
        "No connection to {} - check the internet connection, proxy and firewall ({})",
        &[&server, &root_cause(&e)]
    ))
}

/// Says what is wrong with the drive or folder.
pub fn write_error(e: io::Error, path: &Path) -> anyhow::Error {
    let folder = path.parent().unwrap_or(path).display();
    match e.kind() {
        // Windows reports the 4 GB limit of FAT32 as a full disk, too
        io::ErrorKind::StorageFull | io::ErrorKind::FileTooLarge
            if crate::firmware::free_space(path.parent().unwrap_or(path))
                .is_some_and(|free| free > 256 * 1024 * 1024) =>
        {
            anyhow!(trf(
                "The drive of {} can't hold files this large (FAT32: at most 4 GB). Choose a folder on another drive.",
                &[&folder]
            ))
        }
        io::ErrorKind::StorageFull => anyhow!(trf("The drive of {} is full.", &[&folder])),
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
            anyhow!(trf("Files in {} can't be written: {}", &[&folder, &e]))
        }
        _ => anyhow!(trf("Writing to {} failed: {}", &[&folder, &e])),
    }
}

/// A small web server that misbehaves on request.
#[cfg(test)]
pub mod test_server {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[derive(Default, Clone)]
    pub struct Behaviour {
        /// Send nothing more after this many bytes of the first answers ...
        pub stall_after: Option<usize>,
        /// ... or close the connection instead.
        pub drop_after: Option<usize>,
        /// How many answers misbehave.
        pub bad_answers: usize,
        /// Answer with this status instead.
        pub status: Option<&'static str>,
        /// Answer with a web page instead, like the login of a guest network.
        pub web_page: bool,
        /// Answer range requests with the whole file.
        pub ignore_range: bool,
        /// Pause after each 64 KB.
        pub delay: Duration,
    }

    pub struct Server {
        pub url: String,
        pub requests: Arc<AtomicUsize>,
    }

    pub fn serve(body: Vec<u8>, how: Behaviour) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/file.ipsw", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let count = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (body, how) = (body.clone(), how.clone());
                let bad = count.fetch_add(1, Ordering::SeqCst) < how.bad_answers;
                std::thread::spawn(move || answer(stream, &body, &how, bad));
            }
        });
        Server { url, requests }
    }

    fn answer(mut stream: std::net::TcpStream, body: &[u8], how: &Behaviour, bad: bool) {
        let mut start = 0;
        for line in BufReader::new(stream.try_clone().unwrap()).lines() {
            let line = line.unwrap_or_default().to_ascii_lowercase();
            if line.is_empty() {
                break;
            }
            if let Some(range) = line.strip_prefix("range: bytes=") {
                start = range.trim_end_matches('-').parse().unwrap_or(0);
            }
        }
        if let Some(status) = how.status.filter(|_| bad) {
            let _ = write!(stream, "HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n");
            return;
        }
        if how.web_page && bad {
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 5\r\n\r\nlogin"
            );
            return;
        }
        if how.ignore_range {
            start = 0;
        }
        let total = body.len();
        let head = match start {
            0 => format!("HTTP/1.1 200 OK\r\nContent-Length: {total}\r\n"),
            s if s >= total => format!(
                "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\n"
            ),
            s => format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {s}-{}/{total}\r\nContent-Length: {}\r\n",
                total - 1,
                total - s
            ),
        };
        let _ = write!(stream, "{head}Connection: close\r\n\r\n");
        let mut sent = 0;
        for chunk in body[start.min(total)..].chunks(64 * 1024) {
            if bad && how.drop_after.is_some_and(|n| sent >= n) {
                return;
            }
            if bad && how.stall_after.is_some_and(|n| sent >= n) {
                std::thread::sleep(Duration::from_secs(120));
                return;
            }
            if stream.write_all(chunk).is_err() {
                return;
            }
            sent += chunk.len();
            std::thread::sleep(how.delay);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_server::{serve, Behaviour};
    use super::*;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn part(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("obsidia-dl-{}-{name}", std::process::id()));
        let _ = fs::remove_file(&path);
        path
    }

    fn body(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 31 % 251) as u8).collect()
    }

    fn get(url: &str, part: &Path, size: usize) -> Result<Vec<State>> {
        let client = crate::firmware::http().unwrap();
        let mut seen = Vec::new();
        fetch(
            &client,
            url,
            part,
            size as u64,
            &AtomicBool::new(false),
            &mut |s| seen.push(s),
        )?;
        Ok(seen)
    }

    #[test]
    fn continues_after_a_lost_connection() {
        let data = body(900_000);
        let path = part("lost");
        let server = serve(
            data.clone(),
            Behaviour {
                drop_after: Some(200_000),
                bad_answers: 2,
                ..Default::default()
            },
        );
        let seen = get(&server.url, &path, data.len()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), data);
        assert_eq!(server.requests.load(Ordering::SeqCst), 3);
        assert!(seen.iter().any(|s| s.reconnecting));
        assert_eq!(seen.last().unwrap().done, data.len() as u64);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn continues_after_a_server_that_went_silent() {
        let data = body(500_000);
        let path = part("silent");
        let server = serve(
            data.clone(),
            Behaviour {
                stall_after: Some(100_000),
                bad_answers: 1,
                ..Default::default()
            },
        );
        get(&server.url, &path, data.len()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), data);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn cancel_works_while_the_server_is_silent() {
        let data = body(500_000);
        let path = part("cancel");
        let server = serve(
            data.clone(),
            Behaviour {
                stall_after: Some(100_000),
                bad_answers: 9,
                ..Default::default()
            },
        );
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            stop.store(true, Ordering::Relaxed);
        });
        let started = Instant::now();
        let client = crate::firmware::http().unwrap();
        let size = data.len() as u64;
        let error = fetch(&client, &server.url, &path, size, &cancel, &mut |_| {}).unwrap_err();
        assert!(is_cancelled(&error), "{error:#}");
        assert!(started.elapsed() < Duration::from_millis(1500));
        // what was received stays there to be continued later
        assert!(length(&path) > 0);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_complete_file_is_not_an_error() {
        let data = body(100_000);
        let path = part("complete");
        fs::write(&path, &data).unwrap();
        let server = serve(data.clone(), Behaviour::default());
        // the size is unknown, so the server has to say that nothing is left
        get(&server.url, &path, 0).unwrap();
        assert_eq!(fs::read(&path).unwrap(), data);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn starts_over_if_the_rest_does_not_fit() {
        let data = body(100_000);
        for (name, existing, size) in [("longer", 150_000, 0), ("longer-known", 150_000, 100_000)] {
            let path = part(name);
            fs::write(&path, body(existing)).unwrap();
            let server = serve(data.clone(), Behaviour::default());
            get(&server.url, &path, size).unwrap();
            assert_eq!(fs::read(&path).unwrap(), data, "{name}");
            fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn accepts_servers_that_cannot_continue() {
        let data = body(300_000);
        let path = part("norange");
        fs::write(&path, &data[..100_000]).unwrap();
        let server = serve(
            data.clone(),
            Behaviour {
                ignore_range: true,
                ..Default::default()
            },
        );
        get(&server.url, &path, data.len()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), data);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn retries_a_busy_server_but_not_a_missing_file() {
        let data = body(1000);
        let busy = Behaviour {
            status: Some("503 Service Unavailable"),
            bad_answers: 2,
            ..Default::default()
        };
        let path = part("busy");
        let server = serve(data.clone(), busy);
        get(&server.url, &path, data.len()).unwrap();
        fs::remove_file(&path).unwrap();

        let missing = Behaviour {
            status: Some("404 Not Found"),
            bad_answers: 9,
            ..Default::default()
        };
        let server = serve(data.clone(), missing);
        let error = get(&server.url, &path, data.len()).unwrap_err();
        assert!(error.to_string().contains("404"), "{error:#}");
        assert_eq!(server.requests.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn gives_up_with_a_reason() {
        // nobody listens on this port
        let error = get("http://127.0.0.1:9/file.ipsw", &part("offline"), 1000).unwrap_err();
        let text = error.to_string();
        assert!(text.contains("No connection to 127.0.0.1"), "{text}");
    }

    #[test]
    fn reads_content_ranges() {
        assert_eq!(
            parse_content_range("bytes 100-999/1000"),
            Some((Some(100), Some(1000)))
        );
        assert_eq!(
            parse_content_range("bytes */1000"),
            Some((None, Some(1000)))
        );
        assert_eq!(parse_content_range("bytes 5-9/*"), Some((Some(5), None)));
        assert_eq!(parse_content_range("nonsense"), None);
    }
}
