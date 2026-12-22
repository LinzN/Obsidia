//! Classic Apple USB drivers on Windows.
//!
//! Newer devices (iPhone 14 and later in particular) often abort firmware
//! uploads in recovery mode with the drivers that come with the Microsoft
//! Store apps ("Apple Devices", Store iTunes). The drivers from the classic
//! iTunes installer handle these transfers reliably. This module installs
//! only that driver package: it downloads the official iTunes installer from
//! apple.com, checks its Authenticode signature, extracts
//! `AppleMobileDeviceSupport64.msi` and installs it. iTunes itself is not
//! installed.

use crate::device::{self, Output};
use crate::download::{self, write_error};
use crate::firmware;
use crate::i18n::{tr, trf};
use crate::system;
use anyhow::{anyhow, bail, Context, Result};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

/// Apple's permanent link to the current 64-bit iTunes installer.
const ITUNES_URL: &str = "https://www.apple.com/itunes/download/win64";
const DRIVER_MSI: &str = "AppleMobileDeviceSupport64.msi";
/// Store packages that bring their own copy of the device drivers.
const STORE_PACKAGES: [&str; 2] = ["AppleInc.AppleDevices", "AppleInc.iTunes"];

#[derive(Debug, Clone, Default)]
pub struct Status {
    /// Store app ("Apple Devices" or Store iTunes) installed for this user.
    pub store_app: bool,
    /// Apple Mobile Device Support from the classic installer.
    pub classic: Option<String>,
}

pub fn supported() -> bool {
    cfg!(windows)
}

/// Runs a script. Paths are handed over as environment variables, so no
/// character in them can be mistaken for a command.
fn powershell(script: &str, paths: &[(&str, &Path)], timeout: Duration) -> Result<Output> {
    let mut cmd = system::command("powershell");
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        script,
    ])
    .envs(paths.iter().copied());
    device::exec_cmd(cmd, "PowerShell", timeout)
}

/// What a short script prints.
fn ask(script: &str, paths: &[(&str, &Path)]) -> Result<String> {
    let out = powershell(script, paths, Duration::from_secs(120))?;
    if !out.ok() {
        bail!(
            "PowerShell: {}",
            out.stderr.lines().next().unwrap_or("?").trim()
        );
    }
    Ok(out.stdout.trim().to_string())
}

pub fn status() -> Status {
    if !supported() {
        return Status::default();
    }
    let names = STORE_PACKAGES.map(|p| format!("'{p}'")).join(",");
    let count = format!("@(Get-AppxPackage | Where-Object {{ $_.Name -in {names} }}).Count");
    let store_app = ask(&count, &[])
        .ok()
        .and_then(|n| n.parse::<u32>().ok())
        .is_some_and(|n| n > 0);
    Status {
        store_app,
        classic: classic_version(),
    }
}

/// Version of a classic Apple Mobile Device Support install, from the
/// uninstall entries in the registry.
fn classic_version() -> Option<String> {
    let script = "Get-ItemProperty 'HKLM:\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\*' \
                  -ErrorAction SilentlyContinue | Where-Object { $_.DisplayName -eq 'Apple Mobile Device Support' } \
                  | Select-Object -First 1 -ExpandProperty DisplayVersion";
    ask(script, &[]).ok().filter(|v| !v.is_empty())
}

pub fn remove_store_apps() -> Result<()> {
    let names = STORE_PACKAGES.map(|p| format!("'{p}'")).join(",");
    let script = format!(
        "$ErrorActionPreference = 'Stop'; \
         Get-AppxPackage | Where-Object {{ $_.Name -in {names} }} | Remove-AppxPackage"
    );
    ask(&script, &[]).context(tr("The Apple Devices app could not be removed"))?;
    Ok(())
}

fn work_dir() -> Result<PathBuf> {
    let dir = firmware::cache_dir()?.join("drivers");
    fs::create_dir_all(&dir).map_err(|e| write_error(e, &dir.join("file")))?;
    Ok(dir)
}

/// Downloads the iTunes installer (reused if already present and valid).
pub fn download_installer(
    cancel: &AtomicBool,
    mut progress: impl FnMut(u64, u64),
) -> Result<PathBuf> {
    let path = work_dir()?.join("iTunes64Setup.exe");
    if path.is_file() && verify_signature(&path).is_ok() {
        return Ok(path);
    }
    let part = path.with_extension("part");
    download::fetch(&firmware::http()?, ITUNES_URL, &part, 0, cancel, &mut |s| {
        progress(s.done, s.total)
    })?;
    fs::rename(&part, &path).map_err(|e| write_error(e, &path))?;
    verify_signature(&path)?;
    Ok(path)
}

/// The file must carry a valid Authenticode signature issued to Apple Inc.
/// Otherwise it is deleted.
fn verify_signature(path: &Path) -> Result<()> {
    let out = ask(
        "$s = Get-AuthenticodeSignature -LiteralPath $env:OBSIDIA_FILE; \
         \"$($s.Status)|$($s.SignerCertificate.Subject)\"",
        &[("OBSIDIA_FILE", path)],
    )?;
    let (state, subject) = out.split_once('|').unwrap_or((out.as_str(), ""));
    if state != "Valid" || !subject.contains("O=Apple Inc.") {
        let _ = fs::remove_file(path);
        bail!(trf(
            "The downloaded installer is not signed by Apple ({}, {}). It was deleted, please try again.",
            &[&state, &subject]
        ));
    }
    Ok(())
}

/// A file nobody can change or replace until this is dropped.
pub struct Sealed {
    path: PathBuf,
    _file: File,
}

fn seal(path: PathBuf) -> Result<Sealed> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        options.share_mode(FILE_SHARE_READ);
    }
    let file = options
        .open(&path)
        .map_err(|e| anyhow!("{}: {e}", path.display()))?;
    Ok(Sealed { path, _file: file })
}

/// Unpacks the installer and returns the driver package. It stays sealed from
/// before its signature is checked until it is installed, as Windows installs
/// it with administrator rights.
pub fn extract_driver(installer: &Path) -> Result<Sealed> {
    let dir = work_dir()?.join("extracted");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| write_error(e, &dir.join("file")))?;
    // The bootstrapper writes the MSIs next to itself.
    let exe = dir.join("iTunes64Setup.exe");
    fs::copy(installer, &exe).map_err(|e| write_error(e, &exe))?;
    let mut cmd = std::process::Command::new(&exe);
    cmd.arg("/extract").current_dir(&dir);
    let out = device::exec_cmd(cmd, "iTunes64Setup.exe", Duration::from_secs(600))?;
    let msi = find_file(&dir, DRIVER_MSI).with_context(|| {
        trf(
            "{} was not found in Apple's installer (exit code {})",
            &[&DRIVER_MSI, &out.code.unwrap_or(-1)],
        )
    })?;
    let sealed = seal(msi)?;
    verify_signature(&sealed.path)?;
    Ok(sealed)
}

fn find_file(dir: &Path, name: &str) -> Option<PathBuf> {
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = find_file(&path, name) {
                return Some(found);
            }
        } else if path
            .file_name()
            .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(name))
        {
            return Some(path);
        }
    }
    None
}

/// For the Microsoft Store version, which does not install other software
/// itself: copies the driver package to `Documents/Obsidia/Drivers`, where
/// the user can run it. Returns the copied file.
pub fn stage_for_manual_install(msi: &Sealed) -> Result<PathBuf> {
    let dir = firmware::data_dir().join("Drivers");
    let target = dir.join(DRIVER_MSI);
    fs::create_dir_all(&dir)
        .and_then(|()| fs::copy(&msi.path, &target))
        .map_err(|e| write_error(e, &target))?;
    Ok(target)
}

/// Opens Explorer with `file` selected.
pub fn reveal(file: &Path) {
    if let Ok(child) = system::command("explorer")
        .arg(format!("/select,{}", file.display()))
        .spawn()
    {
        system::reap(child);
    }
}

/// Installs the driver package. Windows asks for administrator rights.
pub fn install_msi(msi: &Sealed) -> Result<()> {
    let log = firmware::log_dir()
        .map(|d| d.join("apple-drivers-install.log"))
        .unwrap_or_else(|_| msi.path.with_extension("log"));
    // Start-Process does not quote arguments, and a path can't contain quotes
    let script = "$a = @('/i', ('\"' + $env:OBSIDIA_FILE + '\"'), '/passive', '/norestart', \
                  '/l*v', ('\"' + $env:OBSIDIA_LOG + '\"')); \
                  $p = Start-Process -FilePath msiexec.exe -Verb RunAs -Wait -PassThru -ArgumentList $a; \
                  exit $p.ExitCode";
    let out = powershell(
        script,
        &[("OBSIDIA_FILE", &msi.path), ("OBSIDIA_LOG", &log)],
        Duration::from_secs(60 * 60),
    )?;
    match out.code {
        Some(0) | Some(3010) => Ok(()),
        Some(1602) => bail!(tr("The installation was cancelled.")),
        Some(1618) => bail!(tr(
            "Another installation is running, try again when it has finished."
        )),
        Some(1) => bail!(tr("Administrator rights were not granted.")),
        code => bail!(trf(
            "The driver installation failed (exit code {}), see {}",
            &[
                &code.map_or("?".to_string(), |c| c.to_string()),
                &log.display()
            ]
        )),
    }
}
