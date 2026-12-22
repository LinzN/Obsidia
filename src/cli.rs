//! Command line interface.

use crate::device::{self, Device, Mode};
use crate::firmware;
use crate::job::{Event, Report};
use crate::restore::{self, Order, Source};
use crate::settings::Settings;
use crate::updater::{self, Installed};
use crate::{backup, download, media, system};
use anyhow::{anyhow, bail, Result};
use clap::Subcommand;
use indicatif::{ProgressBar, ProgressStyle};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Subcommand)]
pub enum Cmd {
    /// Open the graphical user interface (default)
    Gui,
    /// List connected iPhones / iPads
    List,
    /// List firmwares for a device
    Firmwares {
        /// Product type, e.g. iPhone14,5 or iPad13,1 (default: connected device)
        #[arg(short, long)]
        product: Option<String>,
        /// Include unsigned firmwares
        #[arg(short, long)]
        all: bool,
    },
    /// Download a signed IPSW into the cache
    Download {
        #[arg(short, long)]
        product: Option<String>,
        /// iOS/iPadOS version or build (default: latest signed)
        #[arg(short, long)]
        version: Option<String>,
    },
    /// Flash firmware onto the device
    Flash {
        /// iOS/iPadOS version or build (default: latest signed)
        #[arg(short, long)]
        version: Option<String>,
        /// Use a local IPSW file instead of downloading
        #[arg(short = 'f', long)]
        ipsw: Option<PathBuf>,
        /// Update and keep user data instead of erase-restore
        #[arg(long)]
        update: bool,
        /// Do not ask for confirmation
        #[arg(short, long)]
        yes: bool,
        /// Verbose idevicerestore output
        #[arg(short, long)]
        debug: bool,
    },
    /// Put the device into recovery mode
    Recovery,
    /// Kick the device out of recovery mode
    ExitRecovery,
    /// Check GitHub for a newer version and install it
    Update {
        /// Only check, do not install
        #[arg(long)]
        check: bool,
    },
    /// Create a local backup via idevicebackup2
    Backup { dir: Option<PathBuf> },
}

fn check_tools() -> Result<()> {
    let missing = device::missing_tools();
    if !missing.is_empty() {
        bail!(
            "missing tools: {}\n{}",
            missing.join(", "),
            device::INSTALL_HINT
        );
    }
    Ok(())
}

fn pick_device(sel: Option<&str>) -> Result<Device> {
    pick(device::all_devices()?, sel)
}

fn pick(mut devs: Vec<Device>, sel: Option<&str>) -> Result<Device> {
    if let Some(sel) = sel {
        return devs
            .into_iter()
            .find(|d| d.is_called(sel))
            .ok_or_else(|| anyhow!("device '{sel}' not found"));
    }
    if devs.len() > 1 {
        let list: Vec<String> = devs
            .iter()
            .map(|d| format!("  {}  {} [{}]", d.key(), d.label(), d.mode))
            .collect();
        bail!(
            "multiple devices connected - select one with --udid (UDID, ECID or serial number):\n{}",
            list.join("\n")
        );
    }
    devs.pop().ok_or_else(|| {
        let hint =
            device::connection_problem(&[]).unwrap_or_else(|| device::no_device_hint().into());
        anyhow!("no device found - {hint}")
    })
}

fn product_or_device(product: Option<String>, sel: Option<&str>) -> Result<String> {
    match product {
        Some(p) => Ok(p),
        None => {
            check_tools()?;
            product_of(&pick_device(sel)?)
        }
    }
}

fn product_of(dev: &Device) -> Result<String> {
    if dev.product == "?" {
        bail!(
            "{} does not report its model - unlock it and confirm \"Trust this computer\"",
            dev.label()
        );
    }
    Ok(dev.product.clone())
}

/// Set by Ctrl+C.
static CANCEL: AtomicBool = AtomicBool::new(false);

/// From now on Ctrl+C stops the running operation cleanly. Pressing it again
/// ends Obsidia at once.
fn catch_interrupts() {
    #[cfg(unix)]
    {
        extern "C" fn handler(_: libc::c_int) {
            if CANCEL.swap(true, Ordering::Relaxed) {
                // SAFETY: may be called in a signal handler.
                unsafe { libc::_exit(130) }
            }
        }
        let handler = handler as extern "C" fn(libc::c_int);
        for signal in [libc::SIGINT, libc::SIGTERM] {
            // SAFETY: the handler only uses an atomic flag and _exit.
            unsafe { libc::signal(signal, handler as libc::sighandler_t) };
        }
    }
    #[cfg(windows)]
    {
        unsafe extern "system" fn handler(_: u32) -> i32 {
            // 0 passes it on to the default handler, which ends the program
            i32::from(!CANCEL.swap(true, Ordering::Relaxed))
        }
        // SAFETY: the handler only uses an atomic flag.
        unsafe { windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(handler), 1) };
    }
}

/// Prints what a long operation reports. In a terminal the last line shows
/// the progress.
fn console() -> (Report, ProgressBar) {
    let bar = ProgressBar::new(100);
    if let Ok(style) = ProgressStyle::with_template("[{bar:30.cyan/blue}] {percent}%  {msg}") {
        bar.set_style(style.progress_chars("=> "));
    }
    let shown = bar.clone();
    let report = Report::new(move |event| match event {
        Event::Log(line) => shown.suspend(|| println!("{}", line.trim())),
        Event::Status(text, None) | Event::Action(text) => shown.suspend(|| println!("==> {text}")),
        Event::Status(text, Some(percent)) => {
            shown.set_message(text);
            shown.set_position(percent as u64);
        }
        Event::Percent(percent) => {
            shown.set_message("");
            shown.set_position(percent as u64);
        }
    });
    (report, bar)
}

/// Runs a long operation that can be stopped with Ctrl+C.
fn long<T>(work: impl FnOnce(&AtomicBool, &Report) -> Result<T>) -> Result<T> {
    catch_interrupts();
    let _awake = system::KeepAwake::new();
    let (report, bar) = console();
    let result = work(&CANCEL, &report);
    bar.finish_and_clear();
    // what the interruption means for the device is in the outermost message
    result.map_err(|e| {
        if download::is_cancelled(&e) {
            anyhow!("{e}")
        } else {
            e
        }
    })
}

fn confirm(prompt: &str) -> Result<bool> {
    print!("{prompt} [y/N] ");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    Ok(matches!(
        line.trim().to_lowercase().as_str(),
        "y" | "yes" | "j" | "ja"
    ))
}

fn download_firmware(fw: &firmware::Firmware) -> Result<PathBuf> {
    println!("{}", fw.file_name());
    long(|cancel, report| {
        firmware::download(fw, cancel, |p| {
            report.progress(restore::progress_text(&p), p.percent());
        })
    })
}

pub fn run(cmd: Cmd, sel: Option<&str>) -> Result<()> {
    let (settings, problem) = Settings::load();
    if let Some(problem) = problem {
        eprintln!("warning: {problem}");
    }
    firmware::set_firmware_dir(settings.firmware_dir.clone());
    match cmd {
        Cmd::Gui => unreachable!("handled in main"),
        Cmd::List => {
            check_tools()?;
            let devs = device::all_devices()?;
            match device::connection_problem(&devs) {
                Some(problem) => eprintln!("warning: {problem}"),
                None if devs.is_empty() => {
                    println!("No devices found ({}).", device::no_device_hint());
                }
                None => {}
            }
            for d in devs {
                println!("[{}] {} {}  {}", d.mode, d.kind(), d.product, d.name);
                if let (Some(v), Some(b)) = (&d.version, &d.build) {
                    println!("    OS:   {v} ({b})");
                }
                if !d.udid.is_empty() {
                    println!("    UDID: {}", d.udid);
                }
                if !d.ecid.is_empty() {
                    println!("    ECID: {}", d.ecid);
                }
                if d.is_locked() {
                    println!("    Unlock the device and confirm \"Trust this computer\".");
                }
            }
        }
        Cmd::Firmwares { product, all } => {
            let product = product_or_device(product, sel)?;
            let info = firmware::fetch_device_info(&product)?;
            println!(
                "Firmwares for {} ({product}){}:",
                info.name,
                if all { "" } else { " - signed only" }
            );
            for f in info.firmwares.iter().filter(|f| all || f.signed) {
                println!(
                    "  {}  {:<10} {:<10} {:>10}  {}",
                    if f.signed { "SIGNED  " } else { "unsigned" },
                    f.version,
                    f.buildid,
                    indicatif::HumanBytes(f.filesize).to_string(),
                    f.release_day(),
                );
            }
        }
        Cmd::Download { product, version } => {
            let product = product_or_device(product, sel)?;
            let fw = firmware::resolve_firmware(&product, version.as_deref())?;
            println!("{}", download_firmware(&fw)?.display());
        }
        Cmd::Flash {
            version,
            ipsw,
            update,
            yes,
            debug,
        } => {
            check_tools()?;
            let dev = pick_device(sel)?;
            let chosen = version.is_some() || ipsw.is_some();
            let (label, source) = match ipsw {
                Some(p) if !p.is_file() => bail!("IPSW not found: {}", p.display()),
                Some(p) => (file_name(&p), Source::File(p)),
                None => {
                    let fw = firmware::resolve_firmware(&product_of(&dev)?, version.as_deref())?;
                    let label = format!("{} ({})", fw.version, fw.buildid);
                    (label, Source::Firmware(fw))
                }
            };
            println!("Device : {} {} [{}]", dev.label(), dev.product, dev.mode);
            println!("Target : {label}");
            println!(
                "Action : {}",
                if update {
                    "UPDATE (keeps data)"
                } else {
                    "RESTORE (ERASES ALL DATA)"
                }
            );
            if !update {
                println!(
                    "Warning: everything on the device will be deleted. Make sure you know the"
                );
                println!("         Apple ID password (Activation Lock) and have a backup.");
                if dev.mode == Mode::Normal && media::find_my_enabled(&dev).0 == Some(true) {
                    println!(
                        "Warning: \"Find My\" is on. The device can only be set up again with the"
                    );
                    println!("         Apple ID and password of its owner.");
                }
            } else if chosen && dev.version.is_none() {
                println!(
                    "Warning: the installed version is not known in {} mode. If it is newer",
                    dev.mode
                );
                println!("         than the chosen one, all data will be lost.");
            }
            if !yes && !confirm("Continue?")? {
                println!("Aborted.");
                return Ok(());
            }
            let order = Order {
                targets: vec![dev],
                source,
                erase: !update,
                retry: settings.auto_retry,
                debug,
            };
            let done = long(|cancel, report| restore::run(order, cancel, report))?;
            println!("\n{done}");
        }
        Cmd::Recovery => {
            check_tools()?;
            let dev = pick_device(sel)?;
            if dev.mode != Mode::Normal {
                println!("Device is already in {} mode.", dev.mode);
            } else {
                device::enter_recovery(&dev)?;
                println!("Device is entering recovery mode.");
            }
        }
        Cmd::ExitRecovery => {
            check_tools()?;
            let mut devs = device::all_devices()?;
            devs.retain(|d| d.mode != Mode::Normal);
            if devs.is_empty() && sel.is_none() {
                bail!("no device in recovery/DFU mode found");
            }
            let dev = pick(devs, sel)?;
            device::exit_recovery(&dev)?;
            println!("Reboot to normal mode requested: {}", dev.label());
        }
        Cmd::Update { check } => {
            println!("Current version: {}", updater::CURRENT_VERSION);
            let Some(update) = updater::check()? else {
                println!("Obsidia is up to date.");
                return Ok(());
            };
            println!(
                "New version available: {} ({})",
                update.version, update.page
            );
            if check {
                return Ok(());
            }
            if !confirm("Download and install it now?")? {
                return Ok(());
            }
            let path = long(|cancel, report| {
                updater::download(&update, cancel, |done, total| {
                    let percent = done as f32 * 100.0 / total.max(1) as f32;
                    report.progress("Downloading", Some(percent.min(100.0)));
                })
            })?;
            match updater::install(&path)? {
                Installed::Close => println!("Installer started: {}", path.display()),
                Installed::Done => println!("Obsidia {} is installed.", update.version),
            }
        }
        Cmd::Backup { dir } => {
            check_tools()?;
            let dev = pick_device(sel)?;
            if dev.mode != Mode::Normal {
                bail!("a backup requires the device to be booted into iOS/iPadOS");
            }
            let dir = dir
                .or(settings.backup_dir)
                .unwrap_or_else(device::default_backup_dir);
            long(|cancel, report| backup::create(&dev, &dir, cancel, report))?;
            println!("Backup stored in {}", dir.display());
        }
    }
    Ok(())
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(serial: &str, ecid: &str) -> Device {
        Device {
            mode: Mode::Recovery,
            udid: String::new(),
            ecid: ecid.into(),
            product: "iPhone15,2".into(),
            name: "iPhone 14 Pro".into(),
            version: None,
            build: None,
            serial: Some(serial.into()),
            battery: None,
            capacity: None,
            trusted: Some(true),
        }
    }

    #[test]
    fn never_guesses_which_device_is_meant() {
        let two = || vec![device("AAA", "0x1a"), device("BBB", "0x2b")];
        let error = pick(two(), None).unwrap_err().to_string();
        assert!(error.contains("AAA") && error.contains("BBB"), "{error}");
        assert_eq!(pick(two(), Some("43")).unwrap().ecid, "0x2b");
        assert_eq!(pick(two(), Some("bbb")).unwrap().ecid, "0x2b");
        assert!(pick(two(), Some("CCC")).is_err());
        assert!(pick(vec![], None).is_err());
        assert_eq!(
            pick(vec![device("AAA", "0x1a")], None).unwrap().ecid,
            "0x1a"
        );
        // the only one, but not the one that was asked for
        assert!(pick(vec![device("AAA", "0x1a")], Some("0x2b")).is_err());
    }
}
