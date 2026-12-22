//! Screenshots, photo export, crash reports, the live system log and the
//! "Find My" state of a device.

use crate::clock::stamp;
use crate::device::{self, Device};
use crate::download::write_error;
use crate::i18n::{tr, trf};
use crate::job::{self, Report};
use anyhow::{bail, Result};
use indicatif::HumanBytes;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// File-name friendly device name.
fn device_label(dev: &Device) -> String {
    let base = if dev.name.is_empty() || dev.name == "?" {
        dev.serial.clone().unwrap_or_else(|| dev.udid.clone())
    } else {
        dev.name.clone()
    };
    base.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn output_dir(kind: &str) -> Result<PathBuf> {
    new_dir(crate::firmware::data_dir().join(kind))
}

fn new_dir(dir: PathBuf) -> Result<PathBuf> {
    std::fs::create_dir_all(&dir).map_err(|e| write_error(e, &dir.join("file")))?;
    Ok(dir)
}

/// Takes a screenshot. Needs the developer disk image on the device, which
/// is only available with Developer Mode on older iOS versions.
pub fn screenshot(dev: &Device) -> Result<PathBuf> {
    let path = output_dir("Screenshots")?.join(format!("{}-{}.png", device_label(dev), stamp()));
    let _lock = device::shared()?;
    let out = device::exec(
        "idevicescreenshot",
        &["-u", &dev.udid, &path.to_string_lossy()],
        Duration::from_secs(60),
    )?;
    if out.ok() && path.is_file() {
        return Ok(path);
    }
    if out
        .lines()
        .any(|l| l.contains("screenshotr") || l.contains("Developer disk image"))
    {
        bail!(tr(
            "The device does not offer screenshots. This needs Developer Mode and the developer disk image, which current tools only support up to iOS 16."
        ));
    }
    bail!(out.reason())
}

/// Copies the camera roll (`/DCIM`) into a new folder. Returns the folder and
/// the number and size of the files.
pub fn export_photos(
    dev: &Device,
    cancel: &AtomicBool,
    report: &Report,
) -> Result<(PathBuf, u64, u64)> {
    let mut cmd = device::tool_cmd("afcclient")?;
    let dir = new_dir(output_dir("Photos")?.join(format!("{}-{}", device_label(dev), stamp())))?;
    cmd.args(["-u", &dev.udid, "get", "-r", "/DCIM"]).arg(&dir);

    let lines = Arc::new(Mutex::new(Vec::new()));
    let done = AtomicBool::new(false);
    let result = std::thread::scope(|scope| {
        // the tool is silent, the growing folder shows how far it is
        scope.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                let (files, size) = count_files(&dir);
                report.status(trf(
                    "Copying photos ... {} files, {}",
                    &[&files, &HumanBytes(size)],
                ));
                for _ in 0..10 {
                    if !done.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        });
        let result = job::run_tool(cmd, &lines, cancel, report);
        done.store(true, Ordering::Relaxed);
        result
    });
    let (files, size) = count_files(&dir);
    if files == 0 {
        let _ = std::fs::remove_dir_all(&dir);
    }
    let code = result?;
    let lines = std::mem::take(&mut *lines.lock().unwrap_or_else(|e| e.into_inner()));
    let errors: Vec<&String> = lines
        .iter()
        .filter(|l| {
            let l = l.to_lowercase();
            ["error", "fail", "could not", "no device"]
                .iter()
                .any(|w| l.contains(w))
        })
        .collect();
    match (errors.first(), code) {
        (None, Some(0)) => Ok((dir, files, size)),
        (Some(error), _) if files > 0 => bail!(trf(
            "Not everything was copied: {} files are in {}, {} errors. The first one: {}",
            &[
                &files,
                &dir.display(),
                &errors.len(),
                &device::explain(error)
            ]
        )),
        (Some(error), _) => bail!(device::explain(error)),
        (None, Some(code)) => bail!(trf("The tool ended with exit code {}.", &[&code])),
        (None, None) => bail!(tr("The tool crashed.")),
    }
}

/// Number of files and bytes below `dir`, for progress display.
fn count_files(dir: &Path) -> (u64, u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (0, 0);
    };
    entries
        .flatten()
        .fold((0, 0), |(n, size), e| match e.file_type() {
            Ok(t) if t.is_dir() => {
                let (a, b) = count_files(&e.path());
                (n + a, size + b)
            }
            Ok(_) => (n + 1, size + e.metadata().map(|m| m.len()).unwrap_or(0)),
            Err(_) => (n, size),
        })
}

/// Copies the crash reports (they stay on the device). Returns the folder
/// and how many were copied and skipped.
pub fn crash_reports(
    dev: &Device,
    cancel: &AtomicBool,
    report: &Report,
) -> Result<(PathBuf, usize, usize)> {
    let mut cmd = device::tool_cmd("idevicecrashreport")?;
    let dir =
        new_dir(output_dir("CrashReports")?.join(format!("{}-{}", device_label(dev), stamp())))?;
    cmd.args(["-u", &dev.udid, "-k", "-e"]).arg(&dir);
    let lines = Arc::new(Mutex::new(Vec::new()));
    let result = job::run_tool(cmd, &lines, cancel, report);
    let lines = std::mem::take(&mut *lines.lock().unwrap_or_else(|e| e.into_inner()));
    let count = |word: &str| lines.iter().filter(|l| l.contains(word)).count();
    let (copied, skipped) = (count("Copy: "), count("Skipping..."));
    if copied == 0 {
        let _ = std::fs::remove_dir_all(&dir);
    }
    // it says "Done." even if nothing could be read
    if result? == Some(0) && (copied > 0 || skipped == 0) {
        return Ok((dir, copied, skipped));
    }
    let error = lines.iter().find(|l| {
        ["ERROR", "Skipping...", "No device"]
            .iter()
            .any(|w| l.contains(w))
    });
    match error.or(lines.last()) {
        Some(line) => bail!(device::explain(line)),
        None => bail!(tr("The tool crashed.")),
    }
}

/// Whether "Find My" is turned on, read from the `IsAssociated` key of the
/// `com.apple.fmip` lockdown domain (the device refuses to return the whole
/// domain). Returns the state and what the tool printed, for the log.
/// A restored device with Find My on needs the owner's Apple ID to be
/// activated again (Activation Lock).
pub fn find_my_enabled(dev: &Device) -> (Option<bool>, String) {
    let _lock = device::shared();
    let answer = device::exec(
        "ideviceinfo",
        &[
            "-u",
            &dev.udid,
            "-q",
            "com.apple.fmip",
            "-k",
            "IsAssociated",
        ],
        Duration::from_secs(15),
    );
    let raw = match answer {
        Ok(out) => out.lines().collect::<Vec<_>>().join(" "),
        Err(e) => format!("{e:#}"),
    };
    let state = match raw.as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    };
    (
        state,
        format!(
            "IsAssociated = {}",
            if raw.is_empty() { "(empty)" } else { &raw }
        ),
    )
}

/// A running `idevicesyslog`. Dropping it stops the process.
pub struct SysLog {
    child: Arc<Mutex<Option<Child>>>,
}

impl SysLog {
    /// `on_end` is called when the log stops by itself, e.g. because the
    /// device was disconnected, with what the tool said last.
    pub fn start(
        dev: &Device,
        on_line: impl Fn(String) + Send + 'static,
        on_end: impl FnOnce(String) + Send + 'static,
    ) -> Result<SysLog> {
        let mut cmd = device::tool_cmd("idevicesyslog")?;
        cmd.args(["-u", &dev.udid, "--no-colors", "-x"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| device::spawn_error("idevicesyslog", e))?;
        let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
            bail!("no output from idevicesyslog");
        };
        let errors = std::thread::spawn(move || {
            let mut text = Vec::new();
            let _ = stderr.take(64 * 1024).read_to_end(&mut text);
            String::from_utf8_lossy(&text).trim().to_string()
        });
        std::thread::spawn(move || {
            read_lines(BufReader::new(stdout), &on_line);
            on_end(errors.join().unwrap_or_default());
        });
        Ok(SysLog {
            child: Arc::new(Mutex::new(Some(child))),
        })
    }

    pub fn stop(&self) {
        if let Some(mut child) = self.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for SysLog {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Passes on every line. Apps write all kinds of bytes into the log, so it
/// must not stop at invalid characters.
fn read_lines(mut reader: impl std::io::BufRead, on_line: &impl Fn(String)) {
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
        let text = String::from_utf8_lossy(&line);
        if !text.trim().is_empty() {
            on_line(text.trim_end().to_string());
        }
        line.clear();
    }
}

/// Writes the collected log lines to `Documents/Obsidia/Logs`.
pub fn save_syslog(dev: &Device, lines: &[String]) -> Result<PathBuf> {
    let path =
        crate::firmware::log_dir()?.join(format!("syslog-{}-{}.txt", device_label(dev), stamp()));
    std::fs::write(&path, lines.join("\n")).map_err(|e| write_error(e, &path))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_does_not_stop_at_invalid_characters() {
        let lines = Mutex::new(Vec::new());
        read_lines(&b"one\n\xff\xfe two\r\n\nthree"[..], &|l| {
            lines.lock().unwrap().push(l)
        });
        let lines = lines.into_inner().unwrap();
        assert_eq!(lines.len(), 3);
        assert!(lines[1].ends_with(" two") && lines[2] == "three");
    }
}
