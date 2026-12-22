//! Firmware metadata (ipsw.me API) and IPSW downloads.

use crate::download::{self, net_error, refuse_web_page, write_error};
use crate::i18n::{tr, trf};
use crate::ipsw::{self, IpswInfo};
use crate::lock::FileLock;
use anyhow::{anyhow, bail, Context, Result};
use indicatif::HumanBytes;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

const DEFAULT_API_BASE: &str = "https://api.ipsw.me/v4";
const USER_AGENT: &str = concat!("obsidia/", env!("CARGO_PKG_VERSION"));

/// ipsw.me compatible API; can be set with `OBSIDIA_API` (e.g. to use a
/// mirror).
fn mirror() -> Option<String> {
    std::env::var("OBSIDIA_API").ok().filter(|u| !u.is_empty())
}

fn api_base() -> String {
    mirror().unwrap_or_else(|| DEFAULT_API_BASE.to_string())
}

#[derive(Debug, Clone, Deserialize)]
pub struct DeviceInfo {
    pub name: String,
    pub firmwares: Vec<Firmware>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Firmware {
    /// Product type this entry was listed for, e.g. `iPhone14,5`.
    #[serde(default)]
    pub identifier: String,
    pub version: String,
    pub buildid: String,
    pub url: String,
    #[serde(default)]
    pub sha1sum: Option<String>,
    #[serde(default)]
    pub filesize: u64,
    #[serde(default)]
    pub releasedate: Option<String>,
    #[serde(default)]
    pub signed: bool,
}

impl Firmware {
    /// Name of the downloaded file. The address comes from a server, so
    /// anything but a plain name (`iPhone15,2_18.2_22C152_Restore.ipsw`) is
    /// replaced: on Windows `..\..\x` or `\\server\share\x` would lead
    /// somewhere else.
    pub fn file_name(&self) -> String {
        let name = self.url.rsplit('/').next().unwrap_or_default();
        if name.len() < 200 && name.ends_with(".ipsw") && plain(name) == name {
            return name.to_string();
        }
        plain(&format!(
            "{}_{}_{}_Restore.ipsw",
            self.identifier, self.version, self.buildid
        ))
    }

    pub fn release_day(&self) -> &str {
        self.releasedate
            .as_deref()
            .and_then(|d| d.get(..10))
            .unwrap_or("")
    }

    /// Path in the firmware folder; exists once the download has completed.
    pub fn cache_path(&self) -> Result<PathBuf> {
        Ok(firmware_dir()?.join(self.file_name()))
    }

    pub fn is_cached(&self) -> bool {
        self.cache_path().map(|p| p.is_file()).unwrap_or(false)
    }

    fn checksum(&self) -> Option<&str> {
        self.sha1sum.as_deref().filter(|s| !s.is_empty())
    }

    /// Firmware is only loaded from Apple, unless a mirror is configured.
    fn check_source(&self, mirror: bool) -> Result<()> {
        let url = reqwest::Url::parse(&self.url)
            .ok()
            .filter(|u| matches!(u.scheme(), "https" | "http"))
            .ok_or_else(|| anyhow!(tr("The download address of this firmware is not valid.")))?;
        if mirror {
            return Ok(());
        }
        let host = url.host_str().unwrap_or_default();
        let apple = ["apple.com", "cdn-apple.com"]
            .iter()
            .any(|d| host == *d || host.ends_with(&format!(".{d}")));
        // older releases are only offered without encryption, that is fine as
        // long as the checksum is known
        if !apple || (url.scheme() == "http" && self.checksum().is_none()) {
            bail!(trf(
                "This firmware would not be downloaded from Apple but from {}. The download was stopped.",
                &[&host]
            ));
        }
        Ok(())
    }
}

/// Replaces everything that could have a meaning in a path.
pub fn plain(name: &str) -> String {
    let name: String = name
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | ',' | '.' | '_' | '-' | '(' | ')' => c,
            _ => '_',
        })
        .collect();
    match name.strip_prefix('.') {
        Some(rest) => format!("_{rest}"),
        None => name,
    }
}

/// Entry of the full device catalog (`/devices`).
#[derive(Debug, Clone, Deserialize)]
pub struct CatalogEntry {
    pub name: String,
    pub identifier: String,
}

/// The timeout applies to connecting and to every single read, not to the
/// whole download.
pub(crate) fn http() -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(net_error)
}

fn get_json<T: DeserializeOwned>(url: &str) -> Result<T> {
    let client = http()?;
    let mut attempt = 1;
    loop {
        let answer = match client.get(url).send().and_then(|r| r.error_for_status()) {
            Ok(answer) => {
                refuse_web_page(&answer, url)?;
                let from = answer.url().clone();
                answer.json().map_err(|e| e.with_url(from))
            }
            Err(e) => Err(e),
        };
        match answer {
            Ok(value) => return Ok(value),
            Err(e)
                if attempt < 3
                    && (e.is_request()
                        || e.is_body()
                        || e.is_timeout()
                        || e.status().is_some_and(|s| s.is_server_error())) =>
            {
                std::thread::sleep(Duration::from_secs(attempt));
                attempt += 1;
            }
            Err(e) => return Err(net_error(e)),
        }
    }
}

/// `iPhone15,2` - used in addresses and file names.
fn is_product(text: &str) -> bool {
    text.split_once(',').is_some_and(|(name, minor)| {
        name.starts_with(|c: char| c.is_ascii_alphabetic())
            && name.ends_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric())
            && !minor.is_empty()
            && minor.chars().all(|c| c.is_ascii_digit())
    })
}

pub fn fetch_device_info(product: &str) -> Result<DeviceInfo> {
    if !is_product(product) {
        bail!(trf("Unknown device model \"{}\".", &[&product]));
    }
    let mut info: DeviceInfo = get_json(&format!("{}/device/{product}?type=ipsw", api_base()))?;
    // newest first, whatever order the server uses
    info.firmwares
        .sort_by_key(|f| std::cmp::Reverse(version_key(&f.version)));
    Ok(info)
}

/// `18.2.1` as numbers, so 18.10 is newer than 18.9.
pub fn version_key(version: &str) -> Vec<u32> {
    let mut key: Vec<u32> = version
        .split('.')
        .map_while(|part| {
            let digits = part
                .find(|c: char| !c.is_ascii_digit())
                .map_or(part, |end| &part[..end]);
            digits.parse().ok()
        })
        .collect();
    while key.last() == Some(&0) {
        key.pop();
    }
    key
}

/// All iPhones and iPads known to ipsw.me, sorted by name.
pub fn fetch_catalog() -> Result<Vec<CatalogEntry>> {
    let mut all: Vec<CatalogEntry> = get_json(&format!("{}/devices", api_base()))?;
    all.retain(|d| d.identifier.starts_with("iPhone") || d.identifier.starts_with("iPad"));
    all.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(all)
}

pub fn resolve_firmware(product: &str, version: Option<&str>) -> Result<Firmware> {
    let info = fetch_device_info(product)?;
    let signed: Vec<_> = info.firmwares.into_iter().filter(|f| f.signed).collect();
    let Some(newest) = signed.first() else {
        bail!("Apple is currently not signing any firmware for {product}");
    };
    match version {
        None => Ok(newest.clone()),
        Some(v) => signed
            .iter()
            .find(|f| f.version == v || f.buildid == v)
            .cloned()
            .ok_or_else(|| {
                let list: Vec<_> = signed.iter().map(|f| f.version.as_str()).collect();
                anyhow!(
                    "firmware {v} is not signed for {product} (signed: {})",
                    list.join(", ")
                )
            }),
    }
}

/// `Documents/Obsidia` - backups and logs live here (and firmware outside Windows).
pub fn data_dir() -> PathBuf {
    dirs::document_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join("Documents")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Obsidia")
}

static CUSTOM_FIRMWARE_DIR: std::sync::RwLock<Option<PathBuf>> = std::sync::RwLock::new(None);

/// Use a different firmware folder (from the settings); `None` resets it.
pub fn set_firmware_dir(dir: Option<PathBuf>) {
    if let Ok(mut d) = CUSTOM_FIRMWARE_DIR.write() {
        *d = dir;
    }
}

/// Per-user firmware folder: the default on Linux and macOS, and the
/// fallback on Windows if the shared folder can't be written.
fn user_firmware_dir() -> PathBuf {
    data_dir().join("Firmware")
}

/// `C:\Obsidia\Firmware` on Windows, shared by all users of the computer.
/// The installer creates it with write access for all users.
#[cfg(windows)]
fn shared_firmware_dir() -> PathBuf {
    let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    PathBuf::from(format!("{drive}\\"))
        .join("Obsidia")
        .join("Firmware")
}

/// Whether files can be created in `dir` (which is created if needed).
pub fn check_writable(dir: &Path) -> Result<()> {
    let probe = dir.join(format!(".write-test-{}", std::process::id()));
    let result = fs::create_dir_all(dir).and_then(|()| File::create(&probe).map(|_| ()));
    let _ = fs::remove_file(&probe);
    result.map_err(|e| write_error(e, &probe))
}

pub fn default_firmware_dir() -> PathBuf {
    static RESOLVED: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    RESOLVED
        .get_or_init(|| {
            #[cfg(windows)]
            {
                let shared = shared_firmware_dir();
                if check_writable(&shared).is_ok() {
                    return shared;
                }
            }
            user_firmware_dir()
        })
        .clone()
}

/// Moves firmware from the per-user folder of earlier versions into the
/// shared folder. Only renames on the same drive, nothing is copied.
pub fn migrate_user_firmware() -> usize {
    let target = default_firmware_dir();
    let old = user_firmware_dir();
    if target == old {
        return 0;
    }
    let Ok(entries) = fs::read_dir(&old) else {
        return 0;
    };
    let mut moved = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()).map(String::from) else {
            continue;
        };
        if !(name.ends_with(".ipsw") || name.ends_with(".ipsw.json")) || !path.is_file() {
            continue;
        }
        let dest = target.join(&name);
        if !dest.exists() && fs::rename(&path, &dest).is_ok() && name.ends_with(".ipsw") {
            moved += 1;
        }
    }
    moved
}

/// True if the path is inside a OneDrive folder (synced to the cloud).
pub fn is_cloud_synced(path: &Path) -> bool {
    path.components().any(|c| {
        c.as_os_str()
            .to_string_lossy()
            .to_lowercase()
            .starts_with("onedrive")
    })
}

/// Free space on the drive holding `path`.
pub fn free_space(path: &Path) -> Option<u64> {
    fs2::available_space(path).ok()
}

/// Fails if the drive holding `dir` has less than `needed` bytes left.
pub fn require_space(dir: &Path, needed: u64) -> Result<()> {
    match free_space(dir) {
        Some(free) if free < needed => bail!(trf(
            "Not enough free disk space in {}: {} needed, {} available.",
            &[&dir.display(), &HumanBytes(needed), &HumanBytes(free)]
        )),
        _ => Ok(()),
    }
}

/// The folder for IPSW files. Fails if it is on a drive that is not
/// connected or can't be created.
pub fn firmware_dir() -> Result<PathBuf> {
    let custom = CUSTOM_FIRMWARE_DIR.read().ok().and_then(|d| d.clone());
    let dir = custom.unwrap_or_else(default_firmware_dir);
    if !dir.is_dir() {
        fs::create_dir_all(&dir).map_err(|e| {
            anyhow!(trf(
                "The firmware folder {} is not available: {}",
                &[&dir.display(), &e]
            ))
        })?;
    }
    static MIGRATED: std::sync::Once = std::sync::Once::new();
    MIGRATED.call_once(|| migrate_old_cache(&dir));
    Ok(dir)
}

/// Folder for log files. Some computers don't let programs write into the
/// documents folder (ransomware protection). That must not stop anything, so
/// the cache folder is used then.
pub fn log_dir() -> Result<PathBuf> {
    let dir = data_dir().join("Logs");
    match check_writable(&dir) {
        Ok(()) => Ok(dir),
        Err(_) => cache_dir(),
    }
}

/// Older versions kept firmware in the cache folder; move it over once.
fn migrate_old_cache(target: &Path) {
    let Some(old) = dirs::cache_dir().map(|d| d.join("obsidia")) else {
        return;
    };
    let Ok(entries) = fs::read_dir(&old) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_firmware = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".ipsw") || n.ends_with(".ipsw.part"));
        if is_firmware {
            if let Some(name) = path.file_name() {
                let _ = fs::rename(&path, target.join(name));
            }
        }
    }
}

/// Cache folder for temporary files such as update installers.
pub fn cache_dir() -> Result<PathBuf> {
    let base =
        dirs::cache_dir().ok_or_else(|| anyhow!(tr("Your user folder could not be found.")))?;
    let dir = base.join("obsidia");
    fs::create_dir_all(&dir).map_err(|e| write_error(e, &dir.join("cache")))?;
    Ok(dir)
}

/// Stored next to each downloaded IPSW (`<name>.ipsw.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FirmwareMeta {
    pub product: String,
    pub version: String,
    pub buildid: String,
    #[serde(default)]
    pub sha1sum: Option<String>,
    #[serde(default)]
    pub size: u64,
}

fn meta_path(ipsw: &Path) -> PathBuf {
    ipsw.with_extension("ipsw.json")
}

/// What was noted down when the file was downloaded. Ignored if the file has
/// been replaced since.
fn read_meta(ipsw: &Path) -> Option<FirmwareMeta> {
    let text = fs::read_to_string(meta_path(ipsw)).ok()?;
    let meta: FirmwareMeta = serde_json::from_str(&text).ok()?;
    (meta.size == length(ipsw)).then_some(meta)
}

/// Checksum of a file that was downloaded by Obsidia.
pub fn known_checksum(ipsw: &Path) -> Option<String> {
    read_meta(ipsw)?.sha1sum.filter(|s| !s.is_empty())
}

fn write_meta(ipsw: &Path, fw: &Firmware) {
    let meta = FirmwareMeta {
        product: fw.identifier.clone(),
        version: fw.version.clone(),
        buildid: fw.buildid.clone(),
        sha1sum: fw.sha1sum.clone(),
        size: length(ipsw),
    };
    if let Ok(json) = serde_json::to_string_pretty(&meta) {
        let _ = fs::write(meta_path(ipsw), json);
    }
}

fn length(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// Size and time of the last change, to notice that a file was replaced.
fn fingerprint(path: &Path) -> Option<(u64, SystemTime)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

/// An IPSW in the firmware folder.
#[derive(Debug, Clone)]
pub struct LocalFirmware {
    pub path: PathBuf,
    pub size: u64,
    pub product: Option<String>,
    pub version: Option<String>,
    pub buildid: Option<String>,
    /// The file is incomplete or not an IPSW.
    pub damaged: bool,
}

impl LocalFirmware {
    pub fn file_name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

/// The description inside the file. Remembered until the file changes, as
/// this is needed for every refresh of the list.
pub fn describe(path: &Path) -> Result<IpswInfo> {
    type Known = HashMap<PathBuf, ((u64, SystemTime), Result<IpswInfo, String>)>;
    static KNOWN: Mutex<Option<Known>> = Mutex::new(None);

    let print = fingerprint(path);
    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    let known = known.get_or_insert_with(HashMap::new);
    if let (Some(print), Some((old, info))) = (&print, known.get(path)) {
        if print == old {
            return info.clone().map_err(|e| anyhow!(e));
        }
    }
    let info = ipsw::read(path).map_err(|e| format!("{e:#}"));
    if let Some(print) = print {
        known.insert(path.to_path_buf(), (print, info.clone()));
    }
    info.map_err(|e| anyhow!(e))
}

pub fn local_firmware() -> Vec<LocalFirmware> {
    let Ok(dir) = firmware_dir() else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut list: Vec<LocalFirmware> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("ipsw"))
        })
        .map(local_entry)
        .collect();
    list.sort_by(|a, b| a.path.cmp(&b.path));
    list
}

fn local_entry(path: PathBuf) -> LocalFirmware {
    let some = |s: String| Some(s).filter(|s| !s.is_empty());
    let mut file = LocalFirmware {
        size: length(&path),
        path,
        product: None,
        version: None,
        buildid: None,
        damaged: false,
    };
    if let Some(meta) = read_meta(&file.path) {
        file.product = some(meta.product);
        file.version = some(meta.version);
        file.buildid = some(meta.buildid);
    }
    if file.product.is_none() || file.buildid.is_none() {
        match describe(&file.path) {
            Ok(info) => {
                file.product = info.products.into_iter().next();
                file.version = some(info.version);
                file.buildid = some(info.build);
            }
            Err(_) => file.damaged = true,
        }
    }
    file
}

pub fn delete_local(path: &Path) -> Result<()> {
    patiently(|| fs::remove_file(path))?;
    let _ = fs::remove_file(meta_path(path));
    // idevicerestore extracts parts of the IPSW into a folder next to it
    let extracted = path.with_extension("");
    if extracted.is_dir() {
        let _ = fs::remove_dir_all(extracted);
    }
    Ok(())
}

/// Virus scanners and OneDrive keep new files open for a moment, and Windows
/// then refuses to rename or delete them.
fn patiently<T>(mut action: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let start = Instant::now();
    loop {
        match action() {
            // access denied, sharing violation, lock violation
            Err(e)
                if cfg!(windows)
                    && matches!(e.raw_os_error(), Some(5 | 32 | 33))
                    && start.elapsed() < Duration::from_secs(10) =>
            {
                std::thread::sleep(Duration::from_millis(500));
            }
            result => return result,
        }
    }
}

const ABANDONED: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Deletes partial downloads nobody has continued for a month. They are not
/// listed anywhere, but take up several gigabytes each.
pub fn remove_abandoned_downloads() -> Vec<PathBuf> {
    let entries = firmware_dir().ok().and_then(|d| fs::read_dir(d).ok());
    let mut removed = Vec::new();
    for entry in entries.into_iter().flatten().flatten() {
        let part = entry.path();
        let old = fingerprint(&part)
            .and_then(|(_, changed)| changed.elapsed().ok())
            .is_some_and(|age| age > ABANDONED);
        if !old || !entry.file_name().to_string_lossy().ends_with(".ipsw.part") {
            continue;
        }
        let ipsw = part.with_extension("");
        if let Ok(Some(turn)) = Turn::take(&ipsw) {
            if fs::remove_file(&part).is_ok() {
                removed.push(part);
            }
            turn.finish();
        }
    }
    removed
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Progress {
    Downloading {
        done: u64,
        total: u64,
    },
    /// The connection was lost, trying again.
    Reconnecting {
        done: u64,
        total: u64,
    },
    Verifying {
        done: u64,
        total: u64,
    },
}

impl Progress {
    pub fn percent(&self) -> Option<f32> {
        let (Progress::Downloading { done, total }
        | Progress::Reconnecting { done, total }
        | Progress::Verifying { done, total }) = *self;
        (total > 0).then(|| (done as f64 * 100.0 / total as f64).min(100.0) as f32)
    }
}

fn sha1_of(path: &Path, cancel: &AtomicBool, progress: &mut dyn FnMut(Progress)) -> Result<String> {
    let mut file = File::open(path)?;
    let total = length(path);
    let mut done = 0;
    let mut hasher = Sha1::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        download::check(cancel)?;
        progress(Progress::Verifying { done, total });
        let n = file
            .read(&mut buf)
            .with_context(|| trf("{} can't be read", &[&path.display()]))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        done += n as u64;
    }
    Ok(hex::encode(hasher.finalize()))
}

/// A file whose content was checked since Obsidia was started.
#[derive(PartialEq)]
struct Verified {
    path: PathBuf,
    print: (u64, SystemTime),
    checksum: Option<String>,
}

impl Verified {
    fn new(path: &Path, checksum: Option<&str>) -> Option<Self> {
        Some(Verified {
            path: path.to_path_buf(),
            print: fingerprint(path)?,
            checksum: checksum.map(str::to_ascii_lowercase),
        })
    }
}

static VERIFIED: Mutex<Vec<Verified>> = Mutex::new(Vec::new());

fn remember_verified(path: &Path, checksum: Option<&str>) {
    let mut list = VERIFIED.lock().unwrap_or_else(|e| e.into_inner());
    list.retain(|v| v.path != path);
    list.extend(Verified::new(path, checksum));
}

fn is_verified(path: &Path, checksum: Option<&str>) -> bool {
    let list = VERIFIED.lock().unwrap_or_else(|e| e.into_inner());
    Verified::new(path, checksum).is_some_and(|v| list.contains(&v))
}

/// Compares the content with the checksum. Without one, the file at least
/// has to be a complete IPSW of the right build. Reads the whole file, but
/// only once while Obsidia is running.
pub fn verify(
    path: &Path,
    checksum: Option<&str>,
    build: Option<&str>,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(Progress),
) -> Result<bool> {
    let checksum = checksum.filter(|s| !s.is_empty());
    if is_verified(path, checksum) {
        return Ok(true);
    }
    let good = match checksum {
        Some(sum) => sha1_of(path, cancel, progress)?.eq_ignore_ascii_case(sum),
        None => ipsw::read(path).is_ok_and(|info| build.is_none_or(|b| info.build == b)),
    };
    if good {
        remember_verified(path, checksum);
    }
    Ok(good)
}

/// The right to work on one IPSW. Keeps two downloads of the same firmware -
/// in the background and for a restore, or in two copies of Obsidia - from
/// writing into the same file.
struct Turn {
    ipsw: PathBuf,
    /// Missing on network drives without file locks.
    lock: Option<FileLock>,
}

static IN_USE: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);

impl Turn {
    fn lock_path(ipsw: &Path) -> PathBuf {
        ipsw.with_extension("ipsw.lock")
    }

    /// `Ok(None)` while somebody else is working on the file.
    fn take(ipsw: &Path) -> Result<Option<Turn>> {
        let mut in_use = IN_USE.lock().unwrap_or_else(|e| e.into_inner());
        let in_use = in_use.get_or_insert_with(HashSet::new);
        if in_use.contains(ipsw) {
            return Ok(None);
        }
        let path = Self::lock_path(ipsw);
        let lock = match FileLock::exclusive(&path) {
            Ok(None) => return Ok(None),
            Ok(lock) => lock,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::PermissionDenied
                        | io::ErrorKind::ReadOnlyFilesystem
                        | io::ErrorKind::StorageFull
                        | io::ErrorKind::NotFound
                ) =>
            {
                return Err(write_error(e, &path))
            }
            Err(_) => None,
        };
        in_use.insert(ipsw.to_path_buf());
        Ok(Some(Turn {
            ipsw: ipsw.to_path_buf(),
            lock,
        }))
    }

    /// Waits until the other one is done; it may have done all the work.
    fn wait(ipsw: &Path, cancel: &AtomicBool, mut waiting: impl FnMut()) -> Result<Turn> {
        loop {
            if let Some(turn) = Self::take(ipsw)? {
                return Ok(turn);
            }
            waiting();
            download::pause(Duration::from_millis(250), cancel)?;
        }
    }

    /// Gives the file free and removes the lock file.
    fn finish(mut self) {
        self.lock = None;
        let _ = fs::remove_file(Self::lock_path(&self.ipsw));
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.lock = None;
        if let Some(in_use) = IN_USE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            in_use.remove(&self.ipsw);
        }
    }
}

/// Downloads an IPSW into the firmware folder and verifies its checksum, or
/// verifies the file that is already there. An interrupted download is
/// continued. `progress` is called regularly; setting `cancel` stops within a
/// moment and keeps what was downloaded so far.
pub fn download(
    fw: &Firmware,
    cancel: &AtomicBool,
    mut progress: impl FnMut(Progress),
) -> Result<PathBuf> {
    let path = fw.cache_path()?;
    download_to(fw, &path, mirror().is_some(), cancel, &mut progress)?;
    Ok(path)
}

fn download_to(
    fw: &Firmware,
    path: &Path,
    mirror: bool,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(Progress),
) -> Result<()> {
    let part = path.with_extension("ipsw.part");
    let total = fw.filesize;
    let turn = Turn::wait(path, cancel, || {
        progress(Progress::Downloading {
            done: length(&part),
            total,
        })
    })?;
    let result = download_alone(fw, path, &part, mirror, cancel, progress);
    if !part.exists() {
        turn.finish();
    }
    result
}

fn download_alone(
    fw: &Firmware,
    path: &Path,
    part: &Path,
    mirror: bool,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(Progress),
) -> Result<()> {
    let build = Some(fw.buildid.as_str());
    if path.is_file() {
        if verify(path, fw.checksum(), build, cancel, progress)? {
            write_meta(path, fw);
            return Ok(());
        }
        // damaged or a different file of the same name
        patiently(|| fs::remove_file(path)).map_err(|e| write_error(e, path))?;
    }
    fw.check_source(mirror)?;

    let dir = path.parent().unwrap_or(path);
    loop {
        let resumed = length(part);
        if fw.filesize > 0 {
            const RESERVE: u64 = 512 * 1024 * 1024;
            let missing = fw.filesize.saturating_sub(resumed);
            require_space(dir, missing.saturating_add(RESERVE))?;
        }
        download::fetch(&http()?, &fw.url, part, fw.filesize, cancel, &mut |s| {
            progress(if s.reconnecting {
                Progress::Reconnecting {
                    done: s.done,
                    total: s.total,
                }
            } else {
                Progress::Downloading {
                    done: s.done,
                    total: s.total,
                }
            })
        })?;
        if verify(part, fw.checksum(), build, cancel, progress)? {
            break;
        }
        patiently(|| fs::remove_file(part)).map_err(|e| write_error(e, part))?;
        if resumed == 0 {
            bail!(tr(
                "The downloaded file is damaged (wrong checksum). Please try again."
            ));
        }
        // the part from an earlier attempt was damaged, once more from scratch
    }
    patiently(|| fs::rename(part, path)).map_err(|e| write_error(e, path))?;
    remember_verified(path, fw.checksum());
    write_meta(path, fw);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::download::test_server::{serve, Behaviour, Server};
    use crate::ipsw::sample;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    /// A folder that is deleted when the test is over.
    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let id = std::process::id();
            let dir = std::env::temp_dir().join(format!("obsidia-fw-{id}-{name}"));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Folder(dir)
        }

        fn ipsw(&self) -> PathBuf {
            self.0.join("file.ipsw")
        }

        fn part(&self) -> PathBuf {
            self.0.join("file.ipsw.part")
        }

        fn names(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(&self.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn body(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 31 % 251) as u8).collect()
    }

    fn firmware(url: &str, data: &[u8]) -> Firmware {
        Firmware {
            identifier: "iPhone15,2".into(),
            version: "18.2".into(),
            buildid: "22C152".into(),
            url: url.into(),
            sha1sum: Some(hex::encode(Sha1::digest(data))),
            filesize: data.len() as u64,
            releasedate: None,
            signed: true,
        }
    }

    fn get(fw: &Firmware, path: &Path) -> Result<Vec<Progress>, String> {
        let mut seen = Vec::new();
        download_to(fw, path, true, &AtomicBool::new(false), &mut |p| {
            seen.push(p)
        })
        .map_err(|e| format!("{e:#}"))?;
        Ok(seen)
    }

    fn requests(server: &Server) -> usize {
        server.requests.load(Ordering::SeqCst)
    }

    #[test]
    fn downloads_and_checks() {
        let dir = Folder::new("plain");
        let data = body(300_000);
        let server = serve(data.clone(), Behaviour::default());
        let fw = firmware(&server.url, &data);
        let seen = get(&fw, &dir.ipsw()).unwrap();
        assert!(seen.iter().any(|p| matches!(p, Progress::Verifying { .. })));
        assert_eq!(fs::read(dir.ipsw()).unwrap(), data);
        // neither the partial file nor the lock is left behind
        assert_eq!(dir.names(), ["file.ipsw", "file.ipsw.json"]);
        assert_eq!(known_checksum(&dir.ipsw()), fw.sha1sum);

        // what is already there is not loaded again
        get(&fw, &dir.ipsw()).unwrap();
        assert_eq!(requests(&server), 1);
        // unless it was damaged in the meantime
        fs::write(dir.ipsw(), body(299_000)).unwrap();
        get(&fw, &dir.ipsw()).unwrap();
        assert_eq!(requests(&server), 2);
        assert_eq!(fs::read(dir.ipsw()).unwrap(), data);
    }

    /// Obsidia was closed after the last byte had arrived, but before the
    /// file was checked and renamed.
    #[test]
    fn a_complete_part_only_needs_the_check() {
        let dir = Folder::new("complete");
        let data = body(300_000);
        fs::write(dir.part(), &data).unwrap();
        let server = serve(data.clone(), Behaviour::default());
        get(&firmware(&server.url, &data), &dir.ipsw()).unwrap();
        assert_eq!(requests(&server), 0);
        assert_eq!(dir.names(), ["file.ipsw", "file.ipsw.json"]);
    }

    #[test]
    fn two_downloads_of_one_file_share_the_work() {
        let dir = Folder::new("twice");
        let data = body(1_500_000);
        let slow = Behaviour {
            delay: Duration::from_millis(10),
            ..Default::default()
        };
        let server = serve(data.clone(), slow);
        let fw = firmware(&server.url, &data);
        std::thread::scope(|s| {
            let both = [0; 2].map(|_| s.spawn(|| get(&fw, &dir.ipsw())));
            for result in both {
                result.join().unwrap().unwrap();
            }
        });
        assert_eq!(requests(&server), 1);
        assert_eq!(fs::read(dir.ipsw()).unwrap(), data);
        assert_eq!(dir.names(), ["file.ipsw", "file.ipsw.json"]);
    }

    #[test]
    fn a_cancelled_download_is_continued() {
        let dir = Folder::new("cancelled");
        let data = body(1_500_000);
        let slow = Behaviour {
            delay: Duration::from_millis(20),
            ..Default::default()
        };
        let server = serve(data.clone(), slow);
        let fw = firmware(&server.url, &data);
        let cancel = Arc::new(AtomicBool::new(false));
        let error = download_to(&fw, &dir.ipsw(), true, &cancel, &mut |p| {
            if matches!(p, Progress::Downloading { done, .. } if done > 200_000) {
                cancel.store(true, Ordering::Relaxed);
            }
        })
        .unwrap_err();
        assert!(download::is_cancelled(&error), "{error:#}");
        let kept = length(&dir.part());
        assert!((200_000..1_500_000).contains(&kept), "{kept}");

        let seen = get(&fw, &dir.ipsw()).unwrap();
        assert!(matches!(seen[0], Progress::Downloading { done, .. } if done >= kept));
        assert_eq!(fs::read(dir.ipsw()).unwrap(), data);
    }

    #[test]
    fn a_damaged_part_is_loaded_again() {
        let dir = Folder::new("damaged-part");
        let data = body(300_000);
        fs::write(dir.part(), vec![0; 100_000]).unwrap();
        let server = serve(data.clone(), Behaviour::default());
        get(&firmware(&server.url, &data), &dir.ipsw()).unwrap();
        assert_eq!(requests(&server), 2);
        assert_eq!(fs::read(dir.ipsw()).unwrap(), data);
    }

    #[test]
    fn a_damaged_file_is_never_used() {
        let dir = Folder::new("damaged");
        let server = serve(body(300_000), Behaviour::default());
        let mut fw = firmware(&server.url, &body(300_000));
        fw.sha1sum = Some("0".repeat(40));
        let error = get(&fw, &dir.ipsw()).unwrap_err();
        assert!(error.contains("damaged"), "{error}");
        assert_eq!(dir.names(), [""; 0]);

        // without a checksum it at least has to be the right firmware
        fw.sha1sum = None;
        let error = get(&fw, &dir.ipsw()).unwrap_err();
        assert!(error.contains("damaged"), "{error}");
        for (build, good) in [("22C152", true), ("22C999", false)] {
            let data = sample::ipsw("18.2", build, &["iPhone15,2"]);
            let server = serve(data.clone(), Behaviour::default());
            let mut fw = firmware(&server.url, &data);
            fw.sha1sum = Some(String::new());
            assert_eq!(get(&fw, &dir.ipsw()).is_ok(), good, "{build}");
            let _ = fs::remove_file(dir.ipsw());
        }
    }

    /// Hotels and guest networks answer every request with their own page.
    #[test]
    fn a_login_page_does_not_replace_the_download() {
        let dir = Folder::new("login");
        let data = body(300_000);
        fs::write(dir.part(), &data[..100_000]).unwrap();
        let login = Behaviour {
            web_page: true,
            bad_answers: 1,
            ..Default::default()
        };
        let server = serve(data.clone(), login);
        let fw = firmware(&server.url, &data);
        let error = get(&fw, &dir.ipsw()).unwrap_err();
        assert!(error.contains("sign in"), "{error}");
        assert_eq!(fs::read(dir.part()).unwrap(), data[..100_000]);
        get(&fw, &dir.ipsw()).unwrap();
        assert_eq!(fs::read(dir.ipsw()).unwrap(), data);
    }

    #[test]
    fn firmware_list_with_a_bad_connection() {
        let ask = |how: Behaviour| {
            let server = serve(b"[1, 2]".to_vec(), how);
            get_json::<Vec<u8>>(&server.url).map_err(|e| e.to_string())
        };
        assert_eq!(ask(Behaviour::default()), Ok(vec![1, 2]));
        let login = Behaviour {
            web_page: true,
            bad_answers: 1,
            ..Default::default()
        };
        assert!(ask(login).unwrap_err().contains("sign in"));
        // the next attempt works
        for how in [
            Behaviour {
                drop_after: Some(3),
                bad_answers: 1,
                ..Default::default()
            },
            Behaviour {
                status: Some("502 Bad Gateway"),
                bad_answers: 1,
                ..Default::default()
            },
        ] {
            assert_eq!(ask(how), Ok(vec![1, 2]));
        }
        let missing = Behaviour {
            status: Some("404 Not Found"),
            bad_answers: 9,
            ..Default::default()
        };
        let error = ask(missing).unwrap_err();
        assert_eq!(error, "127.0.0.1 answered: 404 Not Found");
        let server = serve(b"nonsense".to_vec(), Behaviour::default());
        let error = get_json::<Vec<u8>>(&server.url).unwrap_err().to_string();
        assert_eq!(error, "127.0.0.1 sent an unexpected answer");
    }

    #[test]
    fn notices_a_full_drive_before_the_download() {
        let dir = Folder::new("space");
        let server = serve(body(1000), Behaviour::default());
        let mut fw = firmware(&server.url, &body(1000));
        fw.filesize = u64::MAX;
        let error = get(&fw, &dir.ipsw()).unwrap_err();
        assert!(error.contains("Not enough free disk space"), "{error}");
        assert_eq!(requests(&server), 0);
    }

    #[test]
    fn names_from_the_server_stay_in_the_folder() {
        let apple = "https://updates.cdn-apple.com/2024/abc/";
        let name = |file: &str| firmware(&format!("{apple}{file}"), b"").file_name();
        let usual = "iPhone15,2_18.2_22C152_Restore.ipsw";
        assert_eq!(name(usual), usual);
        for file in [
            "..\\..\\AppData\\Startup\\a.ipsw",
            "\\\\server\\share\\a.ipsw",
            "C:a.ipsw",
            "a.ipsw:stream.ipsw",
            "..",
            "",
            "a.exe",
            ".ipsw",
            "a.ipsw?x=1",
            "a\0b.ipsw",
        ] {
            assert_eq!(name(file), usual, "{file}");
        }
        assert_eq!(name(&format!("{}.ipsw", "x".repeat(300))), usual);

        // these values are from the same server
        let mut fw = firmware(apple, b"");
        fw.version = "..\\..\\x/../y".into();
        fw.identifier = "../a".into();
        let name = "_._a_.._.._x_.._y_22C152_Restore.ipsw";
        assert_eq!(fw.file_name(), name);
    }

    #[test]
    fn firmware_is_only_loaded_from_apple() {
        let check = |url: &str, checksum: bool, mirror: bool| {
            let mut fw = firmware(url, b"");
            fw.sha1sum = fw.sha1sum.filter(|_| checksum);
            fw.check_source(mirror).is_ok()
        };
        for host in ["updates.cdn-apple.com", "appldnld.apple.com"] {
            assert!(check(&format!("https://{host}/a.ipsw"), false, false));
            // without encryption only if the content can be checked
            assert!(check(&format!("http://{host}/a.ipsw"), true, false));
            assert!(!check(&format!("http://{host}/a.ipsw"), false, false));
        }
        for url in [
            "https://apple.com.example.org/a.ipsw",
            "https://notapple.com/a.ipsw",
            "https://apple.com@example.org/a.ipsw",
            "https://192.0.2.1/a.ipsw",
        ] {
            assert!(!check(url, true, false), "{url}");
            assert!(check(url, true, true), "{url}");
        }
        for url in ["file:///etc/passwd", "ftp://apple.com/a.ipsw", "a.ipsw", ""] {
            assert!(!check(url, true, true), "{url}");
        }

        let dir = Folder::new("foreign");
        let server = serve(body(1000), Behaviour::default());
        let fw = firmware(&server.url, &body(1000));
        let cancel = AtomicBool::new(false);
        let error = download_to(&fw, &dir.ipsw(), false, &cancel, &mut |_| {}).unwrap_err();
        assert!(error.to_string().contains("127.0.0.1"), "{error:#}");
        assert_eq!(requests(&server), 0);
    }

    #[test]
    fn a_check_counts_for_one_file_and_checksum() {
        let dir = Folder::new("verify");
        let path = dir.ipsw();
        let data = body(1000);
        fs::write(&path, &data).unwrap();
        let sum = hex::encode(Sha1::digest(&data));
        let check = |sum: &str| {
            let mut read = false;
            let good = verify(&path, Some(sum), None, &AtomicBool::new(false), &mut |_| {
                read = true
            });
            (good.unwrap(), read)
        };
        assert_eq!(check(&sum), (true, true));
        assert_eq!(check(&sum.to_uppercase()), (true, false));
        assert_eq!(check(&"0".repeat(40)), (false, true));
        fs::write(&path, body(1001)).unwrap();
        assert_eq!(check(&sum), (false, true));
    }

    #[test]
    fn recognises_files_in_the_folder() {
        let dir = Folder::new("local");
        let path = dir.ipsw();
        let data = sample::ipsw("18.2", "22C152", &["iPhone15,2"]);
        fs::write(&path, &data).unwrap();
        let file = local_entry(path.clone());
        assert_eq!(file.product.as_deref(), Some("iPhone15,2"));
        assert_eq!(file.buildid.as_deref(), Some("22C152"));
        assert!(!file.damaged);

        // copied from somewhere else, the notes belong to another file
        write_meta(&path, &firmware("", &data));
        let other = sample::ipsw("17.7.2", "21H221", &["iPad13,18", "iPad13,19"]);
        fs::write(&path, &other).unwrap();
        let file = local_entry(path.clone());
        assert_eq!(file.version.as_deref(), Some("17.7.2"));
        assert_eq!(known_checksum(&path), None);

        fs::write(&path, &other[..other.len() / 2]).unwrap();
        assert!(local_entry(path).damaged);
    }

    #[test]
    fn sorts_versions_as_numbers() {
        let mut versions = ["18.9", "18.10", "9.3.5", "18.10.1", "26.0", "18.1"];
        versions.sort_by_key(|v| version_key(v));
        let sorted = ["9.3.5", "18.1", "18.9", "18.10", "18.10.1", "26.0"];
        assert_eq!(versions, sorted);
        assert_eq!(version_key("18"), version_key("18.0.0"));
        assert_eq!(version_key(""), Vec::<u32>::new());
    }

    #[test]
    fn knows_product_types() {
        for good in ["iPhone15,2", "iPad13,18", "iPhone1,1"] {
            assert!(is_product(good), "{good}");
        }
        for bad in [
            "",
            "iPhone",
            "iPhone15",
            "iPhone15,2/../x",
            "../a1,2",
            "a b1,2",
            "15,2",
        ] {
            assert!(!is_product(bad), "{bad}");
        }
    }
}
