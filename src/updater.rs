//! Self-update from GitHub releases.
//!
//! Looks at the latest (non pre-release) release, picks the installer for the
//! current platform, verifies it against the release's SHA256SUMS and starts it.
//! Set `OBSIDIA_NO_UPDATE_CHECK=1` to disable the automatic check,
//! `OBSIDIA_UPDATE_URL` overrides the release endpoint.

use crate::device;
use crate::download::{self, net_error, refuse_web_page, write_error};
use crate::firmware;
use crate::i18n::{tr, trf};
use crate::system;
use anyhow::{anyhow, bail, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::OnceLock;
use std::time::Duration;

const REPO: &str = "LinzN/obsidia";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone)]
pub struct Update {
    pub version: String,
    pub notes: String,
    pub page: String,
    pub asset: Option<Asset>,
    pub checksums_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Asset {
    pub name: String,
    #[serde(rename = "browser_download_url")]
    pub url: String,
    pub size: u64,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    assets: Vec<Asset>,
}

/// `OBSIDIA_UPDATE_URL` can point to a GitHub-compatible "latest release"
/// endpoint, e.g. an internal mirror.
fn latest_release_url() -> String {
    std::env::var("OBSIDIA_UPDATE_URL")
        .unwrap_or_else(|_| format!("https://api.github.com/repos/{REPO}/releases/latest"))
}

/// True when Obsidia runs as the Microsoft Store (MSIX) package. The Store
/// installs updates itself, so the built-in updater stays off.
pub fn store_managed() -> bool {
    #[cfg(windows)]
    {
        static PACKAGED: OnceLock<bool> = OnceLock::new();
        *PACKAGED.get_or_init(|| {
            use windows_sys::Win32::Storage::Packaging::Appx::GetCurrentPackageFullName;
            const APPMODEL_ERROR_NO_PACKAGE: u32 = 15700;
            let mut len = 0u32;
            // SAFETY: a zero length with a null buffer only queries the size.
            let rc = unsafe { GetCurrentPackageFullName(&mut len, std::ptr::null_mut()) };
            rc != APPMODEL_ERROR_NO_PACKAGE
        })
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Whether Obsidia may look for updates by itself. Can be turned off with the
/// environment variable `OBSIDIA_NO_UPDATE_CHECK=1` or by the administrator.
pub fn auto_check_enabled() -> bool {
    let env_off = matches!(
        std::env::var("OBSIDIA_NO_UPDATE_CHECK").as_deref(),
        Ok("1") | Ok("true") | Ok("yes")
    );
    !env_off && blocked().is_none()
}

/// Why this copy of Obsidia must not update itself at all.
pub fn blocked() -> Option<&'static str> {
    if store_managed() {
        Some(tr("Updates are installed by the Microsoft Store."))
    } else if disabled_by_policy() {
        Some(tr("Updates are turned off by your administrator."))
    } else {
        None
    }
}

/// On Windows, the policy value
/// `HKLM\Software\Policies\MirraNET\Obsidia\DisableUpdates = 1`.
fn disabled_by_policy() -> bool {
    static DISABLED: OnceLock<bool> = OnceLock::new();
    *DISABLED.get_or_init(|| {
        if !cfg!(windows) {
            return false;
        }
        let mut cmd = system::command("reg");
        cmd.args([
            "query",
            r"HKLM\Software\Policies\MirraNET\Obsidia",
            "/v",
            "DisableUpdates",
        ]);
        device::exec_cmd(cmd, "reg", Duration::from_secs(10))
            .is_ok_and(|out| out.ok() && out.stdout.contains("0x1"))
    })
}

/// Whether this user can install an update. The Windows MSI installs for all
/// users and needs administrator rights; standard users can't elevate.
pub fn can_install() -> bool {
    #[cfg(windows)]
    {
        static CAN: OnceLock<bool> = OnceLock::new();
        *CAN.get_or_init(|| blocked().is_none() && windows_can_elevate())
    }
    #[cfg(target_os = "linux")]
    {
        // the packages are for Debian, Ubuntu and their relatives
        ["pkexec", "apt-get"]
            .into_iter()
            .all(device::command_exists)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        true
    }
}

#[cfg(windows)]
fn windows_can_elevate() -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{
        GetTokenInformation, TokenElevation, TokenElevationType, TOKEN_ELEVATION,
        TOKEN_ELEVATION_TYPE, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    // SAFETY: plain Win32 token queries with correctly sized out buffers.
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return true; // unknown - let the installer decide
        }
        let mut kind: TOKEN_ELEVATION_TYPE = 0;
        let mut len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevationType,
            &mut kind as *mut _ as *mut _,
            std::mem::size_of::<TOKEN_ELEVATION_TYPE>() as u32,
            &mut len,
        );
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let ok2 = GetTokenInformation(
            token,
            TokenElevation,
            &mut elevation as *mut _ as *mut _,
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        );
        CloseHandle(token);
        if ok == 0 || ok2 == 0 {
            return true;
        }
        // 2 = full (elevated), 3 = limited admin token that can elevate,
        // 1 = default: standard user unless already elevated (UAC off)
        kind == 2 || kind == 3 || elevation.TokenIsElevated != 0
    }
}

/// Returns the latest release if it is newer than the running version.
pub fn check() -> Result<Option<Update>> {
    if let Some(reason) = blocked() {
        bail!(reason);
    }
    let url = latest_release_url();
    let resp = firmware::http()?
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .map_err(net_error)?;
    // 404: no release published yet
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let resp = resp.error_for_status().map_err(net_error)?;
    refuse_web_page(&resp, &url)?;
    let from = resp.url().clone();
    let release: Release = resp.json().map_err(|e| net_error(e.with_url(from)))?;

    if release.draft || release.prerelease {
        return Ok(None);
    }
    let version = release.tag_name.trim_start_matches('v').to_string();
    if !is_newer(&version, CURRENT_VERSION) {
        return Ok(None);
    }

    let checksums_url = release
        .assets
        .iter()
        .find(|a| a.name == "SHA256SUMS")
        .map(|a| a.url.clone());
    let asset = release
        .assets
        .into_iter()
        .find(|a| fits(&a.name, std::env::consts::OS, std::env::consts::ARCH));

    Ok(Some(Update {
        version,
        notes: release.body.unwrap_or_default(),
        page: release.html_url,
        asset,
        checksums_url,
    }))
}

/// Whether the package `name` can be installed on this kind of computer. The
/// name comes from a server and becomes a file name.
fn fits(name: &str, os: &str, arch: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let kind = match os {
        "windows" => ".msi",
        "macos" => ".dmg",
        "linux" => ".deb",
        _ => return false,
    };
    let made_for = |names: &[&str]| names.iter().any(|n| lower.contains(n));
    let arch = match arch {
        "x86_64" => made_for(&["x64", "amd64", "x86_64", "universal"]),
        "aarch64" => made_for(&["arm64", "aarch64", "universal"]),
        _ => false,
    };
    arch && lower.ends_with(kind) && firmware::plain(name) == name
}

fn parse_version(v: &str) -> Option<(u64, u64, u64)> {
    let core = v.split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
    Some((
        parts.next()??,
        parts.next().flatten().unwrap_or(0),
        parts.next().flatten().unwrap_or(0),
    ))
}

fn is_newer(candidate: &str, current: &str) -> bool {
    match (parse_version(candidate), parse_version(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

/// Download the installer for this platform and verify its checksum.
pub fn download(
    update: &Update,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u64, u64),
) -> Result<PathBuf> {
    let asset = update
        .asset
        .as_ref()
        .ok_or_else(|| anyhow!(tr("No installer for this platform in the release")))?;
    let checksums_url = update.checksums_url.as_ref().ok_or_else(|| {
        anyhow!(tr(
            "This release has no checksums, so it can't be verified."
        ))
    })?;
    let expected = expected_checksum(checksums_url, &asset.name)?;

    let dir = firmware::cache_dir()?.join("updates");
    fs::create_dir_all(&dir).map_err(|e| write_error(e, &dir.join("file")))?;
    // installers of earlier updates are of no use any more
    for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
        if !entry.file_name().to_string_lossy().starts_with(&asset.name) {
            let _ = fs::remove_file(entry.path());
        }
    }
    let path = dir.join(&asset.name);
    if sha256(&path).is_ok_and(|sum| sum.eq_ignore_ascii_case(&expected)) {
        return Ok(path);
    }

    let part = dir.join(format!("{}.part", asset.name));
    let client = firmware::http()?;
    download::fetch(&client, &asset.url, &part, asset.size, cancel, &mut |s| {
        progress(s.done, s.total)
    })?;
    if !sha256(&part)?.eq_ignore_ascii_case(&expected) {
        let _ = fs::remove_file(&part);
        bail!(tr(
            "The downloaded update is damaged (wrong checksum). Please try again."
        ));
    }
    fs::rename(&part, &path).map_err(|e| write_error(e, &path))?;
    Ok(path)
}

fn sha256(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(hex::encode(hasher.finalize()));
        }
        hasher.update(&buf[..n]);
    }
}

fn expected_checksum(url: &str, file_name: &str) -> Result<String> {
    let resp = firmware::http()?
        .get(url)
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(net_error)?;
    refuse_web_page(&resp, url)?;
    let text = resp.text().map_err(net_error)?;
    text.lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            Some((parts.next()?, parts.next()?.trim_start_matches('*')))
        })
        .find(|(_, name)| *name == file_name)
        .map(|(hash, _)| hash.to_string())
        .ok_or_else(|| {
            anyhow!(tr(
                "This release has no checksums, so it can't be verified."
            ))
        })
}

/// What has to happen after [`install`].
#[derive(Debug, PartialEq)]
pub enum Installed {
    /// The installer is running and replaces Obsidia, which has to be closed.
    Close,
    /// The new version is installed and used from the next start on.
    Done,
}

/// Installs the downloaded update.
pub fn install(path: &Path) -> Result<Installed> {
    if cfg!(windows) {
        system::command("msiexec")
            .arg("/i")
            .arg(path)
            .arg("/passive")
            .arg("/norestart")
            .spawn()
            .map_err(|e| device::spawn_error("msiexec", e))?;
        return Ok(Installed::Close);
    }
    if cfg!(target_os = "macos") {
        system::command("open")
            .arg(path)
            .spawn()
            .map_err(|e| device::spawn_error("open", e))?;
        return Ok(Installed::Close);
    }
    if !can_install() {
        bail!(trf(
            "Install the update by hand: sudo apt install {}",
            &[&path.display()]
        ));
    }
    let mut cmd = system::command("pkexec");
    cmd.args(["apt-get", "install", "-y"]).arg(path);
    let out = device::exec_cmd(cmd, "pkexec", Duration::from_secs(30 * 60))?;
    match out.code {
        Some(0) => Ok(Installed::Done),
        // the password dialog was closed or the password was wrong
        Some(126 | 127) => bail!(tr("Administrator rights were not granted.")),
        _ => bail!(out.reason()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions() {
        assert!(is_newer("0.4.1", "0.4.0"));
        assert!(is_newer("1.0.0", "0.9.9"));
        assert!(is_newer("0.10.0", "0.9.0"));
        assert!(!is_newer("0.4.0", "0.4.0"));
        assert!(!is_newer("0.3.9", "0.4.0"));
        assert!(!is_newer("garbage", "0.4.0"));
        assert!(is_newer("0.5.0-beta", "0.4.0"));
    }

    #[test]
    fn picks_the_package_for_this_computer() {
        let pick = |os, arch| {
            [
                "obsidia-1.0.4-macos-arm64.dmg",
                "obsidia-1.0.4-x64-store.msix",
                "obsidia-1.0.4-x64.msi",
                "obsidia_1.0.4-1_amd64.deb",
                "SHA256SUMS",
            ]
            .into_iter()
            .find(|n| fits(n, os, arch))
        };
        assert_eq!(pick("windows", "x86_64"), Some("obsidia-1.0.4-x64.msi"));
        assert_eq!(pick("linux", "x86_64"), Some("obsidia_1.0.4-1_amd64.deb"));
        assert_eq!(
            pick("macos", "aarch64"),
            Some("obsidia-1.0.4-macos-arm64.dmg")
        );
        // no package for these yet
        assert_eq!(pick("macos", "x86_64"), None);
        assert_eq!(pick("linux", "aarch64"), None);
        assert!(!fits("..\\..\\x64.msi", "windows", "x86_64"));
    }
}
