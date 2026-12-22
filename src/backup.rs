//! Device backups made with `idevicebackup2`.
//!
//! Every backup lives in `<backup dir>/<UDID>` and carries an `Info.plist`
//! with the device details, a `Manifest.plist` that tells whether it is
//! encrypted, and a `Status.plist` that tells whether it was finished.

use crate::device::{self, Device, Mode};
use crate::download::{is_cancelled, write_error};
use crate::firmware::{self, version_key};
use crate::i18n::{tr, trf};
use crate::job::{self, Report};
use crate::{clock, media};
use anyhow::{bail, Result};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

/// A backup is not even started with less free space than this.
const RESERVE: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct BackupInfo {
    pub dir: PathBuf,
    /// UDID of the device the backup was made from.
    pub udid: String,
    pub device_name: String,
    pub product: String,
    pub version: String,
    pub serial: String,
    /// "YYYY-MM-DD HH:MM"
    pub date: String,
    pub size: u64,
    pub encrypted: bool,
    /// False if the backup was interrupted. It can't be restored then.
    pub complete: bool,
}

fn read_plist(path: &Path) -> Option<plist::Dictionary> {
    plist::Value::from_file(path).ok()?.into_dictionary()
}

fn string(dict: &plist::Dictionary, key: &str) -> String {
    dict.get(key)
        .and_then(|v| v.as_string())
        .unwrap_or_default()
        .to_string()
}

fn dir_size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => dir_size(&e.path()),
            Ok(_) => e.metadata().map(|m| m.len()).unwrap_or(0),
            Err(_) => 0,
        })
        .sum()
}

/// The device marks a backup as finished once it has sent everything.
fn is_complete(dir: &Path) -> bool {
    read_plist(&dir.join("Status.plist"))
        .is_some_and(|status| string(&status, "SnapshotState") == "finished")
}

/// All backups in `root`, newest first. Walks every backup to sum up its
/// size, so call it off the UI thread.
pub fn list(root: &Path) -> Vec<BackupInfo> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut list: Vec<BackupInfo> = entries
        .flatten()
        .filter_map(|e| {
            let dir = e.path();
            let info = read_plist(&dir.join("Info.plist"))?;
            let manifest = read_plist(&dir.join("Manifest.plist"));
            let status = read_plist(&dir.join("Status.plist")).unwrap_or_default();
            let date = status
                .get("Date")
                .or_else(|| info.get("Last Backup Date"))
                .and_then(|v| v.as_date())
                .map(|d| clock::minute(SystemTime::from(d)))
                .unwrap_or_default();
            Some(BackupInfo {
                udid: e.file_name().to_string_lossy().into_owned(),
                device_name: string(&info, "Device Name"),
                product: string(&info, "Product Type"),
                version: string(&info, "Product Version"),
                serial: string(&info, "Serial Number"),
                date,
                size: dir_size(&dir),
                encrypted: manifest
                    .and_then(|m| m.get("IsEncrypted").and_then(|v| v.as_boolean()))
                    .unwrap_or(false),
                complete: is_complete(&dir),
                dir,
            })
        })
        .collect();
    list.sort_by(|a, b| b.date.cmp(&a.date));
    list
}

/// Runs `idevicebackup2`. Its exit code is 0 after many failures too, so
/// only the message counts that it prints when everything worked.
fn run(cmd: Command, success: &str, cancel: &AtomicBool, report: &Report) -> Result<()> {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let code = job::run_tool(cmd, &lines, cancel, report)?;
    let lines = std::mem::take(&mut *lines.lock().unwrap_or_else(|e| e.into_inner()));
    if lines.iter().any(|l| l.contains(success)) {
        return Ok(());
    }
    bail!(diagnose(&lines, code));
}

/// Why a backup, a restore or a change of the encryption failed.
fn diagnose(lines: &[String], code: Option<i32>) -> String {
    let problem = lines
        .iter()
        .rev()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .find(|l| {
            let l = l.to_lowercase();
            ["errorcode", "error", "could not", "no device found", "invalid"]
                .iter()
                .any(|w| l.contains(w))
                // only says that it failed, not why
                && !l.contains("failed (error code")
        })
        .or_else(|| lines.iter().rev().map(|l| l.trim()).find(|l| !l.is_empty()));
    let Some(problem) = problem else {
        return match code {
            Some(code) => trf("The tool ended with exit code {}.", &[&code]),
            None => tr("The tool crashed.").into(),
        };
    };
    let lower = problem.to_lowercase();
    let known = |words: &[&str]| words.iter().any(|w| lower.contains(w));
    let meaning = if known(&["errorcode 105:", "free disk space"]) {
        tr("There is not enough free space for the backup.")
    } else if known(&["errorcode 211:", "find my"]) {
        tr("\"Find My\" has to be turned off on the device first (Settings, name at the top, Find My).")
    } else if known(&["errorcode 207:", "invalid password", "incorrect password"]) {
        tr("The backup password is wrong.")
    } else if known(&["errorcode 208:", "device locked"]) {
        tr("Unlock the device and try again.")
    } else if known(&["successful backup", "no info.plist", "no manifest.plist"]) {
        tr("This backup is incomplete and can't be restored.")
    } else if known(&["cancel"]) {
        tr("It was cancelled on the device.")
    } else if known(&["could not receive from mobilebackup2"]) {
        tr("The connection to the device was lost. Use a USB port directly on the computer and another cable.")
    } else {
        return device::explain(problem);
    };
    format!("{meaning} ({problem})")
}

fn tool(dev: &Device) -> Result<Command> {
    if dev.mode != Mode::Normal {
        bail!(tr("The device has to be started normally."));
    }
    let mut cmd = device::tool_cmd("idevicebackup2")?;
    cmd.args(["-u", &dev.udid]);
    Ok(cmd)
}

/// Backs up `dev` into `root`. An existing backup of the device is updated.
pub fn create(dev: &Device, root: &Path, cancel: &AtomicBool, report: &Report) -> Result<()> {
    std::fs::create_dir_all(root).map_err(|e| write_error(e, &root.join("Backup")))?;
    firmware::check_writable(root)?;
    firmware::require_space(root, RESERVE)?;
    let mut cmd = tool(dev)?;
    cmd.arg("backup").arg(root);
    let result = run(cmd, "Backup Successful", cancel, report);
    let complete = is_complete(&root.join(&dev.udid));
    match result {
        Ok(()) if complete => Ok(()),
        Ok(()) => bail!(tr(
            "The backup is incomplete and can't be restored. Back up again to complete it."
        )),
        Err(e) if complete => Err(e),
        Err(e) => {
            let hint =
                tr("The backup is incomplete and can't be restored. Back up again to complete it.");
            if is_cancelled(&e) {
                return Err(e.context(hint));
            }
            bail!("{e:#} {hint}")
        }
    }
}

/// Restores `backup` onto `target`, including settings and system files.
/// The device restarts afterwards.
pub fn restore(
    target: &Device,
    backup: &BackupInfo,
    password: &str,
    cancel: &AtomicBool,
    report: &Report,
) -> Result<()> {
    let Some(root) = backup.dir.parent() else {
        bail!(tr("This backup is incomplete and can't be restored."));
    };
    if !is_complete(&backup.dir) {
        bail!(tr("This backup is incomplete and can't be restored."));
    }
    let current = target.version.as_deref().unwrap_or_default();
    if !current.is_empty() && version_key(&backup.version) > version_key(current) {
        bail!(trf(
            "The backup was made with version {}, but the device runs {}. Update the device first.",
            &[&backup.version, &current]
        ));
    }
    if media::find_my_enabled(target).0 == Some(true) {
        bail!(tr(
            "\"Find My\" has to be turned off on the device first (Settings, name at the top, Find My)."
        ));
    }
    let mut cmd = tool(target)?;
    cmd.args([
        "-s",
        &backup.udid,
        "restore",
        "--system",
        "--settings",
        "--reboot",
    ])
    .arg(root);
    if !password.is_empty() {
        // passed via the environment so it does not show up in process lists
        cmd.env("BACKUP_PASSWORD", password);
    }
    run(cmd, "Restore Successful", cancel, report)
}

/// Whether the device encrypts its backups; `None` if it did not tell.
pub fn encryption_enabled(dev: &Device) -> Option<bool> {
    let args = [
        "-u",
        &dev.udid,
        "-q",
        "com.apple.mobile.backup",
        "-k",
        "WillEncrypt",
    ];
    let _lock = device::shared().ok()?;
    let out = device::run("ideviceinfo", &args).ok().flatten()?;
    match out.trim() {
        "true" => Some(true),
        // the key is missing until encryption was turned on once
        "false" | "" => Some(false),
        _ => None,
    }
}

/// Turns backup encryption on or off. Turning it off needs the current
/// password; the device may ask for the passcode.
pub fn set_encryption(
    dev: &Device,
    on: bool,
    password: &str,
    cancel: &AtomicBool,
    report: &Report,
) -> Result<()> {
    let mut cmd = tool(dev)?;
    // the new password when turning it on, the current one when turning it off
    let (state, variable, success) = if on {
        ("on", "BACKUP_PASSWORD_NEW", "enabled successfully")
    } else {
        ("off", "BACKUP_PASSWORD", "disabled successfully")
    };
    cmd.args(["encryption", state]).env(variable, password);
    run(cmd, success, cancel, report)
}

pub fn delete(backup: &BackupInfo) -> Result<()> {
    // only ever remove a folder that really is a backup
    if !backup.dir.join("Info.plist").is_file() {
        bail!(trf("{} is not a backup.", &[&backup.dir.display()]));
    }
    std::fs::remove_dir_all(&backup.dir).map_err(|e| write_error(e, &backup.dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure(text: &str) -> String {
        let lines: Vec<String> = text.lines().map(|l| l.trim().to_string()).collect();
        diagnose(&lines, Some(0))
    }

    #[test]
    fn says_why_it_failed() {
        let reason = failure(
            "ErrorCode 105: Insufficient free disk space on drive to back up (MBErrorDomain/105)
             Received 12 files from device.
             Backup Failed (Error Code 105).",
        );
        assert!(
            reason.starts_with("There is not enough free space"),
            "{reason}"
        );
        let reason = failure(
            "ErrorCode 211: Find My iPhone must be disabled to restore (MBErrorDomain/211)
             Restore Failed (Error Code 211).",
        );
        assert!(
            reason.starts_with("\"Find My\" has to be turned off"),
            "{reason}"
        );
        let reason = failure("ERROR: Could not connect to lockdownd, error code -17");
        assert!(reason.starts_with("Unlock the device"), "{reason}");
        let reason = failure("ERROR: Could not receive from mobilebackup2 (-4)");
        assert!(reason.contains("connection to the device was lost"));
        assert_eq!(failure("Backup Aborted."), "Backup Aborted.");
    }

    #[test]
    fn lists_unfinished_backups_as_incomplete() {
        let root = std::env::temp_dir().join(format!("obsidia-backups-{}", std::process::id()));
        let write = |udid: &str, file: &str, entries: &[(&str, plist::Value)]| {
            let dir = root.join(udid);
            std::fs::create_dir_all(&dir).unwrap();
            let dict: plist::Dictionary = entries
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect();
            plist::Value::Dictionary(dict)
                .to_file_xml(dir.join(file))
                .unwrap();
        };
        let date = |secs| {
            let time = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs);
            plist::Value::Date(time.into())
        };
        for (udid, state, secs) in [
            ("A", "finished", 1_700_000_000),
            ("B", "uploading", 1_800_000_000),
        ] {
            write(udid, "Info.plist", &[("Device Name", udid.into())]);
            write(
                udid,
                "Status.plist",
                &[("SnapshotState", state.into()), ("Date", date(secs))],
            );
        }
        // stopped before the device sent anything
        write("C", "Info.plist", &[("Device Name", "C".into())]);

        let found: Vec<(String, bool)> = list(&root)
            .into_iter()
            .map(|b| (b.device_name, b.complete))
            .collect();
        let expected = [("B", false), ("A", true), ("C", false)];
        assert_eq!(found, expected.map(|(name, ok)| (name.to_string(), ok)));
        std::fs::remove_dir_all(root).unwrap();
    }
}
