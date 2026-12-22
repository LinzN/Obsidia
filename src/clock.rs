//! Local date and time for file names, logs and lists.

use chrono::{DateTime, Local};
use std::time::SystemTime;

/// For file names: `2026-12-22_20-45-10`. Sorts by age.
pub fn stamp() -> String {
    Local::now().format("%Y-%m-%d_%H-%M-%S").to_string()
}

/// For log lines: `20:45:10`.
pub fn time() -> String {
    Local::now().format("%H:%M:%S").to_string()
}

/// For reports and log files: `2026-12-22 20:45:10`.
pub fn now() -> String {
    Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// For lists: `2026-12-22 20:45`.
pub fn minute(time: SystemTime) -> String {
    DateTime::<Local>::from(time)
        .format("%Y-%m-%d %H:%M")
        .to_string()
}
