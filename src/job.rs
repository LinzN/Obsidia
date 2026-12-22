//! Long operations on a device: what they tell the window or the command line
//! while they run, and running the tools that do the work.

use crate::device;
use crate::download;
use crate::i18n::tr;
use anyhow::Result;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A tool that prints nothing for so long is waiting for the device.
const SILENCE: Duration = Duration::from_secs(5 * 60);

pub enum Event {
    /// A line for the log.
    Log(String),
    /// What is happening, and how much of it is done in percent.
    Status(String, Option<f32>),
    /// What the user has to do now, it does not go on without. The device may
    /// be disconnected for it.
    Action(String),
    /// How far the tool is with its current step.
    Percent(f32),
}

#[derive(Clone)]
pub struct Report(Arc<dyn Fn(Event) + Send + Sync>);

impl Report {
    pub fn new(receiver: impl Fn(Event) + Send + Sync + 'static) -> Self {
        Report(Arc::new(receiver))
    }

    pub fn send(&self, event: Event) {
        (self.0)(event);
    }

    pub fn log(&self, line: impl Into<String>) {
        self.send(Event::Log(line.into()));
    }

    pub fn status(&self, text: impl Into<String>) {
        self.send(Event::Status(text.into(), None));
    }

    pub fn ask(&self, text: impl Into<String>) {
        self.send(Event::Action(text.into()));
    }

    pub fn progress(&self, text: impl Into<String>, percent: Option<f32>) {
        self.send(Event::Status(text.into(), percent));
    }
}

impl Report {
    /// Puts `prefix` in front of every status, e.g. which device it is about.
    pub fn prefixed(&self, prefix: String) -> Report {
        if prefix.is_empty() {
            return self.clone();
        }
        let report = self.clone();
        Report::new(move |event| {
            report.send(match event {
                Event::Status(text, percent) => Event::Status(format!("{prefix}{text}"), percent),
                Event::Action(text) => Event::Action(format!("{prefix}{text}")),
                other => other,
            });
        })
    }
}

/// Runs a tool that works on a device for a longer time and returns its exit
/// code. Nothing else may use the devices meanwhile, not even another copy of
/// Obsidia. Everything it prints is logged and collected in `lines`; what it
/// wants the user to do is shown as the status.
pub fn run_tool(
    cmd: Command,
    lines: &Arc<Mutex<Vec<String>>>,
    cancel: &AtomicBool,
    report: &Report,
) -> Result<Option<i32>> {
    let lock = device::exclusive()?;
    let heard = Arc::new(Mutex::new(Instant::now()));
    let done = AtomicBool::new(false);
    let status = std::thread::scope(|scope| {
        scope.spawn(|| watch(&heard, &done, report));
        let (report, lines, heard) = (report.clone(), lines.clone(), heard.clone());
        let status = device::run_streaming(cmd, lock.stdin(), cancel, move |line| {
            if let Ok(mut heard) = heard.lock() {
                *heard = Instant::now();
            }
            if let Some(percent) = parse_percent(&line) {
                report.send(Event::Percent(percent));
                if is_progress_bar(&line) {
                    return; // thousands of lines that say nothing else
                }
            }
            let request = user_request(&line);
            if let Ok(mut lines) = lines.lock() {
                lines.push(line.clone());
            }
            report.log(line);
            if let Some(request) = request {
                report.status(request);
            }
        });
        done.store(true, Ordering::Relaxed);
        status
    })?;
    // Ctrl+C reaches the tool as well. It may have stopped before Obsidia
    // noticed, and some tools report success then.
    download::check(cancel)?;
    Ok(status.code())
}

/// Tells the user what to do if nothing happens for a long time.
fn watch(heard: &Mutex<Instant>, done: &AtomicBool, report: &Report) {
    let mut told = false;
    while !done.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(100));
        let silent = heard.lock().map(|h| h.elapsed()).unwrap_or_default();
        if silent < SILENCE {
            told = false;
        } else if !told {
            told = true;
            report.status(tr(
                "The device has not answered for 5 minutes. Some steps take this long, so leave it connected. If nothing changes in the next 15 minutes, stop and start again.",
            ));
        }
    }
}

/// What a tool wants the user to do on the device. It would get lost in the
/// log.
fn user_request(line: &str) -> Option<&'static str> {
    let line = line.to_lowercase();
    if line.contains("please trust this computer") {
        Some(tr("Unlock the device and confirm \"Trust this computer\"."))
    } else if line.contains("please unlock the device") {
        Some(tr("Unlock the device to continue."))
    } else if line.contains("enter your passcode")
        || line.contains("waiting for passcode")
        || line.contains("entering the passcode")
    {
        Some(tr("Enter the passcode on the device to continue."))
    } else {
        None
    }
}

/// `[=====     ]  42.5%` or `Uploading filesystem:  42.5%`
fn is_progress_bar(line: &str) -> bool {
    let number = |text: &str| text.trim().parse::<f32>().is_ok();
    line.contains("[=")
        || line.contains("[ ")
        || line
            .trim()
            .strip_suffix('%')
            .and_then(|l| l.rsplit_once(':'))
            .is_some_and(|(_, value)| number(value))
}

/// The percentage at the end of a line like `Sending filesystem ... 42.5%`.
pub fn parse_percent(line: &str) -> Option<f32> {
    let end = line.rfind('%')?;
    let start = line[..end]
        .rfind(|c: char| !(c.is_ascii_digit() || c == '.'))
        .map_or(0, |i| {
            i + line[i..].chars().next().map_or(1, char::len_utf8)
        });
    line[start..end]
        .parse::<f32>()
        .ok()
        .filter(|p| (0.0..=100.0).contains(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_requests_to_the_user() {
        for (line, word) in [
            ("*** Device is not paired with this computer. Please trust this computer on the device to continue. ***", "Trust"),
            ("*** Device is locked. Please unlock the device to continue. ***", "Unlock"),
            ("* Please enter your passcode on the device.  The device will store a token   *", "passcode"),
            ("*** Waiting for passcode to be entered on the device ***", "passcode"),
            ("Please confirm enabling the backup encryption by entering the passcode on the device.", "passcode"),
        ] {
            assert!(user_request(line).is_some_and(|r| r.contains(word)), "{line}");
        }
        assert_eq!(user_request("Sending filesystem ... 12%"), None);
    }

    #[test]
    fn finds_percentages() {
        assert_eq!(parse_percent("Sending filesystem:  42.5%"), Some(42.5));
        assert_eq!(parse_percent("[====   ] 7%"), Some(7.0));
        assert_eq!(parse_percent("100% done"), Some(100.0));
        assert_eq!(parse_percent("übertragen…12%"), Some(12.0));
        assert_eq!(parse_percent("250%"), None);
        assert_eq!(parse_percent("% nothing"), None);
        assert_eq!(parse_percent("no number"), None);
    }

    #[test]
    fn progress_bars_stay_out_of_the_log() {
        for line in [
            "[=================>              ]  42.5%",
            "[                                                  ]   0% Finished",
            "Uploading:  42.5%",
            "Cryptex1,SystemOS:   3.0%",
            "Verifying filesystem: 100.0%",
            "Receiving files [====      ] 12%",
        ] {
            assert!(
                parse_percent(line).is_some() && is_progress_bar(line),
                "{line}"
            );
        }
        for line in [
            "Install: VerifyingApplication (40%)",
            "Battery level: at 40%",
        ] {
            assert!(!is_progress_bar(line), "{line}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn passes_on_what_a_tool_says() {
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "printf 'Sending\\n[==  ] 20%%\\r[====] 100%%\\nPlease unlock the device\\n'; exit 3",
        ]);
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let report = Report::new(move |event| {
            sink.lock().unwrap().push(match event {
                Event::Log(line) => line,
                Event::Status(text, _) | Event::Action(text) => format!("> {text}"),
                Event::Percent(p) => format!("{p}"),
            })
        });
        let lines = Arc::new(Mutex::new(Vec::new()));
        let code = run_tool(cmd, &lines, &AtomicBool::new(false), &report).unwrap();
        assert_eq!(code, Some(3));
        assert_eq!(
            *lines.lock().unwrap(),
            ["Sending", "Please unlock the device"]
        );
        assert_eq!(
            *events.lock().unwrap(),
            [
                "Sending",
                "20",
                "100",
                "Please unlock the device",
                "> Unlock the device to continue."
            ]
        );
    }
}
