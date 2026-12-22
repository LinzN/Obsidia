//! What happens if Obsidia itself crashes: the reason is written down, and a
//! device that is being worked on is not left alone.

use crate::clock;
use crate::firmware;
use crate::i18n::trf;
use std::fs::OpenOptions;
use std::io::Write;
use std::panic::PanicHookInfo;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

static WORKING: AtomicUsize = AtomicUsize::new(0);

/// Exists while a device is being worked on.
pub struct Working(());

impl Working {
    pub fn new() -> Self {
        WORKING.fetch_add(1, Ordering::Relaxed);
        Working(())
    }
}

impl Drop for Working {
    fn drop(&mut self) {
        WORKING.fetch_sub(1, Ordering::Relaxed);
    }
}

fn is_working() -> bool {
    WORKING.load(Ordering::Relaxed) > 0
}

/// Writes a report about every crash. If it is the window that crashed, the
/// user is told, too.
pub fn install() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default(info);
        let file = write_report(info);
        if std::thread::current().name() == Some("main") {
            tell(file);
        }
    }));
}

fn write_report(info: &PanicHookInfo) -> Option<PathBuf> {
    /// Something that is repeated again and again must not fill the drive.
    const LIMIT: usize = 20;
    static REPORTS: AtomicUsize = AtomicUsize::new(0);
    let path = firmware::log_dir().ok()?.join("obsidia-crash.log");
    if REPORTS.fetch_add(1, Ordering::Relaxed) < LIMIT {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .ok()?;
        let thread = std::thread::current();
        let _ = writeln!(
            file,
            "{} Obsidia {} on {} {}, thread {}:\n{info}\n",
            clock::now(),
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            thread.name().unwrap_or("?"),
        );
    }
    Some(path)
}

/// Tells the user why Obsidia does not open. Without a console nothing would
/// happen at all.
pub fn no_window(e: &anyhow::Error) {
    show(trf(
        "Obsidia can't open its window. Install the current driver of the graphics card and try again.\n\n{}",
        &[&format!("{e:#}")],
    ));
}

/// Shows a message and waits until it is closed.
fn show(text: String) {
    let show = move || {
        rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Error)
            .set_title("Obsidia")
            .set_description(text)
            .show();
    };
    if cfg!(target_os = "macos") {
        show(); // only possible on this thread
    } else {
        // on this thread it would call the crashed window again
        let _ = std::thread::spawn(show).join();
    }
}

/// Shows a message. Obsidia ends as soon as it is closed, and with it
/// everything that is still running.
fn tell(file: Option<PathBuf>) {
    let file = file.map(|f| f.display().to_string()).unwrap_or_default();
    let text = if is_working() {
        trf(
            "The window of Obsidia has crashed, but the device is still being worked on. Leave it connected and leave this message open until the device has restarted.\n\nPlease report the error with this file: {}",
            &[&file],
        )
    } else {
        trf(
            "Obsidia has crashed. Please report the error with this file: {}",
            &[&file],
        )
    };
    let start = Instant::now();
    show(text);
    // Some Linux systems can't show it. Then at least finish the work.
    if start.elapsed() < Duration::from_secs(1) {
        while is_working() && start.elapsed() < Duration::from_secs(60 * 60) {
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}
