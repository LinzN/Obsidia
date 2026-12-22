//! Device detection and external tool handling (libimobiledevice).

use crate::download::{self, Cancelled};
use crate::i18n::{tr, trf};
use crate::lock::FileLock;
use crate::{system, usb};
use anyhow::{anyhow, bail, Result};
use std::collections::HashMap;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const REQUIRED_TOOLS: &[&str] = &["idevice_id", "ideviceinfo", "irecovery", "idevicerestore"];

#[cfg(windows)]
pub const INSTALL_HINT: &str = "\
The Windows installer already ships these tools.
Otherwise:
1. Install Apple's USB drivers: the 'Apple Devices' app (Microsoft Store) or iTunes
2. Install the libimobiledevice tools via MSYS2 (https://www.msys2.org):
     pacman -S mingw-w64-ucrt-x86_64-libimobiledevice mingw-w64-ucrt-x86_64-libirecovery mingw-w64-ucrt-x86_64-idevicerestore
3. Add C:\\msys64\\ucrt64\\bin to PATH, put the tools into a 'tools' folder next to
   obsidia.exe, or set OBSIDIA_TOOLS to their directory";
#[cfg(unix)]
pub const INSTALL_HINT: &str = "\
The packages on the release page already contain these tools.
Otherwise build them from the source code of Obsidia:
     packaging/build-tools.sh dist/tools
and set OBSIDIA_TOOLS to that folder";

/// Directories searched for the libimobiledevice tools, in order of priority:
/// `$OBSIDIA_TOOLS`, the tools of the package, `<exe dir>`, `$PATH`, and the
/// default folders of MSYS2 and Homebrew.
fn tool_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(d) = std::env::var_os("OBSIDIA_TOOLS") {
        dirs.push(PathBuf::from(d));
    }
    if let Some(exe_dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
    {
        dirs.push(exe_dir.join("tools"));
        if cfg!(target_os = "linux") {
            // /usr/bin/obsidia and /usr/lib/obsidia/tools
            dirs.extend(exe_dir.parent().map(|d| d.join("lib/obsidia/tools")));
        }
        dirs.push(exe_dir);
    }
    if let Some(path) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path));
    }
    // Apps started from Finder or a desktop launcher get a minimal PATH.
    if cfg!(target_os = "macos") {
        dirs.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
    } else if cfg!(unix) {
        dirs.extend(["/usr/bin", "/usr/local/bin"].map(PathBuf::from));
    }
    if cfg!(windows) {
        for d in [
            "C:\\msys64\\ucrt64\\bin",
            "C:\\msys64\\mingw64\\bin",
            "C:\\msys64\\clang64\\bin",
        ] {
            dirs.push(PathBuf::from(d));
        }
    }
    // PATH can contain empty and relative entries. They would make the tool
    // depend on the folder Obsidia was started from.
    dirs.retain(|d| d.is_absolute());
    dirs
}

/// True if `name` is an executable somewhere in PATH.
#[cfg(target_os = "linux")]
pub fn command_exists(name: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.is_absolute() && d.join(name).is_file()))
        .unwrap_or(false)
}

/// Locate an external tool, returning its full path.
pub fn find_tool(name: &str) -> Option<PathBuf> {
    let file = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    tool_dirs()
        .into_iter()
        .map(|d| d.join(&file))
        .find(|p| p.is_file())
}

/// Names of required tools that could not be found.
pub fn missing_tools() -> Vec<&'static str> {
    REQUIRED_TOOLS
        .iter()
        .copied()
        .filter(|t| find_tool(t).is_none())
        .collect()
}

/// Whether the restore tool is from the time before iOS 16. Since then the
/// system comes in several parts (cryptexes), and a restore without them
/// fails half-way. Ubuntu 24.04 and Debian 12 still install such a version.
pub fn restore_tool_is_old() -> bool {
    find_tool("idevicerestore")
        .and_then(|path| std::fs::read(path).ok())
        .is_some_and(|program| is_old(&program))
}

/// A script that starts the real program mentions neither.
fn is_old(program: &[u8]) -> bool {
    let mentions = |name: &[u8]| program.windows(name.len()).any(|part| part == name);
    mentions(b"RestoreSEP") && !mentions(b"Cryptex1")
}

/// Build a `Command` for an external tool. On Windows the tool's directory is
/// prepended to PATH (so its DLLs are found) and no console window is opened.
pub fn tool_cmd(name: &str) -> Result<Command> {
    let path = find_tool(name).ok_or_else(|| {
        anyhow!(trf(
            "\"{}\" is missing. Reinstall Obsidia or install the libimobiledevice tools:\n{}",
            &[&name, &INSTALL_HINT]
        ))
    })?;
    #[allow(unused_mut)]
    let mut cmd = Command::new(&path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
        // The MSYS2 builds of libcurl / OpenSSL look for their CA bundle at
        // <tools>/../etc/ssl/certs; point them there explicitly as well.
        if let Some(root) = path.parent().and_then(Path::parent) {
            let bundle = root
                .join("etc")
                .join("ssl")
                .join("certs")
                .join("ca-bundle.crt");
            if bundle.is_file() {
                cmd.env("CURL_CA_BUNDLE", &bundle);
                cmd.env("SSL_CERT_FILE", &bundle);
            }
        }
        if let Some(dir) = path.parent() {
            let mut paths = vec![dir.to_path_buf()];
            if let Some(old) = std::env::var_os("PATH") {
                paths.extend(std::env::split_paths(&old));
            }
            if let Ok(joined) = std::env::join_paths(paths) {
                cmd.env("PATH", joined);
            }
        }
    }
    Ok(cmd)
}

/// Turn a process start failure into an actionable error message.
pub fn spawn_error(name: &str, e: std::io::Error) -> anyhow::Error {
    let code = e.raw_os_error().filter(|_| cfg!(windows));
    // ERROR_APPCONTROL_POLICY (4551) / ERROR_ACCESS_DISABLED_BY_POLICY (1260):
    // Windows Smart App Control or an App Control policy refused to run the
    // (unsigned) tool.
    if matches!(code, Some(4551 | 1260)) {
        return anyhow!(trf(
            "Windows has blocked \"{}\": Smart App Control or a policy of your company does not allow programs without a signature. Use Obsidia from the Microsoft Store, or turn off Smart App Control under Windows Security > App & browser control. ({})",
            &[&name, &e]
        ));
    }
    // ERROR_VIRUS_INFECTED / ERROR_VIRUS_DELETED
    if matches!(code, Some(225 | 226)) {
        return anyhow!(trf(
            "The virus scanner has blocked \"{}\". Add an exception for the Obsidia folder. ({})",
            &[&name, &e]
        ));
    }
    anyhow!(trf("\"{}\" could not be started: {}", &[&name, &e]))
}

/// What a tool printed and how it ended.
#[derive(Debug, Clone, Default)]
pub struct Output {
    /// Exit code; `None` if the tool was stopped or crashed.
    pub code: Option<i32>,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    pub fn ok(&self) -> bool {
        self.code == Some(0)
    }

    /// Everything that was printed, line by line.
    pub fn lines(&self) -> impl Iterator<Item = &str> {
        self.stderr
            .lines()
            .chain(self.stdout.lines())
            .map(str::trim)
            .filter(|l| !l.is_empty())
    }

    /// Why it failed, for the user.
    pub fn reason(&self) -> String {
        if self.timed_out {
            return tr("The device does not answer.").into();
        }
        let line = self
            .lines()
            .find(|l| {
                let l = l.to_lowercase();
                ["error", "fail", "could not", "unable", "not found"]
                    .iter()
                    .any(|w| l.contains(w))
            })
            .or_else(|| self.lines().last());
        match (line, self.code) {
            (Some(line), _) => explain(line),
            (None, Some(code)) => trf("The tool ended with exit code {}.", &[&code]),
            (None, None) => tr("The tool crashed.").into(),
        }
    }
}

/// Adds what to do to the most common messages of the libimobiledevice tools.
pub fn explain(line: &str) -> String {
    let text = line
        .trim()
        .trim_start_matches("ERROR:")
        .trim_start_matches("Error:")
        .trim();
    let lower = text.to_lowercase();
    let known = |words: &[&str]| words.iter().any(|w| lower.contains(w));
    let hint = if known(&[
        "pairing dialog response pending",
        "(-19)",
        "code -19",
        "not paired",
        "accept the trust",
    ]) {
        tr("Unlock the device and confirm \"Trust this computer\".")
    } else if known(&["user denied pairing", "(-18)", "code -18"]) {
        tr("\"Trust this computer\" was declined on the device. Disconnect it, connect it again and confirm.")
    } else if known(&[
        "password protected",
        "(-17)",
        "code -17",
        "device is locked",
    ]) {
        tr("Unlock the device and try again.")
    } else if known(&["no device found", "no device with udid", "device not found"]) {
        tr("The device is no longer connected.")
    } else {
        return text.to_string();
    };
    format!("{hint} ({text})")
}

/// Reads a pipe on its own thread, so a full pipe can't block the tool.
fn read_pipe(
    stream: Option<impl Read + Send + 'static>,
    mut on_data: impl FnMut(&[u8]) + Send + 'static,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let Some(mut stream) = stream else { return };
        let mut buf = [0u8; 8192];
        loop {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => on_data(&buf[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        on_data(&[]);
    })
}

/// Waits until everything has been read that a tool has printed. The tool has
/// ended, but something it has started can keep the pipe open.
fn finish(readers: &[JoinHandle<()>]) {
    let start = Instant::now();
    while readers.iter().any(|r| !r.is_finished()) && start.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Runs a tool and collects what it prints. It is stopped after `timeout`: a
/// stuck helper would keep the USB device open and break everything that
/// follows, including a restore.
///
/// Fails if the tool can't be started at all, which must not be mistaken for
/// "no device connected".
pub fn exec(name: &str, args: &[&str], timeout: Duration) -> Result<Output> {
    let mut cmd = tool_cmd(name)?;
    cmd.args(args);
    exec_cmd(cmd, name, timeout)
}

/// Like [`exec`], for a prepared command.
pub fn exec_cmd(mut cmd: Command, name: &str, timeout: Duration) -> Result<Output> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| spawn_error(name, e))?;
    let (stdout, stderr) = (Arc::new(Mutex::new(Vec::new())), Arc::default());
    let into = |text: &Arc<Mutex<Vec<u8>>>| {
        let text = Arc::clone(text);
        move |data: &[u8]| text.lock().unwrap_or_else(|e| e.into_inner()).extend(data)
    };
    let readers = [
        read_pipe(child.stdout.take(), into(&stdout)),
        read_pipe(child.stderr.take(), into(&stderr)),
    ];
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if start.elapsed() < timeout => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    finish(&readers);
    let text = |of: &Mutex<Vec<u8>>| {
        let text = of.lock().unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&text).into_owned()
    };
    let out = Output {
        code: status.and_then(|s| s.code()),
        timed_out: status.is_none(),
        stdout: text(&stdout),
        stderr: text(&stderr),
    };
    match broken_installation(&out) {
        Some(reason) => Err(anyhow!(trf(
            "\"{}\" can't run on this computer: {}. Reinstall Obsidia or the libimobiledevice tools.",
            &[&name, &reason]
        ))),
        None => Ok(out),
    }
}

/// Recognises tools whose libraries are missing or don't fit.
fn broken_installation(out: &Output) -> Option<String> {
    if cfg!(windows) {
        // STATUS_DLL_NOT_FOUND, _INVALID_IMAGE_FORMAT, _ENTRYPOINT_NOT_FOUND,
        // _DLL_INIT_FAILED
        let code = out.code? as u32;
        return [0xC000_0135, 0xC000_007B, 0xC000_0139, 0xC000_0142]
            .contains(&code)
            .then(|| {
                trf(
                    "a program library (DLL) is missing or damaged, code {}",
                    &[&format!("{code:X}")],
                )
            });
    }
    if out.ok() {
        return None;
    }
    out.stderr
        .lines()
        .find(|l| {
            l.contains("error while loading shared libraries") || l.contains("Library not loaded")
        })
        .map(|l| l.trim().to_string())
}

/// Runs a short query and returns what it printed; `Ok(None)` if it failed
/// or did not answer in time.
pub fn run(name: &str, args: &[&str]) -> Result<Option<String>> {
    let timeout = match name {
        "irecovery" | "idevice_id" => 8,
        "ideviceinfo" => 15,
        _ => 60,
    };
    let out = exec(name, args, Duration::from_secs(timeout))?;
    Ok(out.ok().then_some(out.stdout))
}

/// Runs a long operation and passes on every line it prints. Lines are split
/// on `\n` and `\r` so that progress updates arrive live. Fails with
/// [`Cancelled`] if `cancel` was set; how it ended is up to the caller, as
/// not every tool reports problems with its exit code.
pub fn run_streaming(
    mut cmd: Command,
    stdin: Stdio,
    cancel: &AtomicBool,
    on_line: impl Fn(String) + Send + Sync + 'static,
) -> Result<ExitStatus> {
    download::check(cancel)?;
    let program = Path::new(cmd.get_program())
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut child = cmd
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| spawn_error(&program, e))?;

    let on_line = Arc::new(on_line);
    let by_line = || {
        let on_line = Arc::clone(&on_line);
        let mut line = Vec::new();
        move |data: &[u8]| {
            // the end of the output also ends the line
            let data = if data.is_empty() { b"\n" } else { data };
            for &b in data {
                if b != b'\n' && b != b'\r' {
                    line.push(b);
                } else if !line.is_empty() {
                    on_line(String::from_utf8_lossy(&line).into_owned());
                    line.clear();
                }
            }
        }
    };
    let readers = [
        read_pipe(child.stdout.take(), by_line()),
        read_pipe(child.stderr.take(), by_line()),
    ];
    let result = loop {
        if download::check(cancel).is_err() {
            stop(&mut child);
            break Err(anyhow!(Cancelled));
        }
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                stop(&mut child);
                break Err(e.into());
            }
        }
    };
    finish(&readers);
    result
}

/// Ends a tool, giving it the chance to say goodbye to the device first.
fn stop(child: &mut Child) {
    #[cfg(unix)]
    {
        // SAFETY: signals a child process that has not been waited for yet.
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(8) {
            if !matches!(child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Tools that are there but can't run, with the reason. Finds a damaged
/// installation before a device is touched.
pub fn unusable_tools() -> Vec<String> {
    REQUIRED_TOOLS
        .iter()
        .filter(|t| find_tool(t).is_some())
        .filter_map(|t| {
            exec(t, &["--version"], Duration::from_secs(15))
                .err()
                .map(|e| format!("{e:#}"))
        })
        .collect()
}

/// Keeps queries away from the device while a restore or backup runs,
/// otherwise they compete for the USB connection. Queries can run in
/// parallel with each other. The lock file does the same for other copies of
/// Obsidia, including a restore that goes on after Obsidia was closed.
static DEVICE_LOCK: std::sync::RwLock<()> = std::sync::RwLock::new(());

fn lock_file() -> Option<PathBuf> {
    Some(crate::firmware::cache_dir().ok()?.join("device.lock"))
}

fn in_use_elsewhere() -> anyhow::Error {
    anyhow!(tr(
        "Another copy of Obsidia is working with a device. Wait until it has finished."
    ))
}

/// Exclusive access to the devices. The file is released first, see [`shared`].
pub struct Exclusive {
    file: Option<FileLock>,
    _local: std::sync::RwLockWriteGuard<'static, ()>,
}

impl Exclusive {
    /// Standard input for the tool that does the work. It holds the lock as
    /// long as the tool is running.
    pub fn stdin(&self) -> Stdio {
        self.file.as_ref().map_or_else(Stdio::null, FileLock::stdin)
    }
}

/// Exclusive access to the device for a longer operation (e.g. a restore).
/// Waits for running queries to finish.
pub fn exclusive() -> Result<Exclusive> {
    let local = DEVICE_LOCK.write().unwrap_or_else(|e| e.into_inner());
    let start = Instant::now();
    let file = loop {
        match lock_file().map(|p| FileLock::exclusive(&p)) {
            Some(Ok(Some(file))) => break Some(file),
            Some(Ok(None)) if start.elapsed() < Duration::from_secs(20) => {
                std::thread::sleep(Duration::from_millis(200));
            }
            Some(Ok(None)) => return Err(in_use_elsewhere()),
            // no file locks here: only this copy of Obsidia is protected
            Some(Err(_)) | None => break None,
        }
    };
    Ok(Exclusive {
        file,
        _local: local,
    })
}

pub struct Shared {
    _file: Option<FileLock>,
    _local: std::sync::RwLockReadGuard<'static, ()>,
}

/// Shared access for short queries. Fails if another copy of Obsidia needs
/// the device for itself.
pub fn shared() -> Result<Shared> {
    let local = DEVICE_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let start = Instant::now();
    let file = loop {
        match lock_file().map(|p| FileLock::shared(&p)) {
            Some(Ok(Some(file))) => break Some(file),
            Some(Ok(None)) if start.elapsed() < Duration::from_secs(1) => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Some(Ok(None)) => return Err(in_use_elsewhere()),
            Some(Err(_)) | None => break None,
        }
    };
    Ok(Shared {
        _file: file,
        _local: local,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub enum Mode {
    Normal,
    Recovery,
    Dfu,
    Other(String),
}

impl std::fmt::Display for Mode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Mode::Normal => write!(f, "Normal"),
            Mode::Recovery => write!(f, "Recovery"),
            Mode::Dfu => write!(f, "DFU"),
            Mode::Other(s) => write!(f, "{s}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Device {
    pub mode: Mode,
    pub udid: String,
    pub ecid: String,
    pub product: String,
    pub name: String,
    pub version: Option<String>,
    pub build: Option<String>,
    pub serial: Option<String>,
    pub battery: Option<u8>,
    pub capacity: Option<u64>,
    /// Whether the device was unlocked and "Trust this computer" confirmed.
    /// `None` until it is known. Not needed outside normal mode.
    pub trusted: Option<bool>,
}

impl Device {
    pub fn kind(&self) -> &'static str {
        if self.product.starts_with("iPhone") {
            "iPhone"
        } else if self.product.starts_with("iPad") {
            "iPad"
        } else if self.product.starts_with("iPod") {
            "iPod touch"
        } else {
            "Apple device"
        }
    }

    /// UDID in normal mode, ECID otherwise. It changes with the mode, see
    /// [`Device::is`].
    pub fn key(&self) -> &str {
        if self.udid.is_empty() {
            &self.ecid
        } else {
            &self.udid
        }
    }

    /// Whether both are the same device, in whatever mode.
    pub fn is(&self, other: &Device) -> bool {
        same_device(self, &other.ecid) || (!self.key().is_empty() && self.key() == other.key())
    }

    /// The device does not answer questions, because it is locked or does not
    /// trust this computer.
    pub fn is_locked(&self) -> bool {
        self.mode == Mode::Normal && self.trusted == Some(false)
    }

    /// Name that can't be confused with another device:
    /// `iPhone "Anna" (F2LXK1ABCD)`.
    pub fn label(&self) -> String {
        let mut label = self.kind().to_string();
        match self.name.as_str() {
            "" | "?" | "-" => {}
            // in recovery mode the name is the model
            name if self.mode != Mode::Normal => label = name.to_string(),
            name => label.push_str(&format!(" \"{name}\"")),
        }
        let id = self
            .serial
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if self.ecid.is_empty() {
                    &self.udid
                } else {
                    &self.ecid
                }
            });
        if !id.is_empty() {
            label.push_str(&format!(" ({id})"));
        }
        label
    }

    /// Whether `id` means this device: a UDID, serial number or ECID (decimal
    /// or hexadecimal).
    pub fn is_called(&self, id: &str) -> bool {
        let id = id.trim();
        let same = |own: &str| !own.is_empty() && own.eq_ignore_ascii_case(id);
        same(&self.udid)
            || self.serial.as_deref().is_some_and(same)
            || same_device(self, id)
            || same_device(self, &format!("0x{id}"))
    }
}

pub(crate) fn parse_kv(text: &str) -> HashMap<String, String> {
    text.lines()
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect()
}

fn query(udid: &str, domain: Option<&str>, key: &str) -> Option<String> {
    let mut args = vec!["-u", udid, "-k", key];
    if let Some(d) = domain {
        args.extend(["-q", d]);
    }
    run("ideviceinfo", &args)
        .ok()
        .flatten()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Details of devices in normal mode. Reading them is slow (and hangs until
/// the user trusts the computer), so a scan only lists the UDIDs and the
/// details are fetched in the background.
struct Cached {
    device: Device,
    /// Full details (paired connection) available.
    complete: bool,
    fetched: Instant,
    pending: bool,
}

static DETAILS: Mutex<Option<HashMap<String, Cached>>> = Mutex::new(None);

/// Full details are re-read after this time (battery level).
const DETAILS_TTL: Duration = Duration::from_secs(30);
/// Retry interval while the device is not trusted yet.
const UNTRUSTED_RETRY: Duration = Duration::from_secs(3);

fn details() -> std::sync::MutexGuard<'static, Option<HashMap<String, Cached>>> {
    DETAILS.lock().unwrap_or_else(|e| e.into_inner())
}

/// UDIDs since 2018 contain the ECID: `00008120-001319160286001E`.
fn ecid_in(udid: &str) -> Option<String> {
    let (chip, ecid) = udid.split_once('-')?;
    let hex = |s: &str, len| s.len() == len && s.chars().all(|c| c.is_ascii_hexdigit());
    (hex(chip, 8) && hex(ecid, 16)).then(|| format!("0x{ecid}"))
}

fn device_from_info(udid: &str, info: &HashMap<String, String>) -> Device {
    Device {
        mode: Mode::Normal,
        udid: udid.to_string(),
        ecid: info
            .get("UniqueChipID")
            .cloned()
            .or_else(|| ecid_in(udid))
            .unwrap_or_default(),
        product: info
            .get("ProductType")
            .cloned()
            .unwrap_or_else(|| "?".into()),
        name: info
            .get("DeviceName")
            .cloned()
            .unwrap_or_else(|| "?".into()),
        version: info.get("ProductVersion").cloned(),
        build: info.get("BuildVersion").cloned(),
        serial: info.get("SerialNumber").cloned(),
        battery: None,
        capacity: None,
        trusted: None,
    }
}

/// Basic information over an unpaired connection: fast and works before
/// the user confirmed "Trust this computer".
fn basic_info(udid: &str) -> Option<Device> {
    let out = exec("ideviceinfo", &["-u", udid, "-s"], Duration::from_secs(5)).ok()?;
    let info = parse_kv(&out.stdout);
    info.contains_key("ProductType")
        .then(|| device_from_info(udid, &info))
}

fn full_info(udid: &str) -> Option<Device> {
    let out = run("ideviceinfo", &["-u", udid]).ok().flatten()?;
    let info = parse_kv(&out);
    if !info.contains_key("ProductType") {
        return None;
    }
    let mut dev = device_from_info(udid, &info);
    dev.trusted = Some(true);
    dev.battery = query(
        udid,
        Some("com.apple.mobile.battery"),
        "BatteryCurrentCapacity",
    )
    .and_then(|s| s.parse().ok());
    dev.capacity =
        query(udid, Some("com.apple.disk_usage"), "TotalDiskCapacity").and_then(|s| s.parse().ok());
    Some(dev)
}

/// Reads the full details of `udid` on a background thread.
fn refresh_details(udid: String) {
    std::thread::spawn(move || {
        let full = shared().ok().and_then(|_lock| full_info(&udid));
        let mut map = details();
        let Some(entry) = map.as_mut().and_then(|m| m.get_mut(&udid)) else {
            return; // unplugged in the meantime
        };
        entry.pending = false;
        entry.fetched = Instant::now();
        if full.is_none() {
            // locked, or the trust was withdrawn
            entry.device.trusted = Some(false);
        }
        if let Some(mut dev) = full {
            // keep what the basic query found if the full one lacks it
            if dev.ecid.is_empty() {
                dev.ecid = entry.device.ecid.clone();
            }
            entry.device = dev;
            entry.complete = true;
        }
    });
}

/// Devices booted into iOS/iPadOS (visible via usbmuxd / Apple Mobile Device
/// Service). Quick, even if there are none.
pub fn normal_devices() -> Result<Vec<Device>> {
    let _lock = shared()?;
    let out = exec("idevice_id", &["-l"], Duration::from_secs(8))?;
    if out.timed_out {
        bail!(tr(
            "The system service for Apple devices does not answer. Disconnect the device and connect it again, or restart the computer."
        ));
    }
    // On Linux usbmuxd only runs while a device is connected, so an error
    // usually means that there is none; see `connection_problem` for the rest.
    let mut udids: Vec<String> = Vec::new();
    for udid in out.stdout.lines().map(str::trim) {
        if out.ok() && !udid.is_empty() && !udids.iter().any(|u| u == udid) {
            udids.push(udid.to_string());
        }
    }

    // forget unplugged devices, so details are read again on reconnect
    details()
        .get_or_insert_with(HashMap::new)
        .retain(|udid, _| udids.contains(udid));

    let mut devs = Vec::new();
    for udid in udids {
        let known = details().as_ref().and_then(|m| m.get(&udid)).map(|c| {
            let age = c.fetched.elapsed();
            let stale = if c.complete {
                age > DETAILS_TTL
            } else {
                age > UNTRUSTED_RETRY
            };
            (c.device.clone(), stale && !c.pending)
        });
        let (dev, refresh) = match known {
            Some(known) => known,
            None => {
                // new device: show it right away with the basic information
                let dev =
                    basic_info(&udid).unwrap_or_else(|| device_from_info(&udid, &HashMap::new()));
                details().get_or_insert_with(HashMap::new).insert(
                    udid.clone(),
                    Cached {
                        device: dev.clone(),
                        complete: false,
                        fetched: Instant::now(),
                        pending: false,
                    },
                );
                (dev, true)
            }
        };
        if refresh {
            if let Some(entry) = details().as_mut().and_then(|m| m.get_mut(&udid)) {
                entry.pending = true;
            }
            refresh_details(udid.clone());
        }
        devs.push(dev);
    }
    Ok(devs)
}

/// How often `irecovery` is asked although no device in recovery mode is seen
/// on USB, in case Apple introduces a mode Obsidia doesn't know yet.
const ASK_ANYWAY: Duration = Duration::from_secs(30);

/// Devices in Recovery or DFU mode. Can take several seconds if there is
/// none, as irecovery waits for one.
pub fn recovery_devices() -> Result<Vec<Device>> {
    static ASKED: Mutex<Option<Instant>> = Mutex::new(None);
    let mut ecids = Vec::new();
    if let Some(devices) = usb::apple_devices() {
        let devices: Vec<_> = devices.into_iter().filter(|d| d.is_recovery()).collect();
        if devices.is_empty() {
            let mut asked = ASKED.lock().unwrap_or_else(|e| e.into_inner());
            if asked.is_some_and(|t| t.elapsed() < ASK_ANYWAY) {
                return Ok(Vec::new());
            }
            *asked = Some(Instant::now());
        }
        ecids.extend(devices.into_iter().filter_map(|d| d.ecid));
    }
    let _lock = shared()?;
    let ask = |args: &[&str]| -> Result<Option<Device>> {
        let out = exec("irecovery", args, Duration::from_secs(10))?;
        Ok(out.ok().then(|| parse_recovery(&out.stdout)).flatten())
    };
    let mut found = Vec::new();
    // irecovery talks to one device at a time, it has to be told which one
    if ecids.len() > 1 {
        for ecid in &ecids {
            found.extend(ask(&["-i", ecid, "-q"])?);
        }
    }
    if found.is_empty() {
        found.extend(ask(&["-q"])?);
    }
    Ok(found)
}

fn parse_recovery(text: &str) -> Option<Device> {
    let info = parse_kv(text);
    let value = |key: &str| {
        info.get(key)
            .filter(|v| !v.is_empty() && *v != "N/A")
            .cloned()
    };
    let mode = value("MODE")?;
    let mode = match mode.to_ascii_lowercase().as_str() {
        "recovery" => Mode::Recovery,
        // also "DFU via Debug USB (KIS)"
        m if m.starts_with("dfu") => Mode::Dfu,
        _ => Mode::Other(mode),
    };
    Some(Device {
        mode,
        udid: String::new(),
        ecid: value("ECID").unwrap_or_default(),
        product: value("PRODUCT").unwrap_or_else(|| "?".into()),
        name: value("NAME").unwrap_or_else(|| "-".into()),
        version: None,
        build: None,
        serial: value("SRNM"),
        battery: None,
        capacity: None,
        trusted: Some(true),
    })
}

/// All devices with their details. Takes a few seconds; the window looks for
/// devices in both modes on its own.
pub fn all_devices() -> Result<Vec<Device>> {
    let recovery = std::thread::spawn(recovery_devices);
    let mut devices = normal_devices()?;
    let start = Instant::now();
    let pending = || {
        details()
            .iter()
            .flat_map(HashMap::values)
            .any(|c| c.pending)
    };
    while pending() && start.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(50));
    }
    if let Some(known) = details().as_ref() {
        for dev in &mut devices {
            if let Some(cached) = known.get(&dev.udid) {
                *dev = cached.device.clone();
            }
        }
    }
    for dev in recovery.join().unwrap_or(Ok(Vec::new()))? {
        // a device that just changes its mode can be in both lists
        if !devices.iter().any(|d| d.is(&dev)) {
            devices.push(dev);
        }
    }
    Ok(devices)
}

/// Why a device that is plugged in is not among the `found` ones. `None` if
/// all are there or the system can't tell.
pub fn connection_problem(found: &[Device]) -> Option<String> {
    diagnose_usb(&usb::apple_devices()?, found, cfg!(windows)).map(String::from)
}

fn diagnose_usb(
    plugged: &[usb::UsbDevice],
    found: &[Device],
    windows: bool,
) -> Option<&'static str> {
    let recovery: Vec<_> = plugged.iter().filter(|d| d.is_recovery()).collect();
    let normal = plugged.iter().filter(|d| d.is_normal()).count();
    let found_normal = found.iter().filter(|d| d.mode == Mode::Normal).count();
    if recovery.len() > found.len() - found_normal {
        let usable = recovery.iter().all(|d| d.usable);
        return Some(match (windows, usable) {
            (true, true) => tr("A device in recovery or DFU mode is connected, but another program is using it. Close iTunes and the Apple Devices app, then disconnect the device and connect it again."),
            (true, false) => tr("A device in recovery or DFU mode is connected, but Windows has no working driver for it. Install the Apple drivers (Toolbox), then disconnect the device and connect it again."),
            (false, true) => tr("A device in recovery or DFU mode is connected, but it does not answer. Disconnect it and connect it again, or restart it with its buttons."),
            (false, false) => tr("A device in recovery or DFU mode is connected, but Obsidia may not access it. Add your user to the group \"plugdev\", sign in again and reconnect the device."),
        });
    }
    if normal <= found_normal {
        return None;
    }
    Some(if windows {
        tr("An iPhone or iPad is connected, but the Apple driver does not report it. Install the Apple drivers (Toolbox) or restart the computer.")
    } else {
        tr("An iPhone or iPad is connected, but the service usbmuxd does not report it. Restart it with: sudo systemctl restart usbmuxd")
    })
}

pub fn no_device_hint() -> &'static str {
    if cfg!(windows) {
        "check the cable, the 'Trust this computer' prompt and that the Apple Devices app / iTunes is installed"
    } else if cfg!(target_os = "macos") {
        "check the cable and the 'Trust this computer' prompt"
    } else {
        "check the cable, the 'Trust this computer' prompt and that usbmuxd is running"
    }
}

pub fn enter_recovery(dev: &Device) -> Result<()> {
    let _lock = exclusive()?;
    let out = exec(
        "ideviceenterrecovery",
        &[&dev.udid],
        Duration::from_secs(60),
    )?;
    if !out.ok() {
        bail!("{}", out.reason());
    }
    Ok(())
}

/// Restarts a device from recovery mode. The ECID makes sure that it is this
/// one, if several are connected.
pub fn exit_recovery(dev: &Device) -> Result<()> {
    if dev.mode == Mode::Dfu {
        bail!(tr(
            "A device in DFU mode does not react to commands. Restart it with its buttons, see Recovery & DFU."
        ));
    }
    let _lock = exclusive()?;
    let out = irecovery(&dev.ecid, "-n")?;
    if !out.ok() {
        bail!("{}", out.reason());
    }
    Ok(())
}

/// USB reset of a device in recovery / DFU mode.
pub fn reset_recovery_usb(ecid: &str) {
    if let Ok(_lock) = exclusive() {
        let _ = irecovery(ecid, "-r");
    }
}

fn irecovery(ecid: &str, action: &str) -> Result<Output> {
    let mut args = Vec::new();
    if parse_ecid(ecid).is_some() {
        args.extend(["-i", ecid]);
    }
    args.push(action);
    exec("irecovery", &args, Duration::from_secs(15))
}

/// Default backup directory for a device.
pub fn default_backup_dir() -> PathBuf {
    crate::firmware::data_dir().join("Backups")
}

/// ECIDs come as decimal (lockdown) or hex (recovery / DFU); compare the value.
pub fn parse_ecid(ecid: &str) -> Option<u64> {
    let e = ecid.trim();
    match e.strip_prefix("0x").or_else(|| e.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => e.parse().ok(),
    }
}

pub fn same_device(a: &Device, ecid: &str) -> bool {
    match (parse_ecid(&a.ecid), parse_ecid(ecid)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// Waits until the device with `ecid` shows up again, in any mode.
pub fn wait_for_device(
    ecid: &str,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Option<Device>> {
    use std::sync::mpsc::channel;

    let start = Instant::now();
    while start.elapsed() < timeout {
        // whichever way finds it first
        let (tx, rx) = channel();
        let other = tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(normal_devices().unwrap_or_default());
        });
        std::thread::spawn(move || {
            let _ = other.send(recovery_devices().unwrap_or_default());
        });
        loop {
            download::check(cancel)?;
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(devices) => {
                    if let Some(d) = devices.into_iter().find(|d| same_device(d, ecid)) {
                        return Ok(Some(d));
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        download::pause(Duration::from_secs(1), cancel)?;
    }
    Ok(None)
}

/// State of Apple's "Apple Mobile Device Service" on Windows. It comes with
/// the Apple Devices app, iTunes or the Apple Mobile Device Support package;
/// without it no device in normal mode can be seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceState {
    Missing,
    Stopped,
    Running,
}

/// `None` if unknown or not applicable.
pub fn apple_service_state() -> Option<ServiceState> {
    if !cfg!(windows) {
        return None;
    }
    let mut cmd = system::command("sc");
    cmd.args(["query", "Apple Mobile Device Service"]);
    let out = exec_cmd(cmd, "sc", Duration::from_secs(10)).ok()?;
    // 1060: the service does not exist
    if out.code == Some(1060) {
        return Some(ServiceState::Missing);
    }
    if !out.ok() {
        return None;
    }
    Some(if out.stdout.contains("RUNNING") {
        ServiceState::Running
    } else {
        ServiceState::Stopped
    })
}

/// Apple apps that grab a device in recovery mode for their own restore
/// dialog (Windows), which blocks uploads from idevicerestore.
pub fn blocking_apple_apps() -> Vec<&'static str> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let mut cmd = system::command("tasklist");
    cmd.args(["/FO", "CSV", "/NH"]);
    let Ok(out) = exec_cmd(cmd, "tasklist", Duration::from_secs(20)) else {
        return Vec::new();
    };
    let list = out.stdout.to_lowercase();
    let mut apps = Vec::new();
    if list.contains("\"appledevices.exe\"") {
        apps.push("Apple Devices");
    }
    if list.contains("\"itunes.exe\"") {
        apps.push("iTunes");
    }
    apps
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_a_restore_tool_from_before_ios_16() {
        assert!(is_old(
            b"\x7fELF..BbSkipCache\0RestoreSEP\0RestoreDeviceTree\0"
        ));
        assert!(!is_old(b"\x7fELF..RestoreSEP\0Cryptex1,SystemOS\0"));
        assert!(!is_old(
            b"#!/bin/sh\nexec /opt/tools/idevicerestore \"$@\"\n"
        ));
    }

    #[test]
    fn parses_ecids() {
        assert_eq!(parse_ecid("0x001319160286001e"), Some(0x1319160286001e));
        assert_eq!(parse_ecid("5375606879813662"), Some(5375606879813662));
        assert_eq!(
            parse_ecid("0x001319160286001e"),
            parse_ecid("5375606879813662")
        );
        assert_eq!(parse_ecid(""), None);
    }

    fn normal() -> Device {
        let info = parse_kv(
            "UniqueChipID: 5375606879813662\nProductType: iPhone15,2\n\
             DeviceName: Anna\nSerialNumber: F2LXK1ABCD",
        );
        device_from_info("00008120-001319160286001E", &info)
    }

    const RECOVERY: &str = "CPID: 0x8120\nECID: 0x001319160286001e\nSRNM: N/A\n\
                            MODE: Recovery\nPRODUCT: iPhone15,2\nNAME: iPhone 14 Pro\n";

    #[test]
    fn recognises_a_device_in_every_mode() {
        let recovery = parse_recovery(RECOVERY).unwrap();
        assert_eq!(recovery.mode, Mode::Recovery);
        assert_eq!(recovery.serial, None);
        assert!(normal().is(&recovery) && recovery.is(&normal()));
        assert!(!recovery.is(&Device {
            ecid: "0x001319160286001F".into(),
            ..recovery.clone()
        }));
        // the ECID is known even if the device refuses to tell it
        let silent = device_from_info("00008120-001319160286001E", &HashMap::new());
        assert!(silent.is(&recovery));
        let old = device_from_info("8a3f5e1b2c4d6e7f8091a2b3c4d5e6f708192a3b", &HashMap::new());
        assert_eq!(old.ecid, "");
        assert!(!old.is(&recovery) && old.is(&old));

        let dfu = RECOVERY.replace("Recovery", "DFU via Debug USB (KIS)");
        assert_eq!(parse_recovery(&dfu).unwrap().mode, Mode::Dfu);
        assert!(parse_recovery("ERROR: Unable to connect to device").is_none());
    }

    #[test]
    fn tells_why_a_device_is_missing() {
        let plugged = |product_id, usable| usb::UsbDevice {
            product_id,
            ecid: None,
            usable,
        };
        let recovery = parse_recovery(RECOVERY).unwrap();
        let check = |plugged: &[usb::UsbDevice], found: &[Device]| {
            [true, false].map(|windows| diagnose_usb(plugged, found, windows))
        };
        assert_eq!(check(&[], &[]), [None, None]);
        assert_eq!(check(&[plugged(0x12a8, true)], &[normal()]), [None, None]);
        assert_eq!(
            check(&[plugged(0x1281, false)], std::slice::from_ref(&recovery)),
            [None, None]
        );
        // an Apple keyboard is not an iPhone
        assert_eq!(check(&[plugged(0x024f, true)], &[]), [None, None]);

        let [windows, linux] = check(&[plugged(0x12a8, true)], &[]);
        assert!(windows.unwrap().contains("Apple driver"));
        assert!(linux.unwrap().contains("usbmuxd"));
        let [windows, linux] = check(&[plugged(0x1281, false)], &[normal()]);
        assert!(windows.unwrap().contains("no working driver"));
        assert!(linux.unwrap().contains("plugdev"));
        // one of two is missing
        let two = [plugged(0x1281, true), plugged(0x1227, true)];
        assert!(check(&two, &[recovery])[0]
            .unwrap()
            .contains("another program"));
    }

    #[test]
    fn labels_are_unmistakable() {
        assert_eq!(normal().label(), "iPhone \"Anna\" (F2LXK1ABCD)");
        assert_eq!(
            parse_recovery(RECOVERY).unwrap().label(),
            "iPhone 14 Pro (0x001319160286001e)"
        );
    }

    #[test]
    fn finds_a_device_by_any_of_its_numbers() {
        for id in [
            "00008120-001319160286001E",
            "00008120-001319160286001e",
            "f2lxk1abcd",
            "5375606879813662",
            "0x1319160286001E",
            "1319160286001e",
        ] {
            assert!(normal().is_called(id), "{id}");
        }
        for id in ["", "0", "F2LXK1ABC", "0x1319160286001F"] {
            assert!(!normal().is_called(id), "{id}");
        }
    }

    #[test]
    fn explains_common_errors() {
        let out = |stderr: &str| Output {
            code: Some(255),
            stderr: stderr.into(),
            ..Default::default()
        };
        let reason =
            out("ERROR: Could not connect to lockdownd: Pairing dialog response pending (-19)\n")
                .reason();
        assert!(
            reason.starts_with("Unlock the device and confirm"),
            "{reason}"
        );
        assert_eq!(out("ERROR: Something new\n").reason(), "Something new");
        assert_eq!(out("").reason(), "The tool ended with exit code 255.");
        let late = Output {
            timed_out: true,
            ..Default::default()
        };
        assert_eq!(late.reason(), "The device does not answer.");
    }

    #[cfg(unix)]
    fn shell(script: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        cmd
    }

    #[test]
    #[cfg(unix)]
    fn stops_tools_that_hang() {
        let start = Instant::now();
        let out = exec_cmd(
            shell("echo one; sleep 30"),
            "sh",
            Duration::from_millis(300),
        )
        .unwrap();
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(out.timed_out && !out.ok());
        assert_eq!(out.stdout, "one\n");
    }

    #[test]
    #[cfg(unix)]
    fn a_broken_installation_is_not_an_empty_list() {
        let script = "echo 'idevice_id: error while loading shared libraries: libplist-2.0.so.4: \
                      cannot open shared object file' >&2; exit 127";
        let error = exec_cmd(shell(script), "idevice_id", Duration::from_secs(5)).unwrap_err();
        assert!(error.to_string().contains("libplist-2.0.so.4"), "{error}");
    }

    #[test]
    #[cfg(unix)]
    fn cancel_ends_a_long_operation() {
        use std::sync::Arc;
        let cancel = Arc::new(AtomicBool::new(false));
        let lines = Arc::new(Mutex::new(Vec::new()));
        let (stop, seen) = (cancel.clone(), lines.clone());
        let start = Instant::now();
        // like idevicerestore, the script cleans up when it is told to stop
        let script =
            "trap 'echo cleaned up; exit 0' TERM; echo working; while true; do sleep 0.05; done";
        let result = run_streaming(shell(script), Stdio::null(), &cancel, move |line| {
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            seen.lock().unwrap().push(line);
        });
        assert!(download::is_cancelled(&result.unwrap_err()));
        assert!(start.elapsed() < Duration::from_secs(5));
        assert_eq!(*lines.lock().unwrap(), ["working", "cleaned up"]);
    }
}
