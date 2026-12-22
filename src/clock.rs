//! Local date and time for file names, logs and lists.

use jiff::ZonedDateTime;
use std::time::SystemTime;

/// For file names: `2026-12-22_20-45-10`. Sorts by age.
pub fn stamp() -> String {
    ZonedDateTime::now()
        .strftime("%Y-%m-%d_%H-%M-%S")
        .to_string()
}

/// For log lines: `20:45:10`.
pub fn time() -> String {
    ZonedDateTime::now().strftime("%H:%M:%S").to_string()
}

/// For reports and log files: `2026-12-22 20:45:10`.
pub fn now() -> String {
    ZonedDateTime::now()
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string()
}

/// For lists: `2026-12-22 20:45`, or nothing if `time` is out of range.
pub fn minute(time: SystemTime) -> String {
    ZonedDateTime::try_from(time).map_or_else(
        |_| String::new(),
        |time| time.strftime("%Y-%m-%d %H:%M").to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn dates_are_readable_and_sort_by_age() {
        let digits = |text: String| text.replace(|c: char| c.is_ascii_digit(), "0");
        assert_eq!(digits(stamp()), "0000-00-00_00-00-00");
        assert_eq!(digits(time()), "00:00:00");
        assert_eq!(digits(now()), "0000-00-00 00:00:00");
        let day = Duration::from_secs(24 * 60 * 60);
        let first = minute(SystemTime::UNIX_EPOCH + day);
        assert!(first.starts_with("1970-01-0"), "{first}");
        assert!(first < minute(SystemTime::now()));
    }
}
