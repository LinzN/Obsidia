//! Installed apps, via `ideviceinstaller`.

use crate::device::{self, Device};
use crate::i18n::{tr, trf};
use crate::job::{self, Report};
use anyhow::{bail, Result};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct App {
    pub bundle_id: String,
    pub name: String,
    pub version: String,
    /// App size plus documents and data, in bytes.
    pub size: Option<u64>,
}

/// User-installed apps, sorted by name.
pub fn list(dev: &Device) -> Result<Vec<App>> {
    let _lock = device::shared()?;
    let timeout = Duration::from_secs(60);
    let mut args = vec!["-u", &dev.udid, "list", "--user", "--xml"];
    for attribute in [
        "CFBundleIdentifier",
        "CFBundleDisplayName",
        "CFBundleName",
        "CFBundleShortVersionString",
        "StaticDiskUsage",
        "DynamicDiskUsage",
    ] {
        args.extend(["-a", attribute]);
    }
    let mut out = device::exec("ideviceinstaller", &args, timeout)?;
    if !out.stdout.contains("<plist") && !out.timed_out {
        // ideviceinstaller before 1.2 only knows the old option syntax
        let legacy = ["-u", &dev.udid, "-l", "-o", "xml", "-o", "list_user"];
        out = device::exec("ideviceinstaller", &legacy, timeout)?;
    }
    if !out.stdout.contains("<plist") {
        bail!(out.reason());
    }
    let mut apps = parse_list(&out.stdout)?;
    apps.sort_by_key(|a| a.name.to_lowercase());
    Ok(apps)
}

fn parse_list(out: &str) -> Result<Vec<App>> {
    let start = out.find("<?xml").or_else(|| out.find("<plist"));
    let value = plist::Value::from_reader_xml(&out.as_bytes()[start.unwrap_or(0)..]);
    let Some(items) = value.as_ref().ok().and_then(|v| v.as_array()) else {
        bail!(tr("The device sent an app list that can't be read."));
    };
    Ok(items
        .iter()
        .filter_map(|item| {
            let d = item.as_dictionary()?;
            let text = |k: &str| d.get(k).and_then(|v| v.as_string()).map(String::from);
            let num = |k: &str| d.get(k).and_then(|v| v.as_unsigned_integer());
            let bundle_id = text("CFBundleIdentifier")?;
            let name = text("CFBundleDisplayName")
                .filter(|n| !n.is_empty())
                .or_else(|| text("CFBundleName"))
                .unwrap_or_else(|| bundle_id.clone());
            let size = match (num("StaticDiskUsage"), num("DynamicDiskUsage")) {
                (None, None) => None,
                (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
            };
            Some(App {
                bundle_id,
                name,
                version: text("CFBundleShortVersionString").unwrap_or_default(),
                size,
            })
        })
        .collect())
}

pub fn install(dev: &Device, ipa: &Path, cancel: &AtomicBool, report: &Report) -> Result<()> {
    let path = ipa.to_string_lossy();
    change(
        &["-u", &dev.udid, "install", &path],
        &["-u", &dev.udid, "-i", &path],
        cancel,
        report,
    )
}

pub fn uninstall(
    dev: &Device,
    bundle_id: &str,
    cancel: &AtomicBool,
    report: &Report,
) -> Result<()> {
    change(
        &["-u", &dev.udid, "uninstall", bundle_id],
        &["-u", &dev.udid, "-U", bundle_id],
        cancel,
        report,
    )
}

/// Installs or removes an app. Falls back to the old command syntax if the
/// installed ideviceinstaller does not know the current one.
fn change(args: &[&str], legacy: &[&str], cancel: &AtomicBool, report: &Report) -> Result<()> {
    let run = |args: &[&str]| -> Result<(Option<i32>, Vec<String>)> {
        let mut cmd = device::tool_cmd("ideviceinstaller")?;
        cmd.args(args);
        let lines = Arc::new(Mutex::new(Vec::new()));
        let code = job::run_tool(cmd, &lines, cancel, report)?;
        let lines = std::mem::take(&mut *lines.lock().unwrap_or_else(|e| e.into_inner()));
        Ok((code, lines))
    };
    let (mut code, mut lines) = run(args)?;
    if lines.iter().any(|l| l.contains("Usage:")) {
        (code, lines) = run(legacy)?;
    }
    check(code, &lines)
}

/// The exit code is also 0 if the device was unplugged half-way, so the
/// device has to confirm that it is done.
fn check(code: Option<i32>, lines: &[String]) -> Result<()> {
    let error = lines.iter().map(|l| l.trim()).find(|l| {
        l.contains("ERROR")
            || l.contains("Error")
            || l.contains("FAILED")
            || l.starts_with("Could not")
    });
    if let Some(error) = error {
        bail!(device::explain(error));
    }
    if lines.iter().any(|l| l.contains("Device removed")) {
        bail!(tr("The device is no longer connected."));
    }
    match code {
        Some(0) if lines.iter().any(|l| l.contains("Complete")) => Ok(()),
        Some(0) => bail!(tr(
            "The device did not confirm that it is done. Check on the device whether it worked."
        )),
        Some(code) => match lines.iter().rev().find(|l| !l.trim().is_empty()) {
            Some(line) => bail!(device::explain(line)),
            None => bail!(trf("The tool ended with exit code {}.", &[&code])),
        },
        None => bail!(tr("The tool crashed.")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_app_list() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><array>
<dict><key>CFBundleIdentifier</key><string>com.example.notes</string>
<key>CFBundleDisplayName</key><string>Notes Pro</string>
<key>CFBundleShortVersionString</key><string>2.1</string>
<key>StaticDiskUsage</key><integer>1000</integer>
<key>DynamicDiskUsage</key><integer>500</integer></dict>
<dict><key>CFBundleIdentifier</key><string>com.example.raw</string></dict>
</array></plist>"#;
        let apps = parse_list(xml).unwrap();
        assert_eq!(apps.len(), 2);
        assert_eq!(apps[0].name, "Notes Pro");
        assert_eq!(apps[0].size, Some(1500));
        assert_eq!(apps[1].name, "com.example.raw");
    }

    #[test]
    fn an_app_is_only_installed_if_the_device_says_so() {
        let result = |code, text: &str| {
            let lines: Vec<String> = text.lines().map(String::from).collect();
            check(Some(code), &lines).map_err(|e| e.to_string())
        };
        let done = "Copying 'a.ipa' to device... DONE.\nInstall: VerifyingApplication (40%)\nInstall: Complete";
        assert_eq!(result(0, done), Ok(()));
        let unplugged = "Install: VerifyingApplication (40%)\nideviceinstaller: Device removed";
        assert!(result(0, unplugged)
            .unwrap_err()
            .contains("no longer connected"));
        assert!(result(0, "Install: VerifyingApplication (40%)").is_err());
        let refused = "ERROR: Install failed. Got error \"ApplicationVerificationFailed\" with code 0xe8008015: A valid provisioning profile for this executable was not found.";
        assert!(result(128, refused)
            .unwrap_err()
            .contains("provisioning profile"));
        assert!(result(
            1,
            "Could not connect to lockdownd: Password protected. Exiting."
        )
        .unwrap_err()
        .starts_with("Unlock the device"));
    }
}
