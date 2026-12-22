//! Flashing: the checks before anything on a device changes, running
//! idevicerestore, finding out how it really ended, and starting over after a
//! lost connection. Used by the window and the command line.

use crate::device::{self, Device, ServiceState};
use crate::download::{self, is_cancelled};
use crate::firmware::{self, version_key, Firmware, Progress};
use crate::guides::Family;
use crate::i18n::{tr, trf};
use crate::ipsw::IpswInfo;
use crate::job::{self, Event, Report};
use crate::{clock, drivers};
use anyhow::{anyhow, bail, Result};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

const ATTEMPTS: u32 = 3;
/// How long the user gets to connect or restart a device.
const PATIENCE: Duration = Duration::from_secs(10 * 60);

#[derive(Clone)]
pub enum Source {
    Firmware(Firmware),
    File(PathBuf),
}

pub struct Order {
    /// Flashed one after another.
    pub targets: Vec<Device>,
    pub source: Source,
    /// Delete everything; otherwise apps and data are kept.
    pub erase: bool,
    /// Start over if the connection was lost.
    pub retry: bool,
    /// Detailed output of idevicerestore.
    pub debug: bool,
}

/// Flashes the devices of the order and returns what to tell the user.
/// Setting `cancel` stops within a few seconds.
pub fn run(order: Order, cancel: &AtomicBool, report: &Report) -> Result<String> {
    for dev in &order.targets {
        // without a number idevicerestore takes whichever device it finds
        if device::parse_ecid(&dev.ecid).is_none() && dev.udid.is_empty() {
            bail!(trf(
                "{} can't be told apart from other devices, because it does not report its number. Disconnect it and connect it again.",
                &[&dev.label()]
            ));
        }
    }
    check_computer()?;

    let ipsw = match &order.source {
        Source::File(path) => path.clone(),
        Source::Firmware(fw) => {
            check_tool(&fw.version)?;
            fetch(fw, cancel, report)?
        }
    };
    let info = inspect(&ipsw, &order, cancel, report)?;
    check_space(&info)?;

    let count = order.targets.len();
    let mut failed = Vec::new();
    for (i, dev) in order.targets.iter().enumerate() {
        let prefix = if count > 1 {
            trf("Device {} of {} ({}): ", &[&(i + 1), &count, &dev.label()])
        } else {
            String::new()
        };
        let report = recorded(report, dev, &ipsw, order.erase).prefixed(prefix);
        report.log(format!("=== {} ===", dev.label()));
        let job = Job {
            ipsw: &ipsw,
            erase: order.erase,
            debug: order.debug,
            attempts: if order.retry { ATTEMPTS } else { 1 },
            cancel,
            report,
        };
        match job.flash(dev) {
            Ok(()) => job.report.log(format!("{}: finished", dev.label())),
            Err(e) if is_cancelled(&e) || count == 1 => {
                job.report.log(format!("{}: {e}", dev.label()));
                return Err(e);
            }
            Err(e) => {
                job.report.log(format!("{} failed: {e:#}", dev.label()));
                failed.push(format!("{}: {e:#}", dev.label()));
            }
        }
    }
    if !failed.is_empty() {
        bail!(trf(
            "{} of {} devices failed - {}",
            &[&failed.len(), &count, &failed.join("; ")]
        ));
    }
    Ok(if count == 1 {
        tr("Flashing completed successfully - the device will now reboot.").into()
    } else {
        trf(
            "All {} devices were flashed successfully and will now reboot.",
            &[&count],
        )
    })
}

/// Problems with this computer. They are better solved before a long
/// download than after it.
fn check_computer() -> Result<()> {
    if let Some(problem) = device::unusable_tools().into_iter().next() {
        bail!(problem);
    }
    match device::apple_service_state() {
        Some(ServiceState::Missing) => bail!(tr(
            "Apple Mobile Device Support is not installed. Install the Apple drivers first (Toolbox)."
        )),
        Some(ServiceState::Stopped) => bail!(tr(
            "The Apple Mobile Device Service is not running. Start it in services.msc or restart the computer."
        )),
        _ => Ok(()),
    }
}

fn check_tool(version: &str) -> Result<()> {
    if version_key(version) >= version_key("16") && device::restore_tool_is_old() {
        bail!(trf(
            "The installed idevicerestore is too old for version {}, the restore would fail half-way. The packages on the release page of Obsidia contain a current one.",
            &[&version]
        ));
    }
    Ok(())
}

pub fn progress_text(progress: &Progress) -> &'static str {
    match progress {
        Progress::Downloading { .. } => tr("Downloading firmware ..."),
        Progress::Reconnecting { .. } => tr("Connection lost - trying again ..."),
        Progress::Verifying { .. } => tr("Verifying firmware ..."),
    }
}

/// Passes on the progress a few times per second.
fn throttled(report: &Report) -> impl FnMut(Progress) + '_ {
    let mut last: Option<Instant> = None;
    move |p| {
        if last.is_none_or(|t| t.elapsed() > Duration::from_millis(200)) {
            last = Some(Instant::now());
            report.progress(progress_text(&p), p.percent());
        }
    }
}

fn fetch(fw: &Firmware, cancel: &AtomicBool, report: &Report) -> Result<PathBuf> {
    report.log(format!("Firmware: {}", fw.file_name()));
    firmware::download(fw, cancel, throttled(report))
}

/// Whether firmware with this version for these products can be installed.
pub fn check_fit(version: &str, products: &[String], dev: &Device, erase: bool) -> Result<()> {
    let known = !products.is_empty() && dev.product != "?";
    if known && !products.contains(&dev.product) {
        bail!(trf(
            "This firmware is not made for {} ({}).",
            &[&dev.label(), &dev.product]
        ));
    }
    // idevicerestore only warns about this if it is run by hand
    let current = dev.version.as_deref().unwrap_or_default();
    if !erase && !version.is_empty() && version_key(version) < version_key(current) {
        bail!(trf(
            "{} runs version {}. Going back to {} is only possible with \"Erase\", otherwise the data would be damaged.",
            &[&dev.label(), &current, &version]
        ));
    }
    Ok(())
}

/// Makes sure that the file is undamaged, made for these devices and still
/// signed by Apple.
fn inspect(ipsw: &Path, order: &Order, cancel: &AtomicBool, report: &Report) -> Result<IpswInfo> {
    let info = firmware::describe(ipsw)?;
    check_tool(&info.version)?;
    for dev in &order.targets {
        check_fit(&info.version, &info.products, dev, order.erase)?;
    }

    let product = order
        .targets
        .iter()
        .map(|d| &d.product)
        .find(|p| *p != "?")
        .or(info.products.first());
    // Apple can stop signing a version at any time, so ask again
    report.status(tr("Checking whether Apple still signs this version ..."));
    let list = product.map(|p| firmware::fetch_device_info(p));
    let listed = match &list {
        Some(Ok(list)) => list.firmwares.iter().find(|f| f.buildid == info.build),
        Some(Err(e)) => {
            // the restore itself asks Apple, before it changes anything
            report.log(format!("Could not check the signing status: {e:#}"));
            None
        }
        None => None,
    };
    if listed.is_some_and(|f| !f.signed) {
        bail!(trf(
            "Apple no longer signs version {} for this device, so it can't be installed any more. Choose the newest version.",
            &[&info.version]
        ));
    }
    let checksum = listed
        .and_then(|f| f.sha1sum.clone())
        .or_else(|| firmware::known_checksum(ipsw));
    let good = firmware::verify(
        ipsw,
        checksum.as_deref(),
        Some(&info.build),
        cancel,
        &mut throttled(report),
    )?;
    if !good {
        bail!(tr(
            "The firmware file is damaged (wrong checksum). Delete it and download it again."
        ));
    }
    Ok(info)
}

/// Fails early if the system image can't be unpacked.
fn check_space(info: &IpswInfo) -> Result<()> {
    const RESERVE: u64 = 1024 * 1024 * 1024;
    if info.unpacked > 0 {
        firmware::require_space(&std::env::temp_dir(), info.unpacked + RESERVE)?;
    }
    Ok(())
}

/// Writes everything that is reported into a file as well. Line by line, so
/// it is complete even if the computer crashes.
fn recorded(report: &Report, dev: &Device, ipsw: &Path, erase: bool) -> Report {
    let number = dev.serial.as_deref().unwrap_or(&dev.ecid);
    let name = format!("restore-{}-{}.log", clock::stamp(), firmware::plain(number));
    let file = firmware::log_dir().and_then(|dir| {
        let path = dir.join(name);
        Ok((File::create(&path)?, path))
    });
    let (mut file, path) = match file {
        Ok(file) => file,
        Err(e) => {
            report.log(format!("No log file: {e:#}"));
            return report.clone();
        }
    };
    let _ = writeln!(
        file,
        "Obsidia {} on {} {}\nTime:     {}\nDevice:   {} {} [{}]\nECID:     {}\nSystem:   {} {}\nFirmware: {}\nMode:     {}\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        clock::now(),
        dev.label(),
        dev.product,
        dev.mode,
        dev.ecid,
        dev.version.as_deref().unwrap_or("?"),
        dev.build.as_deref().unwrap_or(""),
        ipsw.display(),
        if erase { "erase" } else { "keep data" },
    );
    report.log(format!("Log file: {}", path.display()));
    let (file, report) = (Mutex::new(file), report.clone());
    Report::new(move |event| {
        let text = match &event {
            Event::Log(line) => Some(line.clone()),
            Event::Status(text, None) => Some(format!("> {text}")),
            Event::Status(..) | Event::Percent(_) => None,
        };
        if let (Some(text), Ok(mut file)) = (text, file.lock()) {
            let _ = writeln!(file, "{} {text}", clock::time());
        }
        report.send(event);
    })
}

struct Job<'a> {
    ipsw: &'a Path,
    erase: bool,
    debug: bool,
    attempts: u32,
    cancel: &'a AtomicBool,
    report: Report,
}

impl Job<'_> {
    fn flash(&self, dev: &Device) -> Result<()> {
        let mut dev = self.find(dev)?;
        // whether the restore itself had started, in any attempt
        let mut changed = false;
        let mut attempt = 1;
        loop {
            self.wait_for_apple_apps()?;
            self.report.status(if attempt > 1 {
                trf(
                    "Preparing device (attempt {} of {}) ...",
                    &[&attempt, &self.attempts],
                )
            } else {
                tr("Preparing device ...").to_string()
            });
            let lines = Arc::new(Mutex::new(Vec::new()));
            let result = self.attempt(&dev, &lines);
            let lines = std::mem::take(&mut *lines.lock().unwrap_or_else(|e| e.into_inner()));
            changed |= has_changed(&lines);
            let code = match result {
                Ok(code) => code,
                Err(e) if is_cancelled(&e) => return Err(e.context(aftermath(changed, self.erase))),
                Err(e) => return Err(e),
            };
            if code == Some(0) && has_finished(&lines) {
                return Ok(());
            }

            let failure = diagnose(&lines, code);
            if !failure.retry || attempt >= self.attempts || dev.ecid.is_empty() {
                let mut text = failure.text;
                if attempt > 1 {
                    text = trf("{} Obsidia tried it {} times.", &[&text, &attempt]);
                }
                bail!("{text} {}", aftermath(changed, self.erase));
            }
            self.report
                .log(format!("Attempt {attempt} failed: {}", failure.text));
            if failure.reset {
                // often clears a stuck connection in recovery mode
                self.report.log("Resetting the USB connection");
                device::reset_recovery_usb(&dev.ecid);
                download::pause(Duration::from_secs(3), self.cancel)?;
            }
            dev = self.wait_for_return(&dev).map_err(|e| {
                if is_cancelled(&e) {
                    e.context(aftermath(changed, self.erase))
                } else {
                    anyhow!("{} {e:#}", failure.text)
                }
            })?;
            attempt += 1;
        }
    }

    /// The device as it is now. It may have been unplugged or restarted
    /// during the download.
    fn find(&self, dev: &Device) -> Result<Device> {
        if dev.ecid.is_empty() {
            return Ok(dev.clone());
        }
        let wait = |time| device::wait_for_device(&dev.ecid, time, self.cancel);
        if let Some(found) = wait(Duration::from_secs(15))? {
            return Ok(found);
        }
        self.report.status(trf(
            "Connect {} again - Obsidia continues automatically",
            &[&dev.label()],
        ));
        wait(PATIENCE)?.ok_or_else(|| {
            let found = device::all_devices().unwrap_or_default();
            let reason = device::connection_problem(&found);
            anyhow!(
                "{} {}",
                trf("{} is no longer connected.", &[&dev.label()]),
                reason.unwrap_or_default()
            )
        })
    }

    /// The Apple Devices app and iTunes grab every device in recovery mode,
    /// the firmware can't be uploaded then.
    fn wait_for_apple_apps(&self) -> Result<()> {
        let mut shown = false;
        loop {
            let apps = device::blocking_apple_apps();
            if apps.is_empty() {
                return Ok(());
            }
            if !shown {
                shown = true;
                self.report.status(trf(
                    "Close {} (in the Task Manager, if necessary) - Obsidia continues automatically",
                    &[&apps.join(" + ")],
                ));
            }
            download::pause(Duration::from_secs(2), self.cancel)?;
        }
    }

    /// Runs idevicerestore once and collects everything it says. Returns the
    /// exit code.
    fn attempt(&self, dev: &Device, lines: &Arc<Mutex<Vec<String>>>) -> Result<Option<i32>> {
        let dir = firmware::log_dir()?;
        let cmd = command(dev, self.ipsw, self.erase, self.debug, &dir)?;
        let started = SystemTime::now();
        let report = self.report.clone();
        let steps = Report::new(move |event| {
            let step = match &event {
                Event::Log(line) => step(line),
                _ => None,
            };
            report.send(event);
            if let Some(step) = step {
                report.status(step);
            }
        });
        let result = job::run_tool(cmd, lines, self.cancel, &steps);
        if let Ok(mut lines) = lines.lock() {
            lines.extend(tool_log(&dir, started));
        }
        result
    }

    /// Waits until the device is back after a failed attempt.
    fn wait_for_return(&self, dev: &Device) -> Result<Device> {
        self.report
            .status(tr("Waiting for the device to reconnect ..."));
        let wait = |time| device::wait_for_device(&dev.ecid, time, self.cancel);
        let mut found = wait(Duration::from_secs(60))?;
        if found.is_none() {
            // A device that lost the connection in restore mode keeps showing
            // the progress bar and never comes back on its own.
            let steps = Family::from_product(&dev.product)
                .map(|f| {
                    let steps = f.recovery_steps().iter().map(|s| tr(s));
                    steps.collect::<Vec<_>>().join(" ")
                })
                .unwrap_or_default();
            self.report.log(format!(
                "The device did not come back by itself. Force restart it into recovery mode: {steps}"
            ));
            self.report.status(tr(
                "Force restart the device into recovery mode - Obsidia continues automatically",
            ));
            found = wait(PATIENCE)?;
        }
        let Some(found) = found else {
            bail!(tr(
                "The device did not reconnect within 10 minutes. Put it into recovery or DFU mode and try again."
            ));
        };
        self.report
            .log(format!("The device is back in {} mode", found.mode));
        // give it time to settle
        download::pause(Duration::from_secs(5), self.cancel)?;
        Ok(found)
    }
}

/// `idevicerestore` for exactly this device.
fn command(dev: &Device, ipsw: &Path, erase: bool, debug: bool, dir: &Path) -> Result<Command> {
    let mut cmd = device::tool_cmd("idevicerestore")?;
    if erase {
        cmd.arg("-e");
    }
    match device::parse_ecid(&dev.ecid) {
        Some(ecid) => cmd.args(["-i", &format!("0x{ecid:X}")]),
        None => cmd.args(["-u", &dev.udid]),
    };
    if debug {
        cmd.arg("-d");
    }
    // it writes its own detailed log into the working directory
    cmd.arg(std::path::absolute(ipsw).unwrap_or_else(|_| ipsw.to_path_buf()))
        .current_dir(dir);
    Ok(cmd)
}

/// Newer versions of idevicerestore mark errors only in a log file they write
/// into the working directory (`restore_<ecid>_<time>.log`).
fn tool_log(dir: &Path, since: SystemTime) -> Vec<String> {
    const LAST_PART: u64 = 4 * 1024 * 1024;
    let since = since - Duration::from_secs(2);
    let newest = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with("restore_") && name.ends_with(".log")
        })
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .filter(|(changed, _)| *changed >= since)
        .max();
    let read = |path: PathBuf| -> std::io::Result<Vec<u8>> {
        let mut file = File::open(path)?;
        let start = file.metadata()?.len().saturating_sub(LAST_PART);
        file.seek(SeekFrom::Start(start))?;
        let mut text = Vec::new();
        file.read_to_end(&mut text)?;
        Ok(text)
    };
    let text = newest.and_then(|(_, path)| read(path).ok());
    String::from_utf8_lossy(&text.unwrap_or_default())
        .lines()
        .map(String::from)
        .collect()
}

/// What idevicerestore is doing, in the words of the user. These are the steps
/// that take longer.
const STEPS: &[(&str, &str)] = &[
    (
        "Extracting filesystem from IPSW",
        "Unpacking the firmware ...",
    ),
    (
        "Entering recovery mode",
        "Starting the device in recovery mode ...",
    ),
    (
        "Waiting for device to enter restore mode",
        "Waiting until the device has started the restore system ...",
    ),
    (
        "About to restore device",
        "Preparing the storage of the device ...",
    ),
    ("Sending filesystem now", "Transferring the system ..."),
    ("Verifying restore (", "Checking the transferred system ..."),
    ("Flashing firmware (", "Installing the firmware ..."),
    ("Updating baseband (", "Updating the modem ..."),
    (
        "Migrating data (",
        "Transferring apps and data to the new system ...",
    ),
    ("Status: Restore Finished", "Finishing ..."),
];

fn step(line: &str) -> Option<&'static str> {
    let (_, text) = STEPS.iter().find(|(sign, _)| line.contains(sign))?;
    Some(tr(text))
}

/// The only proof that a device was flashed. The exit code is no help:
/// idevicerestore also reports success if it was interrupted.
fn has_finished(lines: &[String]) -> bool {
    lines.iter().any(|l| l.contains("Status: Restore Finished"))
}

/// From here on the old system is being replaced.
fn has_changed(lines: &[String]) -> bool {
    lines.iter().any(|l| l.contains("About to restore device"))
}

/// What state the device is in after a restore that did not finish.
fn aftermath(changed: bool, erase: bool) -> &'static str {
    match (changed, erase) {
        (false, _) => tr(
            "Nothing was deleted on the device. If it shows the recovery screen, choose \"Exit recovery\".",
        ),
        (true, true) => tr("The device has to be flashed again before it can be used."),
        (true, false) => tr(
            "The device has to be flashed again before it can be used. Choose \"Keep data\" again, the data is usually still there.",
        ),
    }
}

#[derive(Debug, PartialEq)]
struct Failure {
    text: String,
    /// Trying again can help.
    retry: bool,
    /// Reset the USB connection first.
    reset: bool,
}

enum After {
    Stop,
    Retry,
    /// Retry with a fresh USB connection.
    Reset,
}

/// Messages of idevicerestore (in lower case), what they mean and what to do.
const KNOWN: &[(&[&str], &str, After)] = &[
    (
        &[
            "file might be corrupt",
            "could not find all required components",
            "unable to extract",
            "cannot be opened",
            "unable to open ipsw",
        ],
        "The firmware file is incomplete or damaged. Delete it and download it again.",
        After::Stop,
    ),
    (
        &[
            "suitable for the current device",
            "matching build identity",
            "not compatible",
        ],
        "This firmware is not made for this device.",
        After::Stop,
    ),
    (
        &["device is locked", "password protected"],
        "The device is locked. Unlock it and start again.",
        After::Stop,
    ),
    (
        &["enter passcode", "stashbag"],
        "The passcode was not entered on the device in time. Start again and enter it when the device asks for it.",
        After::Stop,
    ),
    (
        &["user denied pairing"],
        "\"Trust this computer\" was declined on the device. Disconnect it, connect it again and confirm.",
        After::Stop,
    ),
    (
        &["failed to recover fdr data"],
        "The device rejects one of its own parts (iTunes calls this error 53). This usually means that the display, Touch ID or Face ID was repaired with a part that does not fit.",
        After::Stop,
    ),
    (
        &["baseband update failed"],
        "The firmware of the modem could not be installed. If this happens every time, the modem of the device is defective.",
        After::Retry,
    ),
    (
        &["status: disk failure"],
        "The device could not write to its storage. If this happens every time, the storage of the device is defective.",
        After::Retry,
    ),
    (
        &["usbmuxd is running"],
        "The system service for Apple devices does not answer. Disconnect the device and connect it again, or restart the computer.",
        After::Retry,
    ),
    (
        &["unable to upload", "to device", "operation unsupported by driver"],
        "The device does not accept data over USB. Close the Apple Devices app and iTunes, use a USB port directly on the computer and another cable, and restart the device into recovery or DFU mode.",
        After::Reset,
    ),
    (
        &[
            "did not disconnect",
            "did not reconnect",
            "failed to enter restore mode",
            "place device into restore mode",
            "image personalization failed",
        ],
        "The device did not start the restore system.",
        After::Retry,
    ),
    (
        &["discover device mode", "discover device type", "no device found"],
        "The device was not found.",
        After::Retry,
    ),
    (
        &["could not read data", "device disconnected", "connect to device"],
        "The connection to the device was lost. Use a USB port directly on the computer and another cable.",
        After::Retry,
    ),
];

/// Older versions unpack the system image next to the firmware file. If there
/// is no space left, other errors follow that would be misleading.
const DISK_FULL: &[&str] = &["no space left", "disk is full", "disk full"];

/// Lines that only say that it failed, not why.
const GENERIC: &[&str] = &[
    "unable to successfully restore device",
    "unable to restore device",
    "restore failed",
    "unable to proceed without a tss record",
    "can't continue without tss",
];

/// An error message: `ERROR: ...` in older versions of idevicerestore,
/// `20:45:10.123   <Error> ...` in the log file of newer ones, and the final
/// status the device reports.
fn problem(line: &str) -> Option<&str> {
    let text = if let Some((_, text)) = line.split_once("<Error>") {
        text
    } else if let Some((_, text)) = line.split_once("ERROR:") {
        text
    } else {
        &line[line
            .find("Status: ")
            .or_else(|| line.find("Unhandled status message"))?..]
    };
    Some(text.trim()).filter(|t| !t.is_empty())
}

/// Finds out why a restore failed.
fn diagnose(lines: &[String], code: Option<i32>) -> Failure {
    if let Some(failure) = signing_problem(lines) {
        return failure;
    }
    let mut problems: Vec<&str> = lines.iter().filter_map(|l| problem(l)).collect();
    if problems.is_empty() {
        // no log file and no marked errors, look at everything
        problems = lines.iter().map(|l| l.trim()).collect();
        problems.retain(|l| !l.is_empty());
    }
    // the last ones are closest to the cause
    let recent = || problems.iter().rev().copied();
    let says = |line: &str, signs: &[&str]| {
        let line = line.to_lowercase();
        signs.iter().any(|s| line.contains(s))
    };
    if let Some(line) = lines.iter().find(|l| says(l, DISK_FULL)) {
        return Failure {
            text: format!(
                "{} ({})",
                tr("The drive of this computer is full."),
                line.trim()
            ),
            retry: false,
            reset: false,
        };
    }
    for line in recent() {
        let Some((_, meaning, after)) = KNOWN.iter().find(|(signs, ..)| says(line, signs)) else {
            continue;
        };
        let reset = matches!(after, After::Reset);
        let mut text = format!("{} ({line})", tr(meaning));
        if reset && drivers::supported() {
            text = format!(
                "{} {text}",
                tr("Newer iPhones often need the classic iTunes drivers: Toolbox, Apple Drivers.")
            );
        }
        return Failure {
            text,
            retry: !matches!(after, After::Stop),
            reset,
        };
    }
    let specific = recent().find(|line| !says(line, GENERIC));
    let text = match (specific.or_else(|| recent().next()), code) {
        (Some(line), _) => trf("The restore failed: {}", &[&line]),
        (None, Some(0)) => {
            tr("The restore ended before the device confirmed that it is finished.").into()
        }
        (None, Some(code)) => trf("The restore failed with exit code {}.", &[&code]),
        (None, None) => tr("The restore tool crashed.").into(),
    };
    Failure {
        text,
        retry: true,
        reset: false,
    }
}

/// Every restore needs permission from Apple's server.
fn signing_problem(lines: &[String]) -> Option<Failure> {
    let answer = lines.iter().rev().find_map(|line| {
        let answer = line.split_once("TSS server returned:")?.1.trim();
        let status = answer.split_once("STATUS=")?.1;
        let status: String = status.chars().take_while(char::is_ascii_digit).collect();
        let message = answer.split_once("MESSAGE=").map_or(answer, |(_, m)| m);
        Some((status, message.trim().to_string()))
    });
    let failed = |line: &&String| {
        [
            "Unable to send TSS request",
            "TSS request failed",
            "Unable to get SHSH blobs",
        ]
        .iter()
        .any(|s| line.contains(s))
    };
    let (text, retry) = match answer {
        Some((status, message)) if matches!(status.as_str(), "69" | "94") => (
            trf(
                "Apple does not sign this firmware for this device. Choose the newest version. If that is refused as well, Obsidia or its restore tool is out of date. (status {}: {})",
                &[&status, &message],
            ),
            false,
        ),
        Some((status, message)) if status != "0" => (
            trf(
                "Apple's signing server refused the request: {} (status {}).",
                &[&message, &status],
            ),
            false,
        ),
        _ => {
            lines.iter().find(failed)?;
            (
                tr("Apple's signing server could not be reached. Check the internet connection, and whether a firewall, a VPN or a changed hosts file blocks gs.apple.com.").into(),
                true,
            )
        }
    };
    Some(Failure {
        text,
        retry,
        reset: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::Mode;

    fn lines(text: &str) -> Vec<String> {
        text.lines().map(|l| l.trim().to_string()).collect()
    }

    fn failure(text: &str) -> Failure {
        diagnose(&lines(text), Some(255))
    }

    #[test]
    fn steps_and_reasons_are_translated() {
        let reasons = KNOWN.iter().map(|(_, text, _)| text);
        for text in STEPS.iter().map(|(_, text)| text).chain(reasons) {
            assert!(crate::i18n::is_translated(text), "{text}");
        }
    }

    /// Output on the screen and the log file of the version that ships with
    /// Obsidia: only the log file says what is an error.
    #[test]
    fn understands_the_bundled_version() {
        let f = failure(
            "idevicerestore 1.0.0-296-ged14f06 (libirecovery 1.3.1, libtatsu 1.0.6)
             Could not make sure this firmware is suitable for the current device. Refusing to continue.
             20:45:10.101    <Info> Found device in Normal mode
             20:45:10.312   <Error> Could not make sure this firmware is suitable for the current device. Refusing to continue.",
        );
        assert!(
            f.text
                .starts_with("This firmware is not made for this device."),
            "{}",
            f.text
        );
        assert!(!f.retry);

        let f = failure(
            "20:45:10.312   <Error> Unable to send iBEC to device.
             20:45:10.313   <Error> Unable to place device into restore mode",
        );
        assert!(f.retry);
    }

    #[test]
    fn understands_older_versions() {
        let f = failure("ERROR: Unable to send iBEC component: Unable to upload data to device\nERROR: Unable to send iBEC to device.");
        assert!(
            f.text.contains("does not accept data over USB"),
            "{}",
            f.text
        );
        assert!(f.retry && f.reset);

        let f = failure("Unable to discover device mode. Please make sure a device is attached.");
        assert!(
            f.text.starts_with("The device was not found."),
            "{}",
            f.text
        );
        assert!(f.retry);
    }

    #[test]
    fn knows_when_apple_refuses() {
        let f = failure(
            "TSS server returned: STATUS=94&MESSAGE=This device isn't eligible for the requested build.
             ERROR: TSS request failed (status=94, message=This device isn't eligible for the requested build.)
             ERROR: Unable to send TSS request
             20:45:10.312   <Error> Unable to get SHSH blobs for this device",
        );
        assert!(f.text.starts_with("Apple does not sign"), "{}", f.text);
        assert!(f.text.contains("isn't eligible"), "{}", f.text);
        assert!(!f.retry);

        let f = failure(
            "Could not resolve host: gs.apple.com
             ERROR: TSS request failed: Could not resolve host: gs.apple.com (status=-1)
             ERROR: Unable to send TSS request",
        );
        assert!(f.text.contains("could not be reached"), "{}", f.text);
        assert!(f.retry);
    }

    #[test]
    fn a_full_drive_is_not_a_damaged_file() {
        let f = failure(
            "ERROR: fwrite: No space left on device
             ERROR: Unable to extract filesystem from IPSW",
        );
        assert!(
            f.text.starts_with("The drive of this computer is full"),
            "{}",
            f.text
        );
        assert!(!f.retry);
    }

    #[test]
    fn reports_defects_of_the_device() {
        let f = failure("Got status message\nStatus: Failed to recover FDR data.\n<Error> Unable to restore device\nRESTORE FAILED");
        assert!(f.text.contains("error 53"), "{}", f.text);
        assert!(!f.retry);
    }

    #[test]
    fn unknown_errors_are_shown_and_retried() {
        let f = failure("<Error> Something Apple invented yesterday\n<Error> Unable to successfully restore device");
        assert_eq!(
            f.text,
            "The restore failed: Something Apple invented yesterday"
        );
        assert!(f.retry);
        assert!(diagnose(&[], Some(1)).text.contains("exit code 1"));
        assert!(diagnose(&[], None).text.contains("crashed"));
    }

    /// Interrupted, idevicerestore prints DONE and exits with 0.
    #[test]
    fn done_is_not_finished() {
        assert!(!has_finished(&lines("About to restore device...\nDONE")));
        assert!(has_finished(&lines(
            "Got status message\nStatus: Restore Finished\nDONE"
        )));
        let f = diagnose(&[], Some(0));
        assert!(f.text.contains("before the device confirmed"), "{}", f.text);
    }

    fn device(product: &str, version: Option<&str>) -> Device {
        Device {
            mode: Mode::Normal,
            udid: "00008120-001319160286001E".into(),
            ecid: "0x1319160286001E".into(),
            product: product.into(),
            name: "Anna".into(),
            version: version.map(String::from),
            build: None,
            serial: Some("F2LXK1ABCD".into()),
            battery: None,
            capacity: None,
            trusted: Some(true),
        }
    }

    #[test]
    fn firmware_has_to_fit() {
        let products = ["iPhone15,2".to_string(), "iPhone15,3".to_string()];
        let check = |dev: &Device, erase| check_fit("18.2", &products, dev, erase);
        assert!(check(&device("iPhone15,2", Some("18.1.1")), false).is_ok());
        assert!(check(&device("iPhone14,5", Some("18.1.1")), true).is_err());
        // unknown in some states, idevicerestore checks it again
        assert!(check(&device("?", None), true).is_ok());
        // keeping the data only works in one direction
        assert!(check(&device("iPhone15,2", Some("18.2.1")), false).is_err());
        assert!(check(&device("iPhone15,2", Some("18.2.1")), true).is_ok());
        assert!(check(&device("iPhone15,2", Some("18.2")), false).is_ok());
        assert!(check(&device("iPhone15,2", Some("18.10")), false).is_err());
    }

    #[test]
    fn only_the_newest_log_of_this_run_counts() {
        let dir = std::env::temp_dir().join(format!("obsidia-toollog-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let now = SystemTime::now();
        fs::write(dir.join("restore_0013_1.log"), "old").unwrap();
        File::options()
            .write(true)
            .open(dir.join("restore_0013_1.log"))
            .unwrap()
            .set_modified(now - Duration::from_secs(600))
            .unwrap();
        assert!(tool_log(&dir, now).is_empty());
        fs::write(dir.join("restore_0013_2.log"), "a\nb\n").unwrap();
        fs::write(dir.join("restore-2026.log"), "own log").unwrap();
        assert_eq!(tool_log(&dir, now), ["a", "b"]);
        fs::remove_dir_all(dir).unwrap();
    }
}
