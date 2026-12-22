//! Desktop GUI built with egui.

mod device_pages;
mod devices;
mod flash;
mod jobs;
#[cfg(test)]
mod tests;

use crate::device::{self, Device, Mode};
use crate::diagnostics::{self, Report};
use crate::drivers;
use crate::firmware::{self, CatalogEntry, DeviceInfo, Firmware, Progress};
use crate::guides::Family;
use crate::i18n::{tr, trf};
use crate::icons;
use crate::ipsw::IpswInfo;
use crate::journal::Journal;
use crate::media;
use crate::restore;
use crate::settings::Settings;
use crate::theme::{self, Surface, ACCENT, DANGER, GREEN, ORANGE, RED};
use crate::updater::{self, Installed, Update};
use crate::{clock, crash, job, system};
use device_pages::DevicePage;
use devices::{Change, Devices, Found};
use eframe::egui::{self, Color32, RichText, Stroke};
use egui_extras::{Column, TableBuilder};
use flash::{FlashRequest, FlashView, Selection};
use indicatif::HumanBytes;
use jobs::{answered, dialog, Closing, Ended, Job, JobKind, Leaving};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

const SCAN_INTERVAL: Duration = Duration::from_millis(1500);
/// A device needs a moment until the system has set it up. Only after this
/// time something is wrong.
const SETUP_TIME: Duration = Duration::from_secs(12);
/// Apple signs and withdraws versions at any time, so the lists are loaded
/// again after a while.
const LIST_AGE: Duration = Duration::from_secs(6 * 60 * 60);
const LIST_RETRY: Duration = Duration::from_secs(30);
/// When to try an automatic download again that has failed.
const PREFETCH_RETRY: Duration = Duration::from_secs(15 * 60);
const LOG_LIMIT: usize = 5000;
/// How long the status bar shows that something has worked.
const NOTICE_TIME: Duration = Duration::from_secs(60);
const MIRRANET_URL: &str = "https://mirranet.de";
const GITHUB_URL: &str = "https://github.com/LinzN/obsidia";
const ICON_PNG: &[u8] = include_bytes!("../assets/icon-256.png");
/// Small copy for the header; scaling the large one down that far looks jagged.
const SMALL_ICON_PNG: &[u8] = include_bytes!("../assets/icon-64.png");

pub fn run() -> anyhow::Result<()> {
    crash::install();
    // for everything that can go wrong before the settings are read
    crate::i18n::set_language("");
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Obsidia")
        .with_inner_size([1280.0, 800.0])
        .with_min_inner_size([1040.0, 640.0])
        .with_drag_and_drop(true);
    if let Ok(icon) = eframe::icon_data::from_png_bytes(ICON_PNG) {
        viewport = viewport.with_icon(Arc::new(icon));
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "Obsidia",
        options,
        Box::new(|cc| Ok(Box::new(App::new(&cc.egui_ctx)))),
    )
    .map_err(|e| anyhow::anyhow!("failed to start GUI: {e}"))
}

fn load_logo(ctx: &egui::Context, name: &str, png: &[u8]) -> Option<egui::TextureHandle> {
    let icon = eframe::icon_data::from_png_bytes(png).ok()?;
    let image = egui::ColorImage::from_rgba_unmultiplied(
        [icon.width as usize, icon.height as usize],
        &icon.rgba,
    );
    Some(ctx.load_texture(name, image, egui::TextureOptions::LINEAR))
}

enum Msg {
    /// Devices in normal mode, and why others don't show up.
    Normal(Found, Option<String>),
    Recovery(Found),
    Catalog(Result<Vec<CatalogEntry>, String>),
    Firmwares(String, Result<DeviceInfo, String>),
    DlProgress(String, Progress),
    DlDone(String, Ended, Option<PathBuf>),
    Log(String),
    Job(job::Event),
    JobDone(Ended),
    UpdateChecked(Result<Option<Update>, String>, bool),
    UpdateProgress(u64, u64),
    UpdateDownloaded(Result<PathBuf, String>),
    UpdateInstalled(Update, Result<Installed, String>),
    DriverStatus(drivers::Status),
    LocalFirmware(Vec<firmware::LocalFirmware>),
    LocalFirmwareChanged,
    /// What is in a firmware file.
    Described(PathBuf, Result<IpswInfo, String>),
    AppleService(Option<device::ServiceState>),
    Diagnostics(String, Result<Report, String>),
    FindMy(String, Answer),
    /// The backups in a folder.
    Backups(PathBuf, Vec<crate::backup::BackupInfo>),
    Encryption(String, Answer),
    Apps(String, Result<Vec<crate::apps::App>, String>),
    Notice(String, bool),
}

/// Answer of a device to a yes-or-no question.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Answer {
    Asking,
    Yes,
    No,
    Unknown,
}

impl From<Option<bool>> for Answer {
    fn from(answer: Option<bool>) -> Self {
        match answer {
            Some(true) => Answer::Yes,
            Some(false) => Answer::No,
            None => Answer::Unknown,
        }
    }
}

/// Message in the status bar.
struct Notice {
    text: String,
    error: bool,
    since: Instant,
}

/// Sender that also wakes up the UI.
#[derive(Clone)]
struct Out {
    tx: Sender<Msg>,
    ctx: egui::Context,
}

impl Out {
    fn send(&self, msg: Msg) {
        let _ = self.tx.send(msg);
        self.ctx.request_repaint();
    }
}

enum Load<T> {
    Loading,
    Ready(T),
    Failed(String),
}

/// Firmware of one model. It is loaded again from time to time, the old list
/// stays visible meanwhile.
struct FirmwareList {
    state: Load<DeviceInfo>,
    loading: bool,
    /// When to load it again.
    due: Instant,
}

/// One way of looking for devices, repeated all the time.
#[derive(Default)]
struct Scan {
    running: bool,
    last: Option<Instant>,
}

impl Scan {
    /// Whether to start the next one now.
    fn starts(&mut self, interval: Duration) -> bool {
        if self.running || self.last.is_some_and(|t| t.elapsed() < interval) {
            return false;
        }
        self.running = true;
        true
    }

    fn ended(&mut self) {
        self.running = false;
        self.last = Some(Instant::now());
    }
}

struct Download {
    /// e.g. "iPhone 14 Pro - 27.2.1 (24B156)"
    label: String,
    progress: Progress,
    cancel: Arc<AtomicBool>,
    /// Bytes per second, smoothed.
    speed: f64,
    sample: (Instant, u64),
}

/// A download that ended, shown in the downloads window.
struct FinishedDownload {
    label: String,
    result: Ended,
    file: Option<PathBuf>,
}

enum UpdateState {
    Checking,
    UpToDate,
    Available(Update),
    Downloading {
        update: Update,
        done: u64,
        total: u64,
        cancel: Arc<AtomicBool>,
    },
    /// Downloaded, but something is running that must not be interrupted.
    Ready(Update, PathBuf),
    Installing(Update),
    /// Installed; used from the next start on.
    Installed(Update),
    Failed(Option<Update>, String),
}

/// Battery and hardware details of one device.
struct DiagState {
    report: Option<Result<Report, String>>,
    loading: bool,
    fetched: Instant,
}

/// Window for installing the classic Apple drivers (Windows).
struct DriverPanel {
    status: Option<drivers::Status>,
    remove_store: bool,
}

struct DfuAssistant {
    family: Family,
    state: DfuState,
    /// The other devices, as they were at the beginning.
    before: Vec<Device>,
}

enum DfuState {
    Ready,
    Countdown(Instant),
    Running {
        phase: usize,
        since: Instant,
    },
    /// All steps done, waiting a moment for the device to show up.
    Waiting(Instant),
    Success,
    Failed(String),
}

impl DfuAssistant {
    fn active(&self) -> bool {
        matches!(
            self.state,
            DfuState::Countdown(_) | DfuState::Running { .. } | DfuState::Waiting(_)
        )
    }
}

const DFU_COUNTDOWN: f32 = 3.0;
const DFU_GRACE: f32 = 5.0;

#[derive(PartialEq, Clone, Copy)]
enum LocalStatus {
    Signed,
    Expired,
    Checking,
    Unknown,
    Damaged,
}

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Device,
    Flash,
    Toolbox,
}

#[derive(PartialEq, Clone, Copy)]
enum FlashPage {
    SmartFlash,
    FirmwareDownload,
    LocalFirmware,
    Guide,
}

struct App {
    logo: Option<egui::TextureHandle>,
    small_logo: Option<egui::TextureHandle>,
    out: Out,
    rx: Receiver<Msg>,

    tab: Tab,
    page: FlashPage,

    missing_tools: Vec<&'static str>,
    devices: Devices,
    normal_scan: Scan,
    recovery_scan: Scan,
    /// Why a connected device does not show up, and since when.
    problem: Option<(String, Instant)>,

    catalog: Option<Load<Vec<CatalogEntry>>>,
    browse: Option<CatalogEntry>,
    search: String,
    firmwares: HashMap<String, FirmwareList>,
    show_unsigned: bool,
    downloads: HashMap<String, Download>,
    finished_downloads: Vec<FinishedDownload>,
    show_downloads: bool,
    /// Automatic downloads that were started, and when to try again if one has
    /// failed. The user may have cancelled the others.
    prefetched: HashMap<String, Option<Instant>>,
    local_files: Vec<firmware::LocalFirmware>,
    local_scan: Scan,
    /// The folder has changed while it was being read.
    local_again: bool,
    clean_pending: bool,
    /// Files that were deleted automatically. Each is only tried once, it may
    /// be in use or belong to somebody else.
    cleaned: HashSet<PathBuf>,
    confirm_delete_firmware: Option<firmware::LocalFirmware>,

    selection: Option<Selection>,
    /// What is in the selected files; `None` while they are being read.
    described: HashMap<PathBuf, Option<Result<IpswInfo, String>>>,
    erase: bool,

    job: Option<Job>,
    leaving: Option<Leaving>,
    closing: Closing,
    /// The operation that failed last, and why.
    failure: Option<(String, String)>,
    flash_view: Option<FlashView>,
    log: Vec<String>,
    journal: Journal,
    show_log: bool,
    pending_flash: Option<FlashRequest>,
    notice: Option<Notice>,

    update: Option<UpdateState>,
    update_dismissed: bool,
    show_release_notes: bool,

    settings: Settings,
    show_settings: bool,
    show_about: bool,
    guide_family: Option<Family>,
    dfu: Option<DfuAssistant>,
    drivers: Option<DriverPanel>,
    /// Windows: state of the Apple Mobile Device Service.
    apple_service: Option<device::ServiceState>,
    diag: HashMap<String, DiagState>,
    /// Whether "Find My" is on, per device key.
    find_my: HashMap<String, Answer>,
    device_page: DevicePage,
    backups: Option<Vec<crate::backup::BackupInfo>>,
    backups_loading: bool,
    backup_restore: Option<device_pages::RestoreDialog>,
    confirm_delete_backup: Option<crate::backup::BackupInfo>,
    encryption: HashMap<String, Answer>,
    enc_dialog: Option<device_pages::EncryptionDialog>,
    apps: HashMap<String, device_pages::AppsState>,
    apps_filter: String,
    confirm_uninstall: Option<(Device, crate::apps::App)>,
    console: Option<device_pages::Console>,
}

impl App {
    /// The window with everything that runs in the background.
    fn new(ctx: &egui::Context) -> Self {
        theme::apply(ctx);
        let (settings, problem) = Settings::load();
        crate::i18n::set_language(&settings.language);
        firmware::set_firmware_dir(settings.firmware_dir.clone());
        let mut app = Self::create(ctx, settings, Journal::open());
        app.log(format!("Obsidia {} started", updater::CURRENT_VERSION));
        if let Some(problem) = problem {
            app.log(problem.as_str());
            app.warn(problem);
        }
        if updater::auto_check_enabled() && app.settings.check_updates {
            app.check_for_updates(false);
        }
        app.refresh_local_files();
        app.check_apple_service();
        app.spawn(|out| {
            let moved = answered(|| Ok(firmware::migrate_user_firmware())).unwrap_or(0);
            if moved > 0 {
                out.send(Msg::Log(format!(
                    "Moved {moved} firmware file(s) to {}",
                    firmware::default_firmware_dir().display()
                )));
                out.send(Msg::LocalFirmwareChanged);
            }
            for part in answered(|| Ok(firmware::remove_abandoned_downloads())).unwrap_or_default()
            {
                out.send(Msg::Log(format!(
                    "Deleted an unfinished download from more than a month ago: {}",
                    part.display()
                )));
            }
        });
        // a damaged installation should not be noticed only when flashing
        app.spawn(|out| {
            for problem in answered(|| Ok(device::unusable_tools())).unwrap_or_default() {
                out.send(Msg::Notice(problem, true));
            }
        });
        app
    }

    /// Only the window.
    fn create(ctx: &egui::Context, settings: Settings, journal: Journal) -> Self {
        let (tx, rx) = channel();
        Self {
            logo: load_logo(ctx, "obsidia-logo", ICON_PNG),
            small_logo: load_logo(ctx, "obsidia-logo-small", SMALL_ICON_PNG),
            out: Out {
                tx,
                ctx: ctx.clone(),
            },
            rx,
            tab: Tab::Flash,
            page: FlashPage::SmartFlash,
            missing_tools: device::missing_tools(),
            devices: Devices::default(),
            normal_scan: Scan::default(),
            recovery_scan: Scan::default(),
            problem: None,
            catalog: None,
            browse: None,
            search: String::new(),
            firmwares: HashMap::new(),
            show_unsigned: false,
            downloads: HashMap::new(),
            finished_downloads: Vec::new(),
            show_downloads: false,
            prefetched: HashMap::new(),
            local_files: Vec::new(),
            local_scan: Scan::default(),
            local_again: false,
            clean_pending: false,
            cleaned: HashSet::new(),
            confirm_delete_firmware: None,
            selection: None,
            described: HashMap::new(),
            erase: false,
            job: None,
            leaving: None,
            closing: Closing::No,
            failure: None,
            flash_view: None,
            log: Vec::new(),
            journal,
            show_log: false,
            pending_flash: None,
            notice: None,
            update: None,
            update_dismissed: false,
            show_release_notes: false,
            settings,
            show_settings: false,
            show_about: false,
            guide_family: None,
            dfu: None,
            drivers: None,
            apple_service: None,
            diag: HashMap::new(),
            find_my: HashMap::new(),
            device_page: DevicePage::Overview,
            backups: None,
            backups_loading: false,
            backup_restore: None,
            confirm_delete_backup: None,
            encryption: HashMap::new(),
            enc_dialog: None,
            apps: HashMap::new(),
            apps_filter: String::new(),
            confirm_uninstall: None,
            console: None,
        }
    }

    fn spawn(&self, f: impl FnOnce(Out) + Send + 'static) {
        let out = self.out.clone();
        std::thread::spawn(move || f(out));
    }

    fn log(&mut self, line: impl Into<String>) {
        let line = line.into();
        self.journal.write(&line);
        self.log.push(format!("{}  {line}", clock::time()));
        if self.log.len() > LOG_LIMIT {
            self.log.drain(..self.log.len() - LOG_LIMIT);
        }
    }

    fn inform(&mut self, text: impl Into<String>) {
        self.notify(text.into(), false);
    }

    fn warn(&mut self, text: impl Into<String>) {
        self.notify(text.into(), true);
    }

    fn notify(&mut self, text: String, error: bool) {
        self.notice = Some(Notice {
            text,
            error,
            since: Instant::now(),
        });
    }

    fn device(&self) -> Option<&Device> {
        self.devices.current()
    }

    fn device_product(&self) -> Option<String> {
        self.device()
            .map(|d| d.product.clone())
            .filter(|p| p != "?")
    }

    /// The firmware list of a model, if it is loaded.
    fn info(&self, product: &str) -> Option<&DeviceInfo> {
        match &self.firmwares.get(product)?.state {
            Load::Ready(info) => Some(info),
            _ => None,
        }
    }

    fn model_name(&self, product: &str) -> Option<&str> {
        self.info(product).map(|i| i.name.as_str())
    }

    /// Reads the firmware folder in the background, it can be on a network
    /// drive.
    fn refresh_local_files(&mut self) {
        if !self.local_scan.starts(Duration::ZERO) {
            self.local_again = true;
            return;
        }
        self.spawn(|out| {
            let files = answered(|| Ok(firmware::local_firmware())).unwrap_or_default();
            out.send(Msg::LocalFirmware(files));
        });
    }

    fn show_local_files(&mut self, files: Vec<firmware::LocalFirmware>) {
        self.local_scan.ended();
        self.local_files = files;
        // Look up the signing status of every downloaded firmware.
        let products: Vec<String> = self
            .local_files
            .iter()
            .filter_map(|f| f.product.clone())
            .collect();
        for p in products {
            self.ensure_firmwares(&p);
        }
        self.clean_pending = true;
        if std::mem::take(&mut self.local_again) {
            self.refresh_local_files();
        }
    }

    fn local_status(&self, file: &firmware::LocalFirmware) -> LocalStatus {
        if file.damaged {
            return LocalStatus::Damaged;
        }
        let (Some(product), Some(build)) = (&file.product, &file.buildid) else {
            return LocalStatus::Unknown;
        };
        match self.firmwares.get(product).map(|l| &l.state) {
            Some(Load::Ready(info)) => match info.firmwares.iter().find(|f| &f.buildid == build) {
                Some(fw) if fw.signed => LocalStatus::Signed,
                Some(_) => LocalStatus::Expired,
                None => LocalStatus::Unknown,
            },
            Some(Load::Loading) | None => LocalStatus::Checking,
            Some(Load::Failed(_)) => LocalStatus::Unknown,
        }
    }

    /// Downloaded firmware that Apple no longer signs, except for the file
    /// that is selected for flashing.
    fn expired(&self) -> Vec<PathBuf> {
        self.local_files
            .iter()
            .filter(|f| self.local_status(f) == LocalStatus::Expired)
            .filter(|f| self.selection != Some(Selection::Local(f.path.clone())))
            .map(|f| f.path.clone())
            .collect()
    }

    /// Deletes files in the background: they are large, and Windows can keep
    /// them locked for a while.
    fn delete_firmware(&mut self, files: Vec<PathBuf>) {
        if files.is_empty() {
            return;
        }
        self.start_job(JobKind::Fixed, tr("Delete firmware"), move |_, report| {
            let mut failed = Vec::new();
            for file in &files {
                match firmware::delete_local(file) {
                    Ok(()) => report.log(format!("Deleted {}", file.display())),
                    Err(e) => failed.push(format!("{}: {e:#}", file.display())),
                }
            }
            if !failed.is_empty() {
                anyhow::bail!(failed.join("\n"));
            }
            Ok(trf("{} firmware file(s) deleted.", &[&files.len()]))
        });
    }

    fn auto_clean(&mut self) {
        if !self.clean_pending || !self.settings.auto_clean || self.busy() {
            return;
        }
        // wait until the signing status of every file is known
        if self
            .local_files
            .iter()
            .any(|f| self.local_status(f) == LocalStatus::Checking)
        {
            return;
        }
        self.clean_pending = false;
        let mut expired = self.expired();
        expired.retain(|f| self.cleaned.insert(f.clone()));
        self.delete_firmware(expired);
    }

    fn process_messages(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            self.handle(msg);
        }
    }

    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Normal(found, problem) => {
                self.normal_scan.ended();
                self.problem = match (problem, self.problem.take()) {
                    (Some(new), Some((old, since))) if new == old => Some((old, since)),
                    (Some(new), _) => Some((new, Instant::now())),
                    (None, _) => None,
                };
                let changes = self.devices.found_normal(found);
                self.devices_changed(changes);
            }
            Msg::Recovery(found) => {
                self.recovery_scan.ended();
                let changes = self.devices.found_recovery(found);
                self.devices_changed(changes);
            }
            Msg::Catalog(res) => {
                self.catalog = Some(match res {
                    Ok(c) => Load::Ready(c),
                    Err(e) => Load::Failed(e),
                })
            }
            Msg::Firmwares(product, res) => self.show_firmwares(product, res),
            Msg::DlProgress(url, p) => {
                if let Some(d) = self.downloads.get_mut(&url) {
                    if let Progress::Downloading { done, .. } = p {
                        let (at, bytes) = d.sample;
                        let dt = at.elapsed().as_secs_f64();
                        if dt >= 1.0 {
                            // a resumed download starts above zero
                            let now = done.saturating_sub(bytes) as f64 / dt;
                            d.speed = if d.speed == 0.0 {
                                now
                            } else {
                                d.speed * 0.7 + now * 0.3
                            };
                            d.sample = (Instant::now(), done);
                        }
                    }
                    d.progress = p;
                }
            }
            Msg::DlDone(url, ended, file) => self.download_done(&url, ended, file),
            Msg::Log(line) => self.log(line),
            Msg::Notice(text, error) => {
                self.log(text.as_str());
                self.notify(text, error);
            }
            Msg::Job(event) => self.job_event(event),
            Msg::JobDone(ended) => self.job_done(ended),
            Msg::UpdateChecked(res, manual) => {
                self.update = Some(match res {
                    Ok(Some(update)) => {
                        self.log(format!("Update available: Obsidia {}", update.version));
                        self.update_dismissed = false;
                        UpdateState::Available(update)
                    }
                    Ok(None) => {
                        if manual {
                            self.inform(tr("Obsidia is up to date."));
                        }
                        UpdateState::UpToDate
                    }
                    Err(e) => {
                        self.log(format!("Update check failed: {e}"));
                        if manual {
                            self.warn(trf("Update check failed: {}", &[&e]));
                        }
                        UpdateState::Failed(None, e)
                    }
                });
            }
            Msg::LocalFirmware(files) => self.show_local_files(files),
            Msg::LocalFirmwareChanged => self.refresh_local_files(),
            Msg::Described(path, info) => {
                if let Err(e) = &info {
                    self.log(format!("{}: {e}", path.display()));
                }
                if let Ok(info) = &info {
                    for product in &info.products {
                        if self.devices.list().iter().any(|d| d.product == *product) {
                            self.ensure_firmwares(product);
                        }
                    }
                }
                self.described.insert(path, Some(info));
            }
            Msg::AppleService(state) => self.apple_service = state,
            Msg::Backups(dir, list) => {
                self.backups_loading = false;
                // another folder may have been chosen meanwhile
                self.backups = (dir == self.backup_dir()).then_some(list);
            }
            Msg::Encryption(key, state) => {
                self.encryption.insert(key, state);
            }
            Msg::Apps(key, result) => {
                let state = self.apps.entry(key).or_insert(device_pages::AppsState {
                    list: None,
                    loading: false,
                });
                state.loading = false;
                state.list = Some(result);
            }
            Msg::FindMy(key, state) => {
                self.find_my.insert(key, state);
            }
            Msg::Diagnostics(key, result) => {
                if let Some(state) = self.diag.get_mut(&key) {
                    state.loading = false;
                    state.fetched = Instant::now();
                    state.report = Some(result);
                }
            }
            Msg::DriverStatus(status) => {
                if let Some(panel) = &mut self.drivers {
                    panel.remove_store = status.store_app;
                    panel.status = Some(status);
                }
            }
            Msg::UpdateProgress(d, t) => {
                if let Some(UpdateState::Downloading { done, total, .. }) = &mut self.update {
                    *done = d;
                    *total = t;
                }
            }
            Msg::UpdateDownloaded(res) => {
                let (update, cancel) = match self.update.take() {
                    Some(UpdateState::Downloading { update, cancel, .. }) => (update, cancel),
                    other => {
                        self.update = other;
                        return;
                    }
                };
                match res {
                    Err(_) if cancel.load(Ordering::Relaxed) => {
                        self.update = Some(UpdateState::Available(update));
                    }
                    Ok(path) => {
                        self.update = Some(UpdateState::Ready(update, path));
                        self.update_dismissed = false;
                        if self.job.is_none() {
                            self.install_update();
                        }
                    }
                    Err(e) => {
                        self.log(format!("Update download failed: {e}"));
                        self.update = Some(UpdateState::Failed(Some(update), e));
                    }
                }
            }
            Msg::UpdateInstalled(update, res) => match res {
                Ok(Installed::Close) => {
                    self.log("The installer has been started");
                    self.out.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                Ok(Installed::Done) => {
                    self.log(format!("Obsidia {} is installed", update.version));
                    self.update = Some(UpdateState::Installed(update));
                }
                Err(e) => {
                    self.log(format!("Update failed: {e}"));
                    self.update = Some(UpdateState::Failed(Some(update), e));
                }
            },
        }
    }

    fn devices_changed(&mut self, changes: Vec<Change>) {
        for change in changes {
            match change {
                Change::Connected(d) => self.log(format!(
                    "Connected: {} {} [{}]",
                    d.label(),
                    d.product,
                    d.mode
                )),
                Change::Restarted(d) => {
                    self.log(format!("{} is now in {} mode", d.label(), d.mode))
                }
                Change::Disconnected(d) => {
                    self.log(format!("Disconnected: {}", d.label()));
                    // the answers may be different next time
                    self.find_my.remove(d.key());
                    self.encryption.remove(d.key());
                    self.apps.remove(d.key());
                    self.diag.remove(d.key());
                }
            }
        }
        self.prefetch();
    }

    /// Looks for devices again right away.
    fn rescan(&mut self) {
        self.normal_scan.last = None;
        self.recovery_scan.last = None;
    }

    fn maybe_scan(&mut self) {
        // Never poll the device while a job (restore / backup) is running.
        if self.busy() || !self.missing_tools.is_empty() {
            return;
        }
        // poll every second while the DFU assistant is waiting for the device
        let interval = if self.dfu.as_ref().is_some_and(|d| d.active()) {
            Duration::from_secs(1)
        } else {
            SCAN_INTERVAL
        };
        // Both ways on their own: looking for a device in recovery mode takes
        // several seconds if there is none.
        if self.normal_scan.starts(interval) {
            let known: Vec<Device> = self.devices.in_recovery().cloned().collect();
            self.spawn(move |out| {
                let found = answered(device::normal_devices);
                let problem = found.as_ref().ok().and_then(|normal| {
                    let all = [normal.as_slice(), &known].concat();
                    answered(|| Ok(device::connection_problem(&all))).unwrap_or(None)
                });
                out.send(Msg::Normal(found, problem));
            });
        }
        if self.recovery_scan.starts(interval) {
            self.spawn(|out| out.send(Msg::Recovery(answered(device::recovery_devices))));
        }
    }

    /// Why no device is shown, or a connected one is missing.
    fn device_problem(&self) -> Option<&str> {
        if self.busy() {
            return None; // nobody has looked for a while
        }
        let problem = self.problem.as_ref();
        self.devices.error().or_else(|| {
            problem
                .filter(|(_, since)| since.elapsed() > SETUP_TIME)
                .map(|(text, _)| text.as_str())
        })
    }

    /// Loads the firmware list of a model if it is missing or too old.
    fn ensure_firmwares(&mut self, product: &str) {
        let list = self
            .firmwares
            .entry(product.to_string())
            .or_insert_with(|| FirmwareList {
                state: Load::Loading,
                loading: false,
                due: Instant::now(),
            });
        if list.loading || Instant::now() < list.due {
            return;
        }
        list.loading = true;
        let product = product.to_string();
        self.spawn(move |out| {
            let res = answered(|| firmware::fetch_device_info(&product));
            out.send(Msg::Firmwares(product, res));
        });
    }

    fn show_firmwares(&mut self, product: String, res: Result<DeviceInfo, String>) {
        let age = if res.is_ok() { LIST_AGE } else { LIST_RETRY };
        let due = Instant::now() + age;
        if let Err(e) = &res {
            self.log(format!("Firmware list for {product} failed: {e}"));
        }
        let state = match (res, self.firmwares.remove(&product)) {
            (Ok(info), _) => Load::Ready(info),
            // better an old list than none
            (
                Err(_),
                Some(FirmwareList {
                    state: Load::Ready(info),
                    ..
                }),
            ) => Load::Ready(info),
            (Err(e), _) => Load::Failed(e),
        };
        self.firmwares.insert(
            product,
            FirmwareList {
                state,
                loading: false,
                due,
            },
        );
        self.clean_pending = true;
        self.prefetch();
    }

    fn ensure_catalog(&mut self) {
        if self.catalog.is_none() {
            self.catalog = Some(Load::Loading);
            self.spawn(|out| out.send(Msg::Catalog(answered(firmware::fetch_catalog))));
        }
    }

    /// Starts downloading the newest signed firmware for the connected devices
    /// if the setting is on and it is not on this computer yet.
    fn prefetch(&mut self) {
        if !self.settings.auto_download {
            return;
        }
        let devices = self.devices.list().iter();
        let products: HashSet<String> = devices
            .map(|d| d.product.clone())
            .filter(|p| p != "?")
            .collect();
        for product in products {
            self.ensure_firmwares(&product);
            let Some(info) = self.info(&product) else {
                continue;
            };
            let Some(fw) = info.firmwares.iter().find(|f| f.signed).cloned() else {
                continue;
            };
            let name = info.name.clone();
            match self.prefetched.get(&fw.url) {
                Some(None) => continue,
                Some(Some(again)) if Instant::now() < *again => continue,
                _ => {}
            }
            self.prefetched.insert(fw.url.clone(), None);
            if fw.is_cached() {
                continue;
            }
            self.log(format!(
                "Downloading {name} {} in the background (automatic download)",
                fw.version
            ));
            self.start_download(&fw);
        }
    }

    fn start_download(&mut self, fw: &Firmware) {
        if self.downloads.contains_key(&fw.url) {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let model = self.model_name(&fw.identifier).unwrap_or(&fw.identifier);
        let label = format!("{model} - {} ({})", fw.version, fw.buildid);
        self.downloads.insert(
            fw.url.clone(),
            Download {
                label,
                progress: Progress::Downloading {
                    done: 0,
                    total: fw.filesize,
                },
                cancel: cancel.clone(),
                speed: 0.0,
                sample: (Instant::now(), 0),
            },
        );
        self.log(format!("Downloading {} ...", fw.file_name()));
        let fw = fw.clone();
        self.spawn(move |out| {
            let mut last: Option<Instant> = None;
            let mut file = None;
            let ended = jobs::run(|| {
                let path = firmware::download(&fw, &cancel, |p| {
                    // Throttle UI updates to ~10 per second.
                    if last.is_none_or(|t| t.elapsed() > Duration::from_millis(100)) {
                        last = Some(Instant::now());
                        out.send(Msg::DlProgress(fw.url.clone(), p));
                    }
                })?;
                let done = path.display().to_string();
                file = Some(path);
                Ok(done)
            });
            out.send(Msg::DlDone(fw.url.clone(), ended, file));
        });
    }

    fn download_done(&mut self, url: &str, ended: Ended, file: Option<PathBuf>) {
        let label = self
            .downloads
            .remove(url)
            .map(|d| d.label)
            .unwrap_or_default();
        match &ended {
            Ended::Done(path) => self.log(format!("Download complete: {path}")),
            Ended::Stopped(_) => self.log(format!("Download stopped: {label}")),
            Ended::Failed(e) => {
                self.log(format!("Download failed: {label}: {e}"));
                self.warn(trf("Download failed: {}", &[&e]));
                if let Some(again) = self.prefetched.get_mut(url) {
                    *again = Some(Instant::now() + PREFETCH_RETRY);
                }
            }
        }
        self.finished_downloads.insert(
            0,
            FinishedDownload {
                label,
                result: ended,
                file,
            },
        );
        self.finished_downloads.truncate(5);
        self.refresh_local_files();
    }

    fn check_for_updates(&mut self, manual: bool) {
        if let Some(reason) = updater::blocked() {
            if manual {
                self.warn(reason);
            }
            return;
        }
        if !matches!(
            self.update,
            None | Some(
                UpdateState::UpToDate | UpdateState::Available(_) | UpdateState::Failed(..)
            )
        ) {
            return;
        }
        self.update = Some(UpdateState::Checking);
        self.spawn(move |out| {
            let res = answered(updater::check);
            out.send(Msg::UpdateChecked(res, manual));
        });
    }

    fn start_update(&mut self, update: Update) {
        let cancel = Arc::new(AtomicBool::new(false));
        self.log(format!("Downloading Obsidia {} ...", update.version));
        self.update = Some(UpdateState::Downloading {
            update: update.clone(),
            done: 0,
            total: update.asset.as_ref().map(|a| a.size).unwrap_or(0),
            cancel: cancel.clone(),
        });
        self.spawn(move |out| {
            let mut last: Option<Instant> = None;
            let res = answered(|| {
                updater::download(&update, &cancel, |done, total| {
                    if last.is_none_or(|t| t.elapsed() > Duration::from_millis(100)) {
                        last = Some(Instant::now());
                        out.send(Msg::UpdateProgress(done, total));
                    }
                })
            });
            out.send(Msg::UpdateDownloaded(res));
        });
    }

    /// Installs the downloaded update. It ends Obsidia on some systems, so
    /// nothing may be running, and nothing can be started any more.
    fn install_update(&mut self) {
        if self.job.is_some() {
            return;
        }
        match self.update.take() {
            Some(UpdateState::Ready(update, path)) => {
                self.log(format!("Installing {}", path.display()));
                self.update = Some(UpdateState::Installing(update.clone()));
                self.spawn(move |out| {
                    let res = answered(|| updater::install(&path));
                    out.send(Msg::UpdateInstalled(update, res));
                });
            }
            other => self.update = other,
        }
    }

    /// Windows: shown while Apple's device service is missing or stopped.
    fn service_bar(&mut self, ui: &mut egui::Ui) {
        let missing = self.apple_service == Some(device::ServiceState::Missing);
        let mut open_drivers = false;
        let mut recheck = false;
        egui::Frame::new()
            .fill(ORANGE.gamma_multiply(0.14))
            .stroke(Stroke::new(1.0, ORANGE.gamma_multiply(0.6)))
            .corner_radius(theme::RADIUS)
            .inner_margin(egui::Margin::symmetric(14, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new("\u{e4e0}").color(ORANGE).size(16.0));
                    ui.label(
                        RichText::new(if missing {
                            tr("Apple Mobile Device Support is not installed - Obsidia cannot see devices without it.")
                        } else {
                            tr("The Apple Mobile Device Service is not running - Obsidia cannot see devices.")
                        })
                        .strong(),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button(tr("Check again")).clicked() {
                            recheck = true;
                        }
                        if missing {
                            if ui
                                .add(theme::accent_button(tr("Get Apple drivers"), ACCENT, !self.busy()))
                                .clicked()
                            {
                                open_drivers = true;
                            }
                        } else {
                            ui.label(RichText::new(tr("Start it in services.msc or restart the computer.")).weak());
                        }
                    });
                });
            });
        if open_drivers {
            self.open_drivers();
        }
        if recheck {
            self.check_apple_service();
            self.rescan();
        }
    }

    /// Fluent-style info bar shown below the header when an update is available.
    fn update_bar(&mut self, ui: &mut egui::Ui) {
        let mut action: Option<&str> = None;
        let busy = self.busy();
        let frame = egui::Frame::new()
            .fill(ACCENT.gamma_multiply(0.12))
            .stroke(Stroke::new(1.0, ACCENT.gamma_multiply(0.35)))
            .corner_radius(theme::RADIUS)
            .inner_margin(egui::Margin::symmetric(14, 8));
        frame.show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| match &self.update {
                Some(UpdateState::Available(update)) => {
                    ui.label(RichText::new("\u{e2ce}").color(ACCENT).size(16.0));
                    ui.label(RichText::new(tr("Update available")).strong());
                    ui.label(trf(
                        "Obsidia {} is available (you have {}).",
                        &[&update.version, &updater::CURRENT_VERSION],
                    ));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .button("\u{e4f6}")
                            .on_hover_text(tr("Dismiss"))
                            .clicked()
                        {
                            action = Some("dismiss");
                        }
                        let can_install = update.asset.is_some() && !busy && updater::can_install();
                        let resp = ui.add_enabled(
                            can_install,
                            theme::accent_button(tr("Install update"), ACCENT, can_install),
                        );
                        let resp = if !updater::can_install() {
                            resp.on_disabled_hover_text(
                                tr("Installing updates needs administrator rights - ask your IT administrator"),
                            )
                        } else if busy {
                            resp.on_disabled_hover_text(
                                tr("Wait until the current operation has finished"),
                            )
                        } else {
                            resp.on_disabled_hover_text(
                                tr("No installer for this platform in the release"),
                            )
                        };
                        if resp.clicked() {
                            action = Some("install");
                        }
                        if ui.button(tr("Release notes")).clicked() {
                            action = Some("notes");
                        }
                    });
                }
                Some(UpdateState::Downloading {
                    update,
                    done,
                    total,
                    ..
                }) => {
                    ui.spinner();
                    ui.label(trf("Downloading Obsidia {} ...", &[&update.version]));
                    let frac = if *total > 0 {
                        *done as f32 / *total as f32
                    } else {
                        0.0
                    };
                    ui.add(
                        egui::ProgressBar::new(frac)
                            .desired_width(240.0)
                            .fill(ACCENT),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button(tr("Cancel")).clicked() {
                            action = Some("cancel");
                        }
                    });
                }
                Some(UpdateState::Ready(update, _)) => {
                    ui.label(RichText::new("\u{e182}").color(GREEN).size(16.0));
                    ui.label(trf(
                        "Obsidia {} is ready to be installed.",
                        &[&update.version],
                    ));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let button = theme::accent_button(tr("Install update"), ACCENT, !busy);
                        if ui
                            .add_enabled(!busy, button)
                            .on_disabled_hover_text(tr(
                                "Wait until the current operation has finished",
                            ))
                            .clicked()
                        {
                            action = Some("install now");
                        }
                    });
                }
                Some(UpdateState::Installing(update)) => {
                    ui.spinner();
                    ui.label(trf("Installing Obsidia {} ...", &[&update.version]));
                }
                Some(UpdateState::Installed(update)) => {
                    ui.label(RichText::new("\u{e182}").color(GREEN).size(16.0));
                    ui.label(trf(
                        "Obsidia {} is installed. Close Obsidia and start it again to use it.",
                        &[&update.version],
                    ));
                }
                Some(UpdateState::Failed(_, e)) => {
                    ui.label(RichText::new("\u{e4e0}").color(ORANGE));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .button("\u{e4f6}")
                            .on_hover_text(tr("Dismiss"))
                            .clicked()
                        {
                            action = Some("dismiss");
                        }
                        if ui.button(tr("Open release page")).clicked() {
                            action = Some("page");
                        }
                        if ui.button(tr("Try again")).clicked() {
                            action = Some("retry");
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            let text = RichText::new(trf("Update failed: {}", &[e])).color(RED);
                            ui.add(egui::Label::new(text).truncate()).on_hover_text(e);
                        });
                    });
                }
                _ => {}
            });
        });

        match action {
            Some("install") => {
                if let Some(UpdateState::Available(update)) = &self.update {
                    let update = update.clone();
                    self.start_update(update);
                }
            }
            Some("install now") => self.install_update(),
            Some("retry") => {
                if let Some(UpdateState::Failed(Some(update), _)) = &self.update {
                    let update = update.clone();
                    self.start_update(update);
                }
            }
            Some("cancel") => {
                if let Some(UpdateState::Downloading { cancel, .. }) = &self.update {
                    cancel.store(true, Ordering::Relaxed);
                }
            }
            Some("notes") => self.show_release_notes = true,
            Some("page") => {
                let url = match &self.update {
                    Some(UpdateState::Failed(Some(u), _)) => u.page.clone(),
                    _ => format!("{GITHUB_URL}/releases"),
                };
                ui.ctx().open_url(egui::OpenUrl::new_tab(url));
            }
            Some("dismiss") => self.update_dismissed = true,
            _ => {}
        }
    }

    fn show_update_bar(&self) -> bool {
        !self.update_dismissed
            && matches!(
                self.update,
                Some(
                    UpdateState::Available(_)
                        | UpdateState::Downloading { .. }
                        | UpdateState::Ready(..)
                        | UpdateState::Installing(_)
                        | UpdateState::Installed(_)
                        | UpdateState::Failed(Some(_), _)
                )
            )
    }

    fn release_notes_window(&mut self, ctx: &egui::Context) {
        let Some(UpdateState::Available(update)) = &self.update else {
            self.show_release_notes = false;
            return;
        };
        let mut open = self.show_release_notes;
        let (title, notes, page) = (
            trf("What's new in Obsidia {}", &[&update.version]),
            update.notes.clone(),
            update.page.clone(),
        );
        egui::Window::new(title)
            .open(&mut open)
            .default_size([560.0, 380.0])
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(ctx.content_rect().center())
            .collapsible(false)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .max_height(300.0)
                    .show(ui, |ui| {
                        if notes.trim().is_empty() {
                            ui.label(RichText::new(tr("No release notes.")).weak());
                        } else {
                            ui.label(&notes);
                        }
                    });
                ui.add_space(8.0);
                if ui.button(tr("Open release page")).clicked() {
                    ui.ctx().open_url(egui::OpenUrl::new_tab(page.clone()));
                }
            });
        self.show_release_notes = open;
    }

    fn backup_dir(&self) -> PathBuf {
        let custom = self.settings.backup_dir.clone();
        custom.unwrap_or_else(device::default_backup_dir)
    }

    /// Opens a folder of Obsidia; says why if that is not possible.
    fn open_folder(&mut self, dir: &Path) {
        if let Err(e) = std::fs::create_dir_all(dir) {
            let e = crate::download::write_error(e, &dir.join("file"));
            self.warn(format!("{e:#}"));
        } else if !system::open(dir) {
            let text = trf("The folder can't be opened: {}", &[&dir.display()]);
            self.warn(text);
        }
    }

    fn open_firmware_folder(&mut self) {
        match firmware::firmware_dir() {
            Ok(dir) => self.open_folder(&dir),
            Err(e) => self.warn(format!("{e:#}")),
        }
    }

    fn save_settings(&mut self) {
        if let Err(e) = self.settings.save() {
            let text = trf("The settings could not be saved: {}", &[&format!("{e:#}")]);
            self.log(text.as_str());
            self.warn(text);
        }
    }

    fn start_backup(&mut self, dev: Device) {
        let dir = self.backup_dir();
        self.start_job(JobKind::Harmless, tr("Backup"), move |cancel, report| {
            report.status(trf("Backing up {} ...", &[&dev.label()]));
            crate::backup::create(&dev, &dir, cancel, report)?;
            Ok(trf("Backup stored in {}", &[&dir.display()]))
        });
    }

    fn start_enter_recovery(&mut self, dev: Device) {
        self.start_job(JobKind::Fixed, tr("Enter recovery"), move |_, _| {
            device::enter_recovery(&dev)?;
            Ok(tr("Device is entering recovery mode.").into())
        });
    }

    fn start_exit_recovery(&mut self, dev: Device) {
        self.start_job(JobKind::Fixed, tr("Exit recovery"), move |_, _| {
            device::exit_recovery(&dev)?;
            Ok(tr("Reboot to normal mode requested.").into())
        });
    }

    fn header(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if let Some(logo) = &self.small_logo {
                ui.add(egui::Image::new(logo).fit_to_exact_size(egui::vec2(32.0, 32.0)));
            }
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.label(theme::title("Obsidia", 20.0));
                link(ui, tr("by MirraNET"), MIRRANET_URL);
            });
            ui.add_space(28.0);

            for (tab, label) in [
                (Tab::Device, tr("Device")),
                (Tab::Flash, tr("Flash")),
                (Tab::Toolbox, tr("Toolbox")),
            ] {
                if tab_button(ui, label, self.tab == tab).clicked() {
                    self.tab = tab;
                }
                ui.add_space(4.0);
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if header_button(ui, icons::INFO, tr("About Obsidia")).clicked() {
                    self.show_about = !self.show_about;
                }
                if header_button(ui, icons::GEAR, tr("Settings")).clicked() {
                    self.show_settings = !self.show_settings;
                }
                if header_button(ui, "\u{e2f2}", tr("Log")).clicked() {
                    self.show_log = !self.show_log;
                }
                let active = self.downloads.len();
                // overall progress of all running downloads
                let (done, total) =
                    self.downloads
                        .values()
                        .fold((0u64, 0u64), |(d, t), dl| match dl.progress {
                            Progress::Downloading { done, total }
                            | Progress::Reconnecting { done, total } => (d + done, t + total),
                            Progress::Verifying { .. } => (d, t),
                        });
                let dl = if active > 0 && total > 0 {
                    format!("\u{e20c} {:.0} %", done as f64 / total as f64 * 100.0)
                } else if active > 0 {
                    format!("\u{e20c} {active}")
                } else {
                    "\u{e20c}".to_string()
                };
                let resp = ui
                    .add(
                        egui::Button::new(RichText::new(dl).size(if active > 0 {
                            13.0
                        } else {
                            16.0
                        }))
                        .selected(self.show_downloads)
                        .frame_when_inactive(active > 0)
                        .min_size(egui::vec2(34.0, 32.0)),
                    )
                    .on_hover_text(if active > 0 {
                        trf("{} download(s) running - show progress", &[&active])
                    } else {
                        tr("Downloads").to_string()
                    });
                if resp.clicked() {
                    self.show_downloads = !self.show_downloads;
                }
                if active > 0 {
                    ui.ctx().request_repaint_after(Duration::from_millis(500));
                }
            });
        });
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if self.missing_tools.is_empty() {
                ui.label(RichText::new(tr("● Tools ready")).color(GREEN).small());
            } else {
                ui.label(RichText::new(tr("● Tools missing")).color(ORANGE).small());
            }
            ui.separator();
            let n = self.devices.list().len();
            ui.label(
                RichText::new(match n {
                    0 => tr("No device").to_string(),
                    1 => tr("1 device connected").to_string(),
                    n => trf("{} devices connected", &[&n]),
                })
                .small(),
            );
            ui.separator();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button(tr("View log")).clicked() {
                    self.show_log = !self.show_log;
                }
                self.cancel_button(ui);
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    self.current_state(ui)
                });
            });
        });
    }

    /// What is running, or how the last operation ended. Long texts are cut
    /// off and shown completely below the mouse.
    fn current_state(&mut self, ui: &mut egui::Ui) {
        let line = |ui: &mut egui::Ui, text: &str, color: Color32| {
            let label = egui::Label::new(RichText::new(text).small().color(color));
            ui.add(label.truncate()).on_hover_text(text);
        };
        if let Some(job) = &self.job {
            let time = format_duration(job.started.elapsed().as_secs());
            let text = format!("{} · {time} · {}", job.title, job.status);
            line(ui, &text, if job.action { ORANGE } else { theme::TEXT });
            return;
        }
        // what happened a while ago is less important than a problem now
        let recent = |n: &&Notice| n.since.elapsed() < NOTICE_TIME;
        if let Some(notice) = self.notice.as_ref().filter(recent) {
            line(ui, &notice.text, if notice.error { RED } else { GREEN });
        } else if let Some(problem) = self.device_problem() {
            line(ui, problem, ORANGE);
        } else if let Some(notice) = self.notice.as_ref().filter(|n| n.error) {
            line(ui, &notice.text, RED);
        }
    }

    /// Version and update state shown under the project card.
    fn version_status(&mut self, ui: &mut egui::Ui) {
        // there is little space, the rest is in the tooltip
        let (text, color, hint) = match (&self.update, updater::blocked()) {
            (_, Some(reason)) => {
                let text = if updater::store_managed() {
                    "Microsoft Store"
                } else {
                    tr("Updates managed by IT")
                };
                (text.into(), theme::TEXT_WEAK, reason.to_string())
            }
            (Some(UpdateState::Checking), _) => {
                let hint = tr("Checking for updates ...").into();
                (tr("Checking ...").into(), theme::TEXT_WEAK, hint)
            }
            (Some(UpdateState::UpToDate), _) => {
                let hint = tr("Obsidia is up to date.").into();
                (format!("\u{e182} {}", tr("Up to date")), GREEN, hint)
            }
            (Some(UpdateState::Installing(u)), _) => {
                let hint = trf("Installing Obsidia {} ...", &[&u.version]);
                (tr("Installing ...").into(), theme::TEXT_WEAK, hint)
            }
            (Some(UpdateState::Installed(u)), _) => {
                let hint = trf(
                    "Obsidia {} is installed. Close Obsidia and start it again to use it.",
                    &[&u.version],
                );
                (tr("Restart needed").into(), GREEN, hint)
            }
            (
                Some(
                    UpdateState::Available(u)
                    | UpdateState::Ready(u, _)
                    | UpdateState::Downloading { update: u, .. },
                ),
                _,
            ) => {
                let hint = tr("Show update").into();
                (trf("{} available", &[&u.version]), ACCENT, hint)
            }
            (Some(UpdateState::Failed(Some(_), e)), _) => {
                (tr("Update failed").into(), ORANGE, e.clone())
            }
            (Some(UpdateState::Failed(None, e)), _) => {
                let hint = format!("{e}\n{}", tr("Click to try again"));
                (tr("Not checked").into(), ORANGE, hint)
            }
            (None, _) => {
                let hint = tr("Check for updates").into();
                (tr("Check now").into(), theme::TEXT_WEAK, hint)
            }
        };
        let clicked = ui
            .horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.add_space(4.0);
                ui.label(RichText::new(trf("Version {}", &[&updater::CURRENT_VERSION])).small());
                ui.label(RichText::new("·").small().weak());
                let text = RichText::new(text).small().color(color);
                let label = egui::Label::new(text).truncate();
                if updater::blocked().is_some() {
                    ui.add(label).on_hover_text(hint);
                    return false;
                }
                ui.add(label.sense(egui::Sense::click()))
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(hint)
                    .clicked()
            })
            .inner;
        if !clicked {
            return;
        }
        match &self.update {
            None | Some(UpdateState::UpToDate | UpdateState::Failed(None, _)) => {
                self.check_for_updates(true);
            }
            _ => self.update_dismissed = false,
        }
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);
        section_label(ui, tr("FLASH"));
        if nav_button(
            ui,
            tr("\u{e2de}  Smart Flash"),
            self.page == FlashPage::SmartFlash,
        )
        .clicked()
        {
            self.page = FlashPage::SmartFlash;
        }
        ui.add_space(12.0);
        section_label(ui, tr("FIRMWARE"));
        if nav_button(
            ui,
            tr("\u{e20c}  Firmware Download"),
            self.page == FlashPage::FirmwareDownload,
        )
        .clicked()
        {
            self.page = FlashPage::FirmwareDownload;
        }
        if nav_button(
            ui,
            tr("\u{e256}  Local Firmware"),
            self.page == FlashPage::LocalFirmware,
        )
        .clicked()
        {
            self.page = FlashPage::LocalFirmware;
            self.refresh_local_files();
        }
        ui.add_space(12.0);
        section_label(ui, tr("TOOLS"));
        if nav_button(
            ui,
            tr("\u{e0e6}  Recovery & DFU"),
            self.page == FlashPage::Guide,
        )
        .clicked()
        {
            self.page = FlashPage::Guide;
        }
        if nav_button(ui, tr("\u{eca0}  Toolbox"), false).clicked() {
            self.tab = Tab::Toolbox;
        }

        self.sidebar_footer(ui);
    }

    /// Project links and version, pinned to the bottom of a sidebar.
    fn sidebar_footer(&mut self, ui: &mut egui::Ui) {
        const HEIGHT: f32 = 66.0;
        ui.add_space((ui.available_height() - HEIGHT).max(0.0));
        project_card(ui);
        self.version_status(ui);
    }

    fn firmware_download_page(&mut self, ui: &mut egui::Ui) {
        page_title(
            ui,
            tr("Firmware Download"),
            tr("Download firmware for any iPhone or iPad model."),
        );
        ui.horizontal_wrapped(|ui| {
            let current = self
                .browse
                .as_ref()
                .map(|b| b.identifier.clone())
                .or_else(|| self.device_product());
            let label = match (&self.browse, &current) {
                (Some(b), _) => format!("{} ({})", b.name, b.identifier),
                (None, Some(p)) => {
                    format!(
                        "{} ({p})",
                        self.model_name(p).unwrap_or(tr("Connected device"))
                    )
                }
                (None, None) => tr("Select a model ...").to_string(),
            };
            egui::ComboBox::from_id_salt("model_select")
                .selected_text(label)
                .width(340.0)
                .height(420.0)
                .show_ui(ui, |ui| {
                    self.ensure_catalog();
                    if self.device().is_some()
                        && ui
                            .selectable_label(
                                self.browse.is_none(),
                                tr("\u{e1e0} Connected device"),
                            )
                            .clicked()
                    {
                        self.browse = None;
                    }
                    ui.add(
                        egui::TextEdit::singleline(&mut self.search)
                            .hint_text(tr("Search model, e.g. iPad Pro")),
                    );
                    ui.separator();
                    match &self.catalog {
                        Some(Load::Ready(cat)) => {
                            let q = self.search.to_lowercase();
                            let mut chosen = None;
                            for entry in cat
                                .iter()
                                .filter(|e| {
                                    q.is_empty()
                                        || e.name.to_lowercase().contains(&q)
                                        || e.identifier.to_lowercase().contains(&q)
                                })
                                .take(300)
                            {
                                let sel = self
                                    .browse
                                    .as_ref()
                                    .is_some_and(|b| b.identifier == entry.identifier);
                                if ui
                                    .selectable_label(
                                        sel,
                                        format!("{}  ({})", entry.name, entry.identifier),
                                    )
                                    .clicked()
                                {
                                    chosen = Some(entry.clone());
                                }
                            }
                            if let Some(c) = chosen {
                                self.browse = Some(c);
                            }
                        }
                        Some(Load::Failed(e)) => {
                            ui.colored_label(RED, trf("Could not load models: {}", &[e]));
                            if ui.button(tr("Retry")).clicked() {
                                self.catalog = None;
                            }
                        }
                        _ => {
                            ui.spinner();
                        }
                    }
                });
            ui.checkbox(&mut self.show_unsigned, tr("Show unsigned"));
        });
        ui.add_space(8.0);

        let product = self
            .browse
            .as_ref()
            .map(|b| b.identifier.clone())
            .or_else(|| self.device_product());
        match product {
            Some(p) => self.firmware_table(ui, &p, false),
            None => empty_state(
                ui,
                "\u{e20c}",
                tr("Choose a model"),
                tr("Select an iPhone or iPad model above."),
                None,
            ),
        }
    }

    fn open_dfu_assistant(&mut self, family: Option<Family>) {
        let family = family
            .or(self.guide_family)
            .or_else(|| self.device().and_then(|d| Family::from_product(&d.product)))
            .unwrap_or(Family::IPhoneModern);
        self.dfu = Some(DfuAssistant {
            family,
            state: DfuState::Ready,
            before: Vec::new(),
        });
    }

    /// Advance the assistant's timeline and react to the detected device mode.
    fn dfu_tick(&mut self) {
        let tools_ok = self.missing_tools.is_empty();
        let problem = self.device_problem().map(String::from);
        let Some(dfu) = &mut self.dfu else { return };
        // others that are connected as well don't matter
        let found = |mode: Mode| {
            let mut all = self.devices.list().iter().filter(|d| d.mode == mode);
            let old = |d: &Device| dfu.before.iter().any(|b| b.is(d) && b.mode == d.mode);
            all.find(|d| !old(d)).cloned()
        };
        let recovery_found = found(Mode::Recovery).is_some();
        let normal_found = found(Mode::Normal).is_some();

        if let (true, Some(device)) = (dfu.active(), found(Mode::Dfu)) {
            dfu.state = DfuState::Success;
            self.devices.select(&device);
            self.log("DFU assistant: device is in DFU mode");
            return;
        }
        let timeline = dfu.family.dfu_timeline();
        match dfu.state {
            DfuState::Countdown(since) if since.elapsed().as_secs_f32() >= DFU_COUNTDOWN => {
                dfu.state = DfuState::Running {
                    phase: 0,
                    since: Instant::now(),
                };
            }
            DfuState::Running { phase, since }
                if since.elapsed().as_secs_f32() >= timeline[phase].secs =>
            {
                dfu.state = if phase + 1 < timeline.len() {
                    DfuState::Running {
                        phase: phase + 1,
                        since: Instant::now(),
                    }
                } else {
                    DfuState::Waiting(Instant::now())
                };
            }
            DfuState::Waiting(since) if since.elapsed().as_secs_f32() >= DFU_GRACE => {
                let reason = if recovery_found {
                    tr("The device is in recovery mode instead. The button was probably held too long \
                     in the first step, or released too late. Try again and follow the timer closely.")
                } else if normal_found {
                    tr("The device restarted normally (Apple logo). Start again and keep holding the \
                     second button until the timer ends.")
                } else if let Some(problem) = &problem {
                    problem.as_str()
                } else if tools_ok {
                    tr("No device detected. If the screen is black, the device may be in DFU mode but \
                     not visible: check the cable and, on Windows, that Apple's drivers (Apple \
                     Devices app or iTunes) are installed.")
                } else {
                    tr("Device detection is not available because required tools are missing.")
                };
                dfu.state = DfuState::Failed(reason.to_string());
                self.log(format!("DFU assistant: DFU mode not detected - {reason}"));
            }
            _ => {}
        }
    }

    fn dfu_window(&mut self, ctx: &egui::Context) {
        if self.dfu.is_none() {
            return;
        }
        self.dfu_tick();
        if self.dfu.as_ref().is_some_and(|d| d.active()) {
            ctx.request_repaint_after(Duration::from_millis(100));
        }

        let detected = self.device().map(|d| d.mode.clone());
        let device_family = self.device().and_then(|d| Family::from_product(&d.product));
        let mut open = true;
        let mut action: Option<&str> = None;
        let Some(dfu) = &mut self.dfu else { return };
        let timeline = dfu.family.dfu_timeline();

        egui::Window::new(tr("DFU assistant"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(520.0)
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(ctx.content_rect().center())
            .show(ctx, |ui| {
                ui.set_width(520.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(tr("Device:")).weak());
                    if matches!(dfu.state, DfuState::Ready | DfuState::Failed(_)) {
                        egui::ComboBox::from_id_salt("dfu_family")
                            .selected_text(tr(dfu.family.label()))
                            .width(320.0)
                            .show_ui(ui, |ui| {
                                for f in Family::ALL {
                                    let label = if Some(f) == device_family {
                                        trf("{} (connected)", &[&tr(f.label())])
                                    } else {
                                        tr(f.label()).to_string()
                                    };
                                    ui.selectable_value(&mut dfu.family, f, label);
                                }
                            });
                    } else {
                        ui.label(tr(dfu.family.label()));
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(RichText::new(tr("Detected:")).weak());
                    match &detected {
                        Some(mode) => mode_badge(ui, mode),
                        None => {
                            ui.label(RichText::new(tr("no device")).weak());
                        }
                    }
                });
                ui.add_space(10.0);
                ui.separator();
                ui.add_space(10.0);

                match &dfu.state {
                    DfuState::Ready => {
                        ui.add(
                            egui::Label::new(
                                tr("Connect the device with a USB cable. After pressing Start, do exactly \
                                 what the assistant shows, when the timer tells you to."),
                            )
                            .wrap(),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(tr("The device turns off during the process - that is expected."))
                                .weak()
                                .small(),
                        );
                        ui.add_space(12.0);
                        steps_overview(ui, timeline, None);
                        ui.add_space(12.0);
                        if ui
                            .add(
                                theme::accent_button(tr("\u{e3d0}  Start"), ACCENT, true)
                                    .min_size(egui::vec2(140.0, 34.0)),
                            )
                            .clicked()
                        {
                            action = Some("start");
                        }
                    }
                    DfuState::Countdown(since) => {
                        let left = (DFU_COUNTDOWN - since.elapsed().as_secs_f32()).max(0.0).ceil();
                        big_step(ui, tr("Get ready ..."), None, left, 1.0 - left / DFU_COUNTDOWN);
                        ui.add_space(12.0);
                        steps_overview(ui, timeline, None);
                    }
                    DfuState::Running { phase, since } => {
                        let p = &timeline[*phase];
                        let elapsed = since.elapsed().as_secs_f32();
                        let left = (p.secs - elapsed).max(0.0).ceil();
                        ui.label(
                            RichText::new(trf("Step {} of {}", &[&(phase + 1), &timeline.len()])).weak(),
                        );
                        big_step(ui, tr(p.text), p.hint.map(tr), left, (elapsed / p.secs).min(1.0));
                        ui.add_space(12.0);
                        steps_overview(ui, timeline, Some(*phase));
                    }
                    DfuState::Waiting(_) => {
                        big_step(
                            ui,
                            tr("Release all buttons"),
                            Some(tr("Checking for the device ...")),
                            0.0,
                            1.0,
                        );
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(tr("Waiting for the device ..."));
                        });
                    }
                    DfuState::Success => {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("\u{e182}").color(GREEN).size(28.0));
                            ui.vertical(|ui| {
                                ui.label(theme::title(tr("DFU mode detected"), 18.0));
                                ui.label(tr("You can release the button. The device is ready to be flashed."));
                            });
                        });
                        ui.add_space(12.0);
                        ui.horizontal(|ui| {
                            if ui
                                .add(theme::accent_button(tr("\u{e2de}  Go to Smart Flash"), ACCENT, true))
                                .clicked()
                            {
                                action = Some("flash");
                            }
                            if ui.button(tr("Close")).clicked() {
                                action = Some("close");
                            }
                        });
                    }
                    DfuState::Failed(reason) => {
                        ui.horizontal_top(|ui| {
                            ui.label(RichText::new("\u{e4f6}").color(RED).size(24.0));
                            ui.vertical(|ui| {
                                ui.label(theme::title(tr("DFU mode not detected"), 17.0));
                                ui.add(egui::Label::new(reason.as_str()).wrap());
                            });
                        });
                        ui.add_space(12.0);
                        ui.horizontal(|ui| {
                            if ui
                                .add(theme::accent_button(tr("\u{e094}  Try again"), ACCENT, true))
                                .clicked()
                            {
                                action = Some("start");
                            }
                            if ui.button(tr("Show written guide")).clicked() {
                                action = Some("guide");
                            }
                            if ui.button(tr("Close")).clicked() {
                                action = Some("close");
                            }
                        });
                    }
                }

                if dfu.active() {
                    ui.add_space(10.0);
                    if ui.button(tr("Cancel")).clicked() {
                        action = Some("close");
                    }
                }
            });

        match action {
            Some("start") => {
                if detected == Some(Mode::Dfu) {
                    dfu.state = DfuState::Success;
                } else {
                    dfu.state = DfuState::Countdown(Instant::now());
                    let others = self.devices.list().iter();
                    dfu.before = others
                        .filter(|d| !self.devices.is_current(d))
                        .cloned()
                        .collect();
                    self.rescan();
                }
            }
            Some("flash") => {
                self.dfu = None;
                self.tab = Tab::Flash;
                self.page = FlashPage::SmartFlash;
            }
            Some("guide") => {
                let family = dfu.family;
                self.dfu = None;
                self.guide_family = Some(family);
                self.tab = Tab::Flash;
                self.page = FlashPage::Guide;
            }
            Some("close") => self.dfu = None,
            _ => {}
        }
        if !open {
            self.dfu = None;
        }
    }

    fn guide_page(&mut self, ui: &mut egui::Ui) {
        page_title(
            ui,
            tr("Recovery & DFU mode"),
            tr("If a restore fails, put the device into recovery or DFU mode and flash again."),
        );
        let detected = self.device().and_then(|d| Family::from_product(&d.product));
        let family = self
            .guide_family
            .or(detected)
            .unwrap_or(Family::IPhoneModern);

        let mut picker = |ui: &mut egui::Ui| {
            ui.label(tr("Device:"));
            egui::ComboBox::from_id_salt("guide_family")
                .selected_text(tr(family.label()))
                .width(320.0)
                .show_ui(ui, |ui| {
                    for f in Family::ALL {
                        let label = if Some(f) == detected {
                            trf("{} (connected)", &[&tr(f.label())])
                        } else {
                            tr(f.label()).to_string()
                        };
                        if ui.selectable_label(f == family, label).clicked() {
                            self.guide_family = Some(f);
                        }
                    }
                });
        };
        // The device choice gets its own row when both don't fit side by side.
        let narrow = ui.available_width() < 660.0;
        let start = ui
            .horizontal(|ui| {
                let start = ui
                    .add(theme::accent_button(
                        tr("\u{e3d0}  Start DFU assistant"),
                        ACCENT,
                        true,
                    ))
                    .on_hover_text(tr(
                        "Guides you through the button sequence with a timer and detects DFU mode",
                    ))
                    .clicked();
                if !narrow {
                    ui.add_space(12.0);
                    picker(ui);
                }
                start
            })
            .inner;
        if narrow {
            ui.horizontal(picker);
        }
        if start {
            self.open_dfu_assistant(Some(family));
        }
        ui.add_space(10.0);

        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.columns(2, |cols| {
                column_card(&mut cols[0], |ui| {
                    ui.label(theme::title(tr("Recovery mode"), 16.0));
                    ui.label(
                        RichText::new(tr("Use this first. The screen shows a cable pointing to a computer."))
                            .weak()
                            .small(),
                    );
                    ui.add_space(8.0);
                    steps(ui, family.recovery_steps());
                });
                column_card(&mut cols[1], |ui| {
                    ui.label(theme::title(tr("DFU mode"), 16.0));
                    ui.label(
                        RichText::new(tr("Deepest restore mode - use it when recovery mode does not help. The screen stays black."))
                            .weak()
                            .small(),
                    );
                    ui.add_space(8.0);
                    steps(ui, family.dfu_steps());
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(tr("If the Apple logo appears, a button was held too long - start again."))
                            .color(ORANGE)
                            .small(),
                    );
                });
            });
            ui.add_space(10.0);
            theme::surface(ui, Surface::Card, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(tr("Leave recovery / DFU mode")).strong());
                ui.label(
                    tr("Use \"Exit recovery\" in Obsidia, or force restart the device:"),
                );
                ui.label(RichText::new(tr(family.force_restart())).weak());
            });
            if let Some(dev) = self.device() {
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(tr("Current mode:")).weak());
                    mode_badge(ui, &dev.mode);
                });
            }
        });
    }

    fn downloads_window(&mut self, ctx: &egui::Context) {
        if !self.show_downloads {
            return;
        }
        let mut stay = true;
        let mut open = None;
        let mut open_firmware = false;
        let mut cancel = None;
        let mut clear = false;
        egui::Window::new(tr("Downloads"))
            .open(&mut stay)
            .collapsible(false)
            .resizable(false)
            .default_width(420.0)
            .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-12.0, 60.0))
            .show(ctx, |ui| {
                ui.set_width(420.0);
                if self.downloads.is_empty() {
                    ui.label(RichText::new(tr("No downloads running.")).weak());
                }
                let mut running: Vec<(&String, &Download)> = self.downloads.iter().collect();
                running.sort_by(|a, b| a.1.label.cmp(&b.1.label));
                for (url, dl) in running {
                    ui.add_space(4.0);
                    let label = RichText::new(&dl.label).strong();
                    label_and_button(ui, label, |ui| {
                        if ui
                            .small_button("\u{e4f6}")
                            .on_hover_text(tr("Cancel (can be resumed)"))
                            .clicked()
                        {
                            cancel = Some(url.clone());
                        }
                    });
                    match dl.progress {
                        Progress::Downloading { done, total } => {
                            let frac = if total > 0 {
                                done as f32 / total as f32
                            } else {
                                0.0
                            };
                            ui.add(
                                egui::ProgressBar::new(frac)
                                    .desired_height(8.0)
                                    .fill(ACCENT),
                            );
                            let mut info =
                                trf("{} of {}", &[&HumanBytes(done), &HumanBytes(total)]);
                            if dl.speed > 0.0 {
                                info.push_str(&format!("  ·  {}/s", HumanBytes(dl.speed as u64)));
                                if total > done {
                                    let secs = ((total - done) as f64 / dl.speed) as u64;
                                    info.push_str("  ·  ");
                                    info.push_str(&trf("{} left", &[&format_duration(secs)]));
                                }
                            }
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(info).small().weak());
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(format!("{:.0} %", frac * 100.0)).small(),
                                        );
                                    },
                                );
                            });
                        }
                        Progress::Reconnecting { .. } => {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                let text = RichText::new(restore::progress_text(&dl.progress));
                                ui.label(text.small().color(ORANGE));
                            });
                        }
                        Progress::Verifying { .. } => {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                let percent = dl.progress.percent().unwrap_or(0.0);
                                let text = format!("{} {percent:.0} %", tr("Verifying ..."));
                                ui.label(RichText::new(text).small().weak());
                            });
                        }
                    }
                    ui.add_space(4.0);
                    ui.separator();
                }
                if !self.finished_downloads.is_empty() {
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(tr("Finished")).weak().small());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button(tr("Clear")).clicked() {
                                clear = true;
                            }
                        });
                    });
                    for f in &self.finished_downloads {
                        let (icon, color) = match &f.result {
                            Ended::Done(_) => ("\u{e182}", GREEN),
                            Ended::Stopped(_) => ("\u{e46c}", theme::TEXT_WEAK),
                            Ended::Failed(_) => ("\u{e4e0}", RED),
                        };
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(icon).color(color));
                            label_and_button(ui, f.label.as_str().into(), |ui| {
                                let Some(dir) = f.file.as_deref().and_then(Path::parent) else {
                                    return;
                                };
                                if ui
                                    .small_button("\u{e256}")
                                    .on_hover_text(tr("Show in folder"))
                                    .clicked()
                                {
                                    open = Some(dir.to_path_buf());
                                }
                            });
                        });
                        match &f.result {
                            Ended::Done(_) => {}
                            Ended::Stopped(_) => {
                                let text = tr("Stopped. It continues where it left off.");
                                ui.label(RichText::new(text).small().weak());
                            }
                            Ended::Failed(e) => {
                                ui.label(RichText::new(e).small().color(RED));
                            }
                        }
                    }
                }
                ui.add_space(8.0);
                if ui.button(tr("\u{e256}  Open firmware folder")).clicked() {
                    open_firmware = true;
                }
            });
        if !stay {
            self.show_downloads = false;
        }
        if let Some(dir) = open {
            self.open_folder(&dir);
        }
        if open_firmware {
            self.open_firmware_folder();
        }
        if clear {
            self.finished_downloads.clear();
        }
        if let Some(url) = cancel {
            if let Some(dl) = self.downloads.get(&url) {
                dl.cancel.store(true, Ordering::Relaxed);
            }
        }
    }

    fn about_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_about;
        egui::Window::new(tr("About Obsidia"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(440.0)
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(ctx.content_rect().center())
            .show(ctx, |ui| {
                ui.vertical_centered(|ui| {
                    if let Some(logo) = &self.logo {
                        ui.add(egui::Image::new(logo).fit_to_exact_size(egui::vec2(96.0, 96.0)));
                    }
                    ui.label(theme::title("Obsidia", 24.0));
                    ui.label(
                        RichText::new(trf("Version {}", &[&env!("CARGO_PKG_VERSION")])).weak(),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(format!(
                            "{}  {}",
                            icons::SEAL_CHECK,
                            tr("Free and open-source software")
                        ))
                        .color(GREEN),
                    );
                    ui.label(tr("An open-source project by the MirraNET organization."));
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        // center the two buttons
                        ui.add_space((ui.available_width() - 300.0).max(0.0) / 2.0);
                        if ui
                            .add(theme::accent_button(
                                &format!("{}  {}", icons::GITHUB_LOGO, tr("Source code")),
                                ACCENT,
                                true,
                            ))
                            .clicked()
                        {
                            ui.ctx().open_url(egui::OpenUrl::new_tab(GITHUB_URL));
                        }
                        if ui
                            .button(format!("{}  mirranet.de", icons::GLOBE))
                            .clicked()
                        {
                            ui.ctx().open_url(egui::OpenUrl::new_tab(MIRRANET_URL));
                        }
                    });
                });
                ui.add_space(12.0);
                ui.separator();
                egui::Grid::new("about")
                    .num_columns(2)
                    .spacing([16.0, 6.0])
                    .show(ui, |ui| {
                        ui.label(RichText::new(tr("License")).weak());
                        ui.label("MIT");
                        ui.end_row();
                        ui.label(RichText::new(tr("Publisher")).weak());
                        link(ui, "MirraNET", MIRRANET_URL);
                        ui.end_row();
                        ui.label(RichText::new(tr("Issues")).weak());
                        link(
                            ui,
                            tr("Report a problem on GitHub"),
                            &format!("{GITHUB_URL}/issues"),
                        );
                        ui.end_row();
                        ui.label(RichText::new(tr("Uses")).weak());
                        ui.vertical(|ui| {
                            link(
                                ui,
                                "libimobiledevice (LGPL)",
                                "https://libimobiledevice.org",
                            );
                            link(ui, "ipsw.me firmware data", "https://ipsw.me");
                            link(ui, "Phosphor Icons (MIT)", "https://phosphoricons.com");
                            link(ui, "Inter font (OFL)", "https://rsms.me/inter/");
                        });
                        ui.end_row();
                    });
                ui.add_space(6.0);
                ui.label(
                    RichText::new(tr("Not affiliated with or endorsed by Apple Inc."))
                        .weak()
                        .small(),
                );
            });
        self.show_about = open;
    }

    fn open_drivers(&mut self) {
        self.drivers = Some(DriverPanel {
            status: None,
            remove_store: true,
        });
        self.spawn(|out| {
            let status = answered(|| Ok(drivers::status())).unwrap_or_default();
            out.send(Msg::DriverStatus(status));
        });
        self.check_apple_service();
    }

    fn check_apple_service(&mut self) {
        if cfg!(windows) {
            self.spawn(|out| {
                let state = answered(|| Ok(device::apple_service_state())).unwrap_or(None);
                out.send(Msg::AppleService(state));
            });
        }
    }

    /// Store version: download Apple's installer and show the driver
    /// package, the user installs it.
    fn start_driver_download(&mut self) {
        let title = tr("Download Apple drivers");
        self.start_job(JobKind::Harmless, title, |cancel, report| {
            let msi = fetch_driver(cancel, report)?;
            let file = drivers::stage_for_manual_install(&msi)?;
            report.log(format!("Driver package ready: {}", file.display()));
            drivers::reveal(&file);
            Ok(trf(
                "Run {} in the folder that just opened, then restart Obsidia.",
                &[&file_name(&file)],
            ))
        });
    }

    fn start_driver_install(&mut self, remove_store: bool) {
        let out = self.out.clone();
        let title = tr("Install Apple drivers");
        self.start_job(JobKind::Harmless, title, move |cancel, report| {
            // first everything that can fail without changing the computer
            let msi = fetch_driver(cancel, report)?;
            if remove_store {
                report.status(tr("Removing the Apple Devices app ..."));
                drivers::remove_store_apps()?;
            }
            report.status(tr("Installing drivers - confirm the Windows prompt ..."));
            let result = drivers::install_msi(&msi);
            out.send(Msg::DriverStatus(drivers::status()));
            if let (Err(e), true) = (&result, remove_store) {
                anyhow::bail!(
                    "{e:#} {}",
                    tr("The Apple Devices app was already removed. Without it and without the drivers no device is recognised, so try again or install the app from the Microsoft Store.")
                );
            }
            result?;
            Ok(tr(
                "Apple drivers installed. Unplug the device and connect it again before flashing.",
            )
            .into())
        });
    }

    fn drivers_window(&mut self, ctx: &egui::Context) {
        let busy = self.busy();
        let Some(panel) = &mut self.drivers else {
            return;
        };
        let mut open = true;
        let mut install = None;
        let service = self.apple_service;
        egui::Window::new(tr("Apple Drivers"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(500.0)
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(ctx.content_rect().center())
            .show(ctx, |ui| {
                ui.label(
                    tr("Newer devices, iPhone 14 and later in particular, often stop accepting firmware \
                     uploads in recovery mode with the drivers of the Microsoft Store apps. iTunes from \
                     apple.com ships a different driver package that handles these transfers reliably."),
                );
                ui.add_space(4.0);
                let store = updater::store_managed();
                ui.label(
                    RichText::new(if store {
                        tr("The Microsoft Store version cannot install drivers itself. Obsidia downloads the official installer from apple.com, checks Apple's signature and opens the folder with the driver package (AppleMobileDeviceSupport64.msi). Run it there - Windows asks for administrator rights - and restart Obsidia.")
                    } else {
                        tr("Obsidia downloads the official installer from apple.com, checks Apple's signature \
                         and installs only Apple Mobile Device Support - not iTunes itself.")
                    })
                    .weak()
                    .small(),
                );
                ui.add_space(10.0);

                ui.label(RichText::new(tr("Installed")).strong());
                match &panel.status {
                    None => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(tr("Checking ..."));
                        });
                    }
                    Some(status) => {
                        egui::Grid::new("driver-status").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                            ui.label(RichText::new(tr("Classic drivers")).weak());
                            match &status.classic {
                                Some(v) => ui.label(RichText::new(format!("\u{e182} Version {v}")).color(GREEN)),
                                None => ui.label(RichText::new(tr("Not installed")).color(ORANGE)),
                            };
                            ui.end_row();
                            ui.label(RichText::new(tr("Apple Mobile Device Service")).weak());
                            match service {
                                Some(device::ServiceState::Running) => ui.label(RichText::new(tr("Running")).color(GREEN)),
                                Some(device::ServiceState::Stopped) => ui.label(RichText::new(tr("Not running")).color(ORANGE)),
                                Some(device::ServiceState::Missing) => ui.label(RichText::new(tr("Not installed")).color(RED)),
                                None => ui.label(RichText::new("-").weak()),
                            };
                            ui.end_row();
                            ui.label(RichText::new(tr("Store app")).weak());
                            if status.store_app {
                                ui.label(RichText::new(tr("Apple Devices / iTunes (Store) installed")).color(ORANGE));
                            } else {
                                ui.label(tr("Not installed"));
                            }
                            ui.end_row();
                        });
                        ui.add_space(8.0);
                        if status.store_app && !store {
                            ui.checkbox(
                                &mut panel.remove_store,
                                tr("Remove the Store app first (recommended, it brings its own drivers)"),
                            );
                        }
                    }
                }
                ui.add_space(8.0);
                if !store {
                    ui.label(
                        RichText::new(
                            tr("Windows asks for administrator rights. Disconnect all devices before you start."),
                        )
                        .weak()
                        .small(),
                    );
                    ui.add_space(8.0);
                }
                ui.horizontal(|ui| {
                    let label = match panel.status.as_ref().and_then(|s| s.classic.as_ref()) {
                        _ if store => tr("Download installer"),
                        Some(_) => tr("Reinstall drivers"),
                        None => tr("Install drivers"),
                    };
                    let enabled = panel.status.is_some() && !busy;
                    if ui.add_enabled(enabled, theme::accent_button(label, ACCENT, enabled)).clicked() {
                        let remove = panel.status.as_ref().is_some_and(|s| s.store_app) && panel.remove_store;
                        install = Some(remove);
                    }
                    if busy {
                        ui.label(RichText::new(tr("Another task is running.")).weak().small());
                    }
                });
            });
        if !open {
            self.drivers = None;
        }
        if let Some(remove_store) = install {
            self.drivers = None;
            if updater::store_managed() {
                self.start_driver_download();
            } else {
                self.start_driver_install(remove_store);
            }
        }
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_settings;
        let mut changed = false;
        let mut problem = None;
        let mut folder = None;
        let height = (ctx.content_rect().height() - 140.0).max(300.0);
        egui::Window::new(tr("Settings"))
            .open(&mut open)
            .vscroll(true)
            .default_height(height)
            .max_height(height)
            .collapsible(false)
            .resizable(false)
            .default_width(480.0)
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(ctx.content_rect().center())
            .show(ctx, |ui| {
                ui.label(RichText::new(tr("Firmware")).strong());
                changed |= ui
                    .checkbox(&mut self.settings.auto_clean, tr("Auto-clean expired firmware"))
                    .changed();
                ui.label(
                    RichText::new(
                        tr("Downloaded firmware is reused while Apple signs it. With auto-clean, files Apple no longer signs are deleted automatically."),
                    )
                    .weak()
                    .small(),
                );
                changed |= ui
                    .checkbox(
                        &mut self.settings.auto_download,
                        tr("Download the newest firmware for connected devices automatically"),
                    )
                    .changed();
                ui.add_space(10.0);

                ui.label(RichText::new(tr("Language")).strong());
                let before = self.settings.language.clone();
                egui::ComboBox::from_id_salt("language")
                    .selected_text(match self.settings.language.as_str() {
                        "en" => tr("English"),
                        "de" => "Deutsch",
                        _ => tr("System"),
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.settings.language, String::new(), tr("System"));
                        ui.selectable_value(&mut self.settings.language, "en".to_string(), tr("English"));
                        ui.selectable_value(&mut self.settings.language, "de".to_string(), "Deutsch");
                    });
                if self.settings.language != before {
                    crate::i18n::set_language(&self.settings.language);
                    changed = true;
                }
                ui.add_space(10.0);

                ui.label(RichText::new(tr("Restore")).strong());
                changed |= ui
                    .checkbox(
                        &mut self.settings.auto_retry,
                        tr("Retry automatically if the connection is lost (up to 3 attempts)"),
                    )
                    .changed();
                ui.add_space(10.0);

                ui.label(RichText::new(tr("Firmware folder")).strong());
                match folder_setting(
                    ui,
                    tr("Choose firmware folder"),
                    &mut self.settings.firmware_dir,
                    firmware::default_firmware_dir,
                    tr("\u{e4e0} This folder is synced with OneDrive. Firmware files are several GB and syncing \
                        can lock files during a restore - a local folder is recommended."),
                ) {
                    Some(FolderAction::Changed) => changed = true,
                    Some(FolderAction::Refused(e)) => problem = Some(e),
                    Some(FolderAction::Open(dir)) => folder = Some(dir),
                    None => {}
                }
                ui.add_space(10.0);
                ui.label(RichText::new(tr("Backup folder")).strong());
                match folder_setting(
                    ui,
                    tr("Choose backup folder"),
                    &mut self.settings.backup_dir,
                    device::default_backup_dir,
                    tr("\u{e4e0} This folder is synced with OneDrive, so all data in the backups ends up in the cloud. \
                        Choose a local folder if you don't want that."),
                ) {
                    Some(FolderAction::Changed) => {
                        changed = true;
                        self.backups = None;
                    }
                    Some(FolderAction::Refused(e)) => problem = Some(e),
                    Some(FolderAction::Open(dir)) => folder = Some(dir),
                    None => {}
                }
                ui.label(
                    RichText::new(tr("Existing files are not moved; copy them over if you want to keep them."))
                        .weak()
                        .small(),
                );
                ui.add_space(10.0);

                ui.label(RichText::new(tr("Updates")).strong());
                if let Some(reason) = updater::blocked() {
                    ui.label(RichText::new(reason).weak().small());
                } else {
                changed |= ui
                    .checkbox(&mut self.settings.check_updates, tr("Check for updates on start-up"))
                    .changed();
                if !updater::can_install() {
                    ui.label(
                        RichText::new(
                            tr("Installing updates needs administrator rights. You will still be told about new versions."),
                        )
                        .weak()
                        .small(),
                    );
                }
                if !updater::auto_check_enabled() {
                    ui.label(
                        RichText::new(tr("The check on start-up is turned off (OBSIDIA_NO_UPDATE_CHECK)."))
                            .color(ORANGE)
                            .small(),
                    );
                }
                if ui.button(tr("Check now")).clicked() {
                    self.update_dismissed = false;
                    self.check_for_updates(true);
                }
                }
                ui.add_space(10.0);

                ui.label(RichText::new(tr("Logs")).strong());
                let dir = firmware::data_dir().join("Logs");
                ui.horizontal(|ui| {
                    ui.label(RichText::new(dir.display().to_string()).small());
                    if ui.button(tr("Open")).clicked() {
                        folder = Some(dir);
                    }
                });
            });
        self.show_settings = open;
        if changed {
            firmware::set_firmware_dir(self.settings.firmware_dir.clone());
            self.save_settings();
            self.refresh_local_files();
            self.prefetch();
        }
        if let Some(e) = problem {
            self.failure = Some((tr("Change folder").into(), e));
        }
        if let Some(dir) = folder {
            self.open_folder(&dir);
        }
    }

    fn local_firmware_page(&mut self, ui: &mut egui::Ui) {
        page_title(
            ui,
            tr("Local Firmware"),
            tr("Downloaded firmware is reused as long as Apple still signs it."),
        );
        ui.horizontal_wrapped(|ui| {
            if ui.button(tr("\u{e61e} Import Local Firmware")).clicked() {
                self.import_local_firmware();
            }
            if ui.button(tr("\u{e256} Open Folder")).clicked() {
                self.open_firmware_folder();
            }
            if ui.button(tr("\u{e036} Refresh")).clicked() {
                self.refresh_local_files();
            }
            let expired = self.expired();
            if ui
                .add_enabled(
                    !expired.is_empty() && !self.busy(),
                    egui::Button::new(trf("\u{e4a6} Remove expired ({})", &[&expired.len()])),
                )
                .clicked()
            {
                self.delete_firmware(expired);
            }
            if ui
                .checkbox(&mut self.settings.auto_clean, tr("Auto-clean"))
                .on_hover_text(tr(
                    "Automatically delete firmware that Apple no longer signs",
                ))
                .changed()
            {
                self.save_settings();
                self.clean_pending = true;
            }
        });
        ui.add_space(8.0);

        if self.local_files.is_empty() {
            empty_state(
                ui,
                "\u{e256}",
                tr("No firmware downloaded yet"),
                &trf(
                    "Downloaded firmware is stored in {}.",
                    &[&firmware_folder(&self.settings).display()],
                ),
                None,
            );
            return;
        }

        let files = self.local_files.clone();
        let busy = self.busy();
        let mut delete = None;
        let mut select = None;
        TableBuilder::new(ui)
            .striped(true)
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::remainder().at_least(150.0))
            .column(Column::exact(115.0))
            .column(Column::exact(75.0))
            .column(Column::exact(95.0))
            .column(Column::exact(205.0))
            .header(26.0, |mut h| {
                for t in [tr("File"), tr("Version"), tr("Size"), tr("Status"), ""] {
                    h.col(|ui| table_header(ui, t));
                }
            })
            .body(|mut body| {
                for file in &files {
                    let status = self.local_status(file);
                    body.row(44.0, |mut row| {
                        row.col(|ui| {
                            ui.add(egui::Label::new(file.file_name()).truncate())
                                .on_hover_text(file.path.display().to_string());
                        });
                        row.col(|ui| {
                            let text = match (&file.version, &file.buildid) {
                                (Some(v), Some(b)) => format!("{v} ({b})"),
                                (None, Some(b)) => b.clone(),
                                _ => "-".to_string(),
                            };
                            ui.label(text);
                        });
                        row.col(|ui| {
                            ui.label(HumanBytes(file.size).to_string());
                        });
                        row.col(|ui| match status {
                            LocalStatus::Signed => {
                                pill(ui, tr("● Signed"), GREEN);
                            }
                            LocalStatus::Expired => {
                                pill(ui, tr("\u{e18a} Expired"), RED)
                                    .on_hover_text(tr("Apple no longer signs this firmware"));
                            }
                            LocalStatus::Checking => {
                                ui.spinner();
                            }
                            LocalStatus::Unknown => {
                                ui.label(RichText::new(tr("? Unknown")).weak())
                                    .on_hover_text(tr("Signing status could not be determined"));
                            }
                            LocalStatus::Damaged => {
                                pill(ui, tr("\u{e18a} Damaged"), RED).on_hover_text(tr(
                                    "The file is incomplete or damaged. Delete it and download it again.",
                                ));
                            }
                        });
                        row.col(|ui| {
                            let usable =
                                !matches!(status, LocalStatus::Expired | LocalStatus::Damaged);
                            let reason = if status == LocalStatus::Damaged {
                                tr("The file is incomplete or damaged. Delete it and download it again.")
                            } else {
                                tr("Apple no longer signs this firmware")
                            };
                            if ui
                                .add_enabled(usable, egui::Button::new(tr("Use for flashing")))
                                .on_disabled_hover_text(reason)
                                .clicked()
                            {
                                select = Some(file.path.clone());
                            }
                            if ui
                                .add_enabled(!busy, egui::Button::new(tr("\u{e4a6} Delete")))
                                .on_disabled_hover_text(tr("Another operation is running"))
                                .clicked()
                            {
                                delete = Some(file.clone());
                            }
                        });
                    });
                }
            });

        if let Some(p) = select {
            self.select_local(p);
        }
        if delete.is_some() {
            self.confirm_delete_firmware = delete;
        }
    }

    fn delete_firmware_dialog(&mut self, ctx: &egui::Context) {
        let Some(file) = &self.confirm_delete_firmware else {
            return;
        };
        let mut confirm = None;
        dialog(ctx, "firmware_delete", 420.0, |ui| {
            ui.heading(tr("Delete firmware?"));
            ui.add_space(8.0);
            ui.label(trf(
                "{} ({}) is removed from this computer. It can be downloaded again as long as Apple offers it.",
                &[&file.file_name(), &HumanBytes(file.size)],
            ));
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                if ui.button(tr("Cancel")).clicked() {
                    confirm = Some(false);
                }
                if ui
                    .add(theme::accent_button(tr("Delete"), DANGER, true))
                    .clicked()
                {
                    confirm = Some(true);
                }
            });
        });
        if confirm.is_none() {
            return;
        }
        if let (Some(true), Some(file)) = (confirm, self.confirm_delete_firmware.take()) {
            if self.selection == Some(Selection::Local(file.path.clone())) {
                self.selection = None;
            }
            self.delete_firmware(vec![file.path]);
        }
    }

    /// Firmware list for `product`. With `selectable`, rows can be picked for flashing.
    fn firmware_table(&mut self, ui: &mut egui::Ui, product: &str, selectable: bool) {
        self.ensure_firmwares(product);
        let firmwares: Vec<Firmware> = match self.firmwares.get(product).map(|l| &l.state) {
            Some(Load::Ready(info)) => info
                .firmwares
                .iter()
                .filter(|f| self.show_unsigned || f.signed)
                .cloned()
                .collect(),
            Some(Load::Failed(e)) => {
                let e = e.clone();
                ui.colored_label(RED, trf("Could not load firmware list: {}", &[&e]));
                if ui.button(tr("Retry")).clicked() {
                    self.firmwares.remove(product);
                }
                return;
            }
            _ => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(tr("Loading firmware list ..."));
                });
                return;
            }
        };
        if firmwares.is_empty() {
            ui.label(tr(
                "Apple is currently not signing any firmware for this model.",
            ));
            return;
        }

        // The selected one is for a different model.
        if let (true, Some(Selection::Firmware(url))) = (selectable, &self.selection) {
            let known = self.info(product);
            if !known.is_some_and(|i| i.firmwares.iter().any(|f| f.url == *url)) {
                self.selection = None;
            }
        }
        // Pre-select the newest signed firmware for the connected device.
        if selectable && self.selection.is_none() {
            if let Some(fw) = firmwares.iter().find(|f| f.signed) {
                self.selection = Some(Selection::Firmware(fw.url.clone()));
            }
        }

        let installed = self
            .device()
            .filter(|d| d.product == product)
            .and_then(|d| d.build.clone());
        let newest = firmwares
            .iter()
            .find(|f| f.signed)
            .map(|f| f.buildid.clone());
        // looking on the disk every time would be too slow
        let downloaded: HashSet<String> = self
            .local_files
            .iter()
            .filter(|f| !f.damaged)
            .map(|f| f.file_name())
            .collect();
        let mut download = None;
        let mut cancel = None;
        let mut clicked = None;

        // Narrow windows show fewer columns, so that the status and the
        // download button always stay visible.
        let width = ui.available_width();
        let show_released = width >= 705.0;
        let show_build = width >= 600.0;

        let mut table = TableBuilder::new(ui)
            .striped(true)
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .sense(egui::Sense::click());
        if selectable {
            table = table.column(Column::exact(32.0));
        }
        table = table.column(Column::exact(if show_released { 126.0 } else { 118.0 }));
        if show_build {
            table = table.column(Column::exact(72.0));
        }
        if show_released {
            table = table.column(Column::exact(94.0));
        }
        if show_build {
            table = table.column(Column::exact(74.0));
        }
        table
            .column(Column::exact(108.0))
            .column(Column::remainder().at_least(140.0))
            .header(30.0, |mut h| {
                if selectable {
                    h.col(|_| {});
                }
                for (t, show) in [
                    (tr("Version"), true),
                    (tr("Build"), show_build),
                    (tr("Released"), show_released),
                    (tr("Size"), show_build),
                    (tr("Status"), true),
                    (tr("Download"), true),
                ] {
                    if show {
                        h.col(|ui| table_header(ui, t));
                    }
                }
            })
            .body(|mut body| {
                for fw in &firmwares {
                    let selected =
                        selectable && self.selection == Some(Selection::Firmware(fw.url.clone()));
                    body.row(46.0, |mut row| {
                        row.set_selected(selected);
                        if selectable {
                            row.col(|ui| {
                                let (c, t) = if selected {
                                    (ACCENT, "\u{eb08}")
                                } else {
                                    (theme::TEXT_WEAK, "\u{e18a}")
                                };
                                ui.add_space(8.0);
                                ui.label(RichText::new(t).color(c).size(17.0));
                            });
                        }
                        row.col(|ui| {
                            ui.label(theme::title(&fw.version, 14.0));
                            if installed.as_deref() == Some(fw.buildid.as_str()) {
                                pill(ui, tr("Installed"), theme::TEXT_WEAK);
                            } else if newest.as_deref() == Some(fw.buildid.as_str()) {
                                pill(ui, tr("Latest"), ACCENT);
                            }
                        });
                        if show_build {
                            row.col(|ui| {
                                ui.label(RichText::new(&fw.buildid).weak());
                            });
                        }
                        if show_released {
                            row.col(|ui| {
                                ui.label(RichText::new(fw.release_day()).weak());
                            });
                        }
                        if show_build {
                            row.col(|ui| {
                                ui.label(RichText::new(HumanBytes(fw.filesize).to_string()).weak());
                            });
                        }
                        row.col(|ui| {
                            if fw.signed {
                                pill(ui, tr("● Signed"), GREEN);
                            } else {
                                pill(ui, tr("\u{e18a} Not signed"), theme::TEXT_WEAK);
                            }
                        });
                        row.col(|ui| {
                            if let Some(dl) = self.downloads.get(&fw.url) {
                                match dl.progress {
                                    Progress::Downloading { .. }
                                    | Progress::Reconnecting { .. } => {
                                        let frac = dl.progress.percent().unwrap_or(0.0) / 100.0;
                                        ui.add(
                                            egui::ProgressBar::new(frac)
                                                .desired_width(96.0)
                                                .fill(ACCENT.gamma_multiply(0.55))
                                                .text(format!("{:.0} %", frac * 100.0)),
                                        );
                                        if ui
                                            .button("\u{e4f6}")
                                            .on_hover_text(tr("Cancel (can be resumed)"))
                                            .clicked()
                                        {
                                            cancel = Some(fw.url.clone());
                                        }
                                    }
                                    Progress::Verifying { .. } => {
                                        ui.spinner();
                                        ui.label(tr("Verifying ..."));
                                    }
                                }
                            } else if downloaded.contains(&fw.file_name()) {
                                ui.label(RichText::new(tr("\u{e182} Downloaded")).color(GREEN));
                            } else if ui.button(tr("\u{e20c} Download")).clicked() {
                                download = Some(fw.clone());
                            }
                        });
                        if row.response().clicked() {
                            clicked = Some(fw.url.clone());
                        }
                    });
                }
            });

        if let Some(fw) = download {
            self.start_download(&fw);
        }
        if let Some(url) = cancel {
            if let Some(d) = self.downloads.get(&url) {
                d.cancel.store(true, Ordering::Relaxed);
            }
        }
        if selectable {
            if let Some(url) = clicked {
                self.selection = Some(Selection::Firmware(url));
            }
        }
    }

    fn device_tab(&mut self, ui: &mut egui::Ui) {
        page_title(
            ui,
            tr("Device"),
            tr("Overview of the connected iPhone or iPad."),
        );
        let Some(dev) = self.device().cloned() else {
            self.no_device_state(ui);
            return;
        };
        if dev.product != "?" {
            self.ensure_firmwares(&dev.product);
        }
        let model = self
            .model_name(&dev.product)
            .unwrap_or(dev.kind())
            .to_string();

        if self.devices.list().len() > 1 {
            ui.horizontal_wrapped(|ui| {
                for d in self.devices.list().to_vec() {
                    let text = format!("{} [{}]", d.label(), d.mode);
                    if ui
                        .selectable_label(self.devices.is_current(&d), text)
                        .clicked()
                    {
                        self.select_device(&d);
                    }
                }
            });
            ui.add_space(8.0);
        }

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.device_overview(ui, &dev, &model);
                ui.add_space(18.0);
                self.diagnostics_section(ui, &dev, &model);
            });
    }

    /// Shown instead of a device: what is wrong, or which one to choose.
    fn no_device_state(&mut self, ui: &mut egui::Ui) {
        let choose = !self.devices.list().is_empty();
        let title = if choose {
            tr("Choose a device")
        } else {
            tr("No device connected")
        };
        let text = match self.devices.missing() {
            Some(gone) => trf(
                "{} is no longer connected. It appears here again as soon as it is back.",
                &[&gone.label()],
            ),
            None => trf(
                "Connect an iPhone or iPad via USB and {}.",
                &[&tr(device::no_device_hint())],
            ),
        };
        empty_state(ui, "\u{e1e0}", title, &text, self.device_problem());
        if choose {
            ui.add_space(12.0);
            ui.vertical_centered(|ui| self.device_buttons(ui));
        }
    }

    fn device_overview(&mut self, ui: &mut egui::Ui, dev: &Device, model: &str) {
        let dev = dev.clone();
        ui.horizontal_top(|ui| {
            ui.vertical(|ui| {
                ui.set_width(210.0);
                ui.add_space(6.0);
                ui.vertical_centered(|ui| {
                    device_picture(ui, dev.kind(), 300.0, dev.mode == Mode::Normal)
                });
            });
            ui.add_space(20.0);
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    ui.label(theme::title(model, 24.0));
                    ui.add_space(4.0);
                    mode_badge(ui, &dev.mode);
                });
                if dev.name != model && dev.name != "-" {
                    ui.label(RichText::new(&dev.name).weak().size(15.0));
                }
                if dev.is_locked() {
                    let text = tr(
                        "Unlock the device and confirm \"Trust this computer\" to see all details.",
                    );
                    ui.label(RichText::new(text).color(ORANGE));
                }
                ui.add_space(12.0);
                theme::surface(ui, Surface::Card, |ui| {
                    ui.set_width((ui.available_width() - 44.0).min(620.0));
                    let mut rows = vec![(tr("Model identifier"), dev.product.clone())];
                    if let Some(v) = &dev.version {
                        rows.push((os_name(&dev), v.clone()));
                    }
                    if let Some(b) = &dev.build {
                        rows.push((tr("Build"), b.clone()));
                    }
                    if let Some(c) = dev.capacity {
                        rows.push((tr("Capacity"), HumanBytes(c).to_string()));
                    }
                    if let Some(b) = dev.battery {
                        rows.push((tr("Battery"), format!("{b} %")));
                    }
                    if let Some(s) = &dev.serial {
                        rows.push((tr("Serial number"), s.clone()));
                    }
                    if !dev.ecid.is_empty() {
                        rows.push(("ECID", dev.ecid.clone()));
                    }
                    if !dev.udid.is_empty() {
                        rows.push(("UDID", dev.udid.clone()));
                    }
                    info_rows(ui, &rows);
                });
                ui.add_space(14.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.y = 8.0;
                    let busy = self.busy();
                    let normal = dev.mode == Mode::Normal;
                    if ui
                        .add(theme::accent_button(tr("\u{e2de}  Flash"), ACCENT, true))
                        .clicked()
                    {
                        self.tab = Tab::Flash;
                        self.page = FlashPage::SmartFlash;
                    }
                    if ui
                        .add_enabled(!busy && normal, egui::Button::new(tr("\u{e248}  Backup")))
                        .clicked()
                    {
                        self.start_backup(dev.clone());
                    }
                    if ui
                        .add_enabled(
                            !busy && normal,
                            egui::Button::new(tr("\u{e5d4}  Enter recovery")),
                        )
                        .clicked()
                    {
                        self.start_enter_recovery(dev.clone());
                    }
                    if ui
                        .add_enabled(
                            !busy && !normal,
                            egui::Button::new(tr("\u{e08a}  Exit recovery")),
                        )
                        .clicked()
                    {
                        self.start_exit_recovery(dev.clone());
                    }
                });
            });
        });
    }

    fn diagnostics_section(&mut self, ui: &mut egui::Ui, dev: &Device, model: &str) {
        ui.label(theme::title(tr("Battery & diagnostics"), 18.0));
        ui.add_space(6.0);
        if dev.mode != Mode::Normal {
            ui.label(
                RichText::new(tr(
                    "Available when the device is started normally and trusts this computer.",
                ))
                .weak(),
            );
            return;
        }
        let key = dev.key().to_string();
        let busy = self.busy();
        let stale = self
            .diag
            .get(&key)
            .is_none_or(|d| !d.loading && d.fetched.elapsed() > Duration::from_secs(60));
        if stale && !busy {
            self.load_diagnostics(dev);
        }
        let Some(state) = self.diag.get(&key) else {
            return;
        };
        let loading = state.loading;
        let report = match &state.report {
            None => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new(tr("Reading battery and hardware details ...")).weak());
                });
                return;
            }
            Some(Err(e)) => {
                ui.label(RichText::new(format!("\u{e4e0}  {e}")).color(ORANGE));
                if ui
                    .add_enabled(!busy, egui::Button::new(tr("\u{e094}  Try again")))
                    .clicked()
                {
                    self.load_diagnostics(dev);
                }
                return;
            }
            Some(Ok(report)) => report.clone(),
        };

        // set_width covers the content only; the card frame adds its margin
        // and stroke on both sides
        const GAP: f32 = 16.0;
        let frame = theme::surface_frame(Surface::Card).total_margin().sum().x;
        // leave room for the scroll bar of the page
        let width = ui.available_width() - ui.spacing().scroll.bar_width - 12.0;
        let side_by_side = width >= 2.0 * (280.0 + frame) + GAP;
        let card_w = if side_by_side {
            (width - GAP) / 2.0 - frame
        } else {
            (width - frame).min(560.0)
        };
        let battery = |ui: &mut egui::Ui| {
            theme::surface(ui, Surface::Card, |ui| {
                ui.set_width(card_w);
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.vertical(|ui| battery_card(ui, report.battery.as_ref()));
            });
        };
        let hardware = |ui: &mut egui::Ui| {
            theme::surface(ui, Surface::Card, |ui| {
                ui.set_width(card_w);
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.vertical(|ui| hardware_card(ui, &report));
            });
        };
        if side_by_side {
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                battery(ui);
                ui.add_space(GAP);
                hardware(ui);
            });
        } else {
            battery(ui);
            ui.add_space(GAP);
            hardware(ui);
        }

        ui.add_space(12.0);
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    !busy && !loading,
                    egui::Button::new(tr("\u{e094}  Refresh")),
                )
                .clicked()
            {
                self.load_diagnostics(dev);
            }
            if loading {
                ui.spinner();
            }
            if ui.button(tr("\u{eaf0}  Export report")).clicked() {
                match diagnostics::save_report(dev, model, &report) {
                    Ok(path) => {
                        self.log(format!("Device report saved to {}", path.display()));
                        self.inform(trf("Report saved to {}", &[&path.display()]));
                        if let Some(dir) = path.parent() {
                            self.open_folder(dir);
                        }
                    }
                    Err(e) => {
                        let text = trf("Could not save the report: {}", &[&format!("{e:#}")]);
                        self.warn(text);
                    }
                }
            }
            if ui
                .add_enabled(!busy, egui::Button::new(tr("\u{e036}  Restart device")))
                .clicked()
            {
                let udid = dev.udid.clone();
                self.start_job(JobKind::Fixed, tr("Restart device"), move |_, _| {
                    diagnostics::restart(&udid)?;
                    Ok(tr("Restarting the device").into())
                });
            }
            if ui
                .add_enabled(!busy, egui::Button::new(tr("\u{e3da}  Shut down")))
                .clicked()
            {
                let udid = dev.udid.clone();
                self.start_job(JobKind::Fixed, tr("Shut down device"), move |_, _| {
                    diagnostics::shutdown(&udid)?;
                    Ok(tr("Shutting down the device").into())
                });
            }
        });
    }

    fn load_diagnostics(&mut self, dev: &Device) {
        let key = dev.key().to_string();
        let state = self.diag.entry(key.clone()).or_insert(DiagState {
            report: None,
            loading: false,
            fetched: Instant::now(),
        });
        if state.loading {
            return;
        }
        state.loading = true;
        let dev = dev.clone();
        self.spawn(move |out| {
            let result = answered(|| diagnostics::read(&dev));
            out.send(Msg::Diagnostics(key, result));
        });
    }

    fn toolbox_tab(&mut self, ui: &mut egui::Ui) {
        page_title(ui, tr("Toolbox"), tr("Useful tools for your device."));
        let dev = self.device().cloned();
        let busy = self.busy();
        let normal = dev.as_ref().is_some_and(|d| d.mode == Mode::Normal);
        let in_recovery = dev.as_ref().is_some_and(|d| d.mode != Mode::Normal);

        section_label(ui, tr("Device"));
        tile_grid(ui, |ui| {
            if tool_tile(
                ui,
                "\u{e248}",
                tr("Backup"),
                tr("Back up apps and data"),
                !busy && normal,
            ) {
                if let Some(d) = dev.clone() {
                    self.start_backup(d);
                }
            }
            if tool_tile(
                ui,
                "\u{e5d4}",
                tr("Enter Recovery"),
                tr("Boot into recovery mode"),
                !busy && normal,
            ) {
                if let Some(d) = dev.clone() {
                    self.start_enter_recovery(d);
                }
            }
            if tool_tile(
                ui,
                "\u{e08a}",
                tr("Exit Recovery"),
                tr("Reboot into iOS / iPadOS"),
                !busy && in_recovery,
            ) {
                if let Some(d) = dev.clone() {
                    self.start_exit_recovery(d);
                }
            }
        });
        ui.add_space(14.0);
        section_label(ui, tr("Guides"));
        tile_grid(ui, |ui| {
            if tool_tile(
                ui,
                "\u{e3d0}",
                tr("DFU Assistant"),
                tr("Timed guide into DFU mode"),
                true,
            ) {
                self.open_dfu_assistant(None);
            }
            if tool_tile(
                ui,
                "\u{e0e6}",
                tr("Recovery & DFU"),
                tr("Step-by-step guides"),
                true,
            ) {
                self.tab = Tab::Flash;
                self.page = FlashPage::Guide;
            }
        });
        ui.add_space(14.0);
        section_label(ui, tr("Folders & log"));
        tile_grid(ui, |ui| {
            if tool_tile(
                ui,
                "\u{e256}",
                tr("Backups"),
                tr("Open the backup folder"),
                true,
            ) {
                self.open_folder(&self.backup_dir());
            }
            if tool_tile(
                ui,
                "\u{e20c}",
                tr("Firmware"),
                tr("Open the firmware folder"),
                true,
            ) {
                self.open_firmware_folder();
            }
            if tool_tile(ui, "\u{e2f2}", tr("Log"), tr("Show the activity log"), true) {
                self.show_log = true;
            }
        });
        ui.add_space(14.0);
        section_label(ui, "Obsidia");
        tile_grid(ui, |ui| {
            if tool_tile(
                ui,
                "\u{e270}",
                tr("Settings"),
                tr("Auto-clean, updates, folders"),
                true,
            ) {
                self.show_settings = true;
            }
            let checking = matches!(self.update, Some(UpdateState::Checking));
            if updater::blocked().is_none()
                && tool_tile(
                    ui,
                    "\u{e036}",
                    tr("Updates"),
                    tr("Check for a new version"),
                    !checking,
                )
            {
                self.update_dismissed = false;
                self.check_for_updates(true);
            }
            if drivers::supported()
                && tool_tile(
                    ui,
                    "\u{e956}",
                    tr("Apple Drivers"),
                    tr("Classic iTunes USB drivers"),
                    !busy,
                )
            {
                self.open_drivers();
            }
            if tool_tile(
                ui,
                icons::INFO,
                tr("About"),
                tr("Version, license, MirraNET"),
                true,
            ) {
                self.show_about = true;
            }
        });

        if !self.missing_tools.is_empty() {
            ui.add_space(16.0);
            self.tools_banner(ui);
        }
    }

    fn tools_banner(&mut self, ui: &mut egui::Ui) {
        theme::surface_frame(Surface::Card)
            .fill(ORANGE.gamma_multiply(0.14))
            .stroke(Stroke::new(1.0, ORANGE.gamma_multiply(0.6)))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new(trf(
                        "\u{e4e0} Required tools missing: {}",
                        &[&self.missing_tools.join(", ")],
                    ))
                        .strong()
                        .color(ORANGE),
                );
                ui.label(tr("Firmware browsing and downloads work, but devices cannot be detected or flashed:"));
                ui.label(RichText::new(device::INSTALL_HINT).monospace());
                if ui.button(tr("Check again")).clicked() {
                    self.missing_tools = device::missing_tools();
                    self.rescan();
                }
            });
        ui.add_space(8.0);
    }

    fn log_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_log;
        let mut folder = false;
        egui::Window::new(tr("Log"))
            .open(&mut open)
            .default_size([760.0, 420.0])
            .resizable(true)
            .collapsible(false)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if ui.button(tr("Copy")).clicked() {
                        ui.ctx().copy_text(self.log.join("\n"));
                    }
                    if ui.button(tr("Clear")).clicked() {
                        self.log.clear();
                    }
                    if ui.button(tr("Log files")).clicked() {
                        folder = true;
                    }
                });
                ui.separator();
                let height = ui.text_style_height(&egui::TextStyle::Monospace);
                egui::ScrollArea::both()
                    .stick_to_bottom(true)
                    .auto_shrink([false, false])
                    .show_rows(ui, height, self.log.len(), |ui, rows| {
                        for line in &self.log[rows] {
                            let text = RichText::new(line).monospace().size(12.0);
                            ui.add(egui::Label::new(text).extend());
                        }
                    });
            });
        self.show_log = open;
        if folder {
            match firmware::log_dir() {
                Ok(dir) => self.open_folder(&dir),
                Err(e) => self.warn(format!("{e:#}")),
            }
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.show(ui);
    }
}

impl App {
    fn show(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.process_messages();
        self.guard_window(&ctx);
        self.maybe_scan();
        self.auto_clean();
        self.handle_dropped_files(&ctx);
        ctx.request_repaint_after(Duration::from_millis(if self.busy() { 250 } else { 1000 }));

        theme::paint_backdrop(ui);
        let outer = |l: i8, r: i8, t: i8, b: i8| {
            egui::Frame::NONE.inner_margin(egui::Margin {
                left: l,
                right: r,
                top: t,
                bottom: b,
            })
        };

        egui::Panel::top("header")
            .show_separator_line(false)
            .frame(outer(16, 16, 10, 6))
            .show(ui, |ui| self.header(ui));

        if matches!(
            self.apple_service,
            Some(device::ServiceState::Missing | device::ServiceState::Stopped)
        ) {
            egui::Panel::top("service_bar")
                .show_separator_line(false)
                .frame(outer(12, 12, 0, 6))
                .show(ui, |ui| self.service_bar(ui));
        }

        if self.show_update_bar() {
            egui::Panel::top("update_bar")
                .show_separator_line(false)
                .frame(outer(12, 12, 0, 6))
                .show(ui, |ui| self.update_bar(ui));
        }

        egui::Panel::bottom("status")
            .show_separator_line(false)
            .frame(outer(18, 18, 2, 8))
            .show(ui, |ui| self.status_bar(ui));

        match self.tab {
            Tab::Flash => {
                egui::Panel::left("sidebar")
                    .resizable(false)
                    .show_separator_line(false)
                    .exact_size(220.0)
                    .frame(outer(10, 4, 4, 4))
                    .show(ui, |ui| self.sidebar(ui));

                egui::Panel::right("device_side")
                    .resizable(false)
                    .show_separator_line(false)
                    .exact_size(300.0)
                    .frame(outer(4, 12, 4, 4))
                    .show(ui, |ui| {
                        theme::surface_fill(ui, Surface::Layer, |ui| self.device_side_panel(ui))
                    });

                egui::CentralPanel::no_frame().show(ui, |ui| {
                    outer(4, 4, 4, 4).show(ui, |ui| {
                        theme::surface_fill(ui, Surface::Layer, |ui| {
                            if !self.missing_tools.is_empty() {
                                self.tools_banner(ui);
                            }
                            match self.page {
                                FlashPage::SmartFlash => self.smart_flash_page(ui),
                                FlashPage::FirmwareDownload => self.firmware_download_page(ui),
                                FlashPage::LocalFirmware => self.local_firmware_page(ui),
                                FlashPage::Guide => self.guide_page(ui),
                            }
                        })
                    });
                });
            }
            Tab::Device => {
                egui::Panel::left("device_sidebar")
                    .resizable(false)
                    .show_separator_line(false)
                    .exact_size(220.0)
                    .frame(outer(10, 4, 4, 4))
                    .show(ui, |ui| self.device_sidebar(ui));
                egui::CentralPanel::no_frame().show(ui, |ui| {
                    outer(4, 12, 4, 4).show(ui, |ui| {
                        theme::surface_fill(ui, Surface::Layer, |ui| self.device_content(ui))
                    });
                });
            }
            Tab::Toolbox => {
                egui::CentralPanel::no_frame().show(ui, |ui| {
                    outer(12, 12, 4, 4).show(ui, |ui| {
                        theme::surface_fill(ui, Surface::Layer, |ui| {
                            egui::ScrollArea::vertical().show(ui, |ui| self.toolbox_tab(ui));
                        })
                    });
                });
            }
        }

        self.log_window(&ctx);
        self.release_notes_window(&ctx);
        self.settings_window(&ctx);
        self.dfu_window(&ctx);
        self.about_window(&ctx);
        self.downloads_window(&ctx);
        self.drivers_window(&ctx);
        self.flash_dialog(&ctx);
        self.backup_dialogs(&ctx);
        self.apps_dialog(&ctx);
        self.delete_firmware_dialog(&ctx);
        self.failure_dialog(&ctx);
        self.leaving_dialog(&ctx);
    }
}

/// Selector-bar style tab: plain text, accent pill under the active tab.
fn tab_button(ui: &mut egui::Ui, label: &str, active: bool) -> egui::Response {
    let text = if active {
        theme::title(label, 15.0)
    } else {
        RichText::new(label)
            .size(15.0)
            .color(Color32::from_gray(200))
    };
    let resp = ui.add(
        egui::Button::new(text)
            .fill(Color32::TRANSPARENT)
            .stroke(Stroke::NONE)
            .corner_radius(4)
            .min_size(egui::vec2(84.0, 36.0)),
    );
    if active {
        let r = resp.rect;
        let pill = egui::Rect::from_center_size(
            egui::pos2(r.center().x, r.bottom() - 2.0),
            egui::vec2(18.0, 3.0),
        );
        ui.painter().rect_filled(pill, 1.5, ACCENT);
    }
    resp
}

/// Navigation item: `label` is "icon  text". The active item is tinted and
/// marked on the left.
fn nav_button(ui: &mut egui::Ui, label: &str, active: bool) -> egui::Response {
    let (icon, text) = label.split_once("  ").unwrap_or(("", label));
    let (rect, resp) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 36.0), egui::Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::Button, ui.is_enabled(), active, text)
    });
    let hovered = resp.hovered();
    let p = ui.painter();
    if active || hovered {
        p.rect_filled(
            rect,
            theme::RADIUS,
            if active {
                ACCENT.gamma_multiply(0.12)
            } else {
                Color32::from_white_alpha(8)
            },
        );
    }
    focus_ring(ui, &resp, theme::RADIUS);
    if active {
        let bar = egui::Rect::from_center_size(
            egui::pos2(rect.left() + 1.5, rect.center().y),
            egui::vec2(3.0, 16.0),
        );
        p.rect_filled(bar, 1.5, ACCENT);
    }
    p.text(
        egui::pos2(rect.left() + 24.0, rect.center().y),
        egui::Align2::CENTER_CENTER,
        icon,
        egui::FontId::proportional(17.0),
        if active { ACCENT } else { theme::TEXT_WEAK },
    );
    p.text(
        egui::pos2(rect.left() + 44.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        text,
        egui::FontId::proportional(14.0),
        theme::TEXT,
    );
    resp
}

/// Outline for custom-painted controls with keyboard focus.
fn focus_ring(ui: &egui::Ui, resp: &egui::Response, radius: u8) {
    if resp.has_focus() {
        ui.painter().rect_stroke(
            resp.rect,
            radius,
            Stroke::new(1.5, ACCENT),
            egui::StrokeKind::Inside,
        );
    }
}

/// Small tinted label, e.g. for a status. A leading "●" is drawn as text.
fn pill(ui: &mut egui::Ui, text: &str, color: Color32) -> egui::Response {
    let galley =
        ui.painter()
            .layout_no_wrap(text.to_string(), egui::FontId::proportional(12.0), color);
    let (rect, resp) =
        ui.allocate_exact_size(galley.size() + egui::vec2(16.0, 6.0), egui::Sense::hover());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, text));
    ui.painter()
        .rect_filled(rect, rect.height() / 2.0, color.gamma_multiply(0.14));
    ui.painter()
        .galley(rect.center() - galley.size() / 2.0, galley, color);
    resp
}

fn table_header(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(12.0).weak());
}

fn os_name(dev: &Device) -> &'static str {
    if dev.kind() == "iPad" {
        "iPadOS"
    } else {
        "iOS"
    }
}

/// Key/value list with the values on the right and hairlines in between.
fn info_rows(ui: &mut egui::Ui, rows: &[(&str, String)]) {
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        for (i, (key, value)) in rows.iter().enumerate() {
            let row = ui.horizontal(|ui| {
                ui.label(RichText::new(*key).weak());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(value).truncate());
                });
            });
            if i > 0 {
                let r = row.response.rect;
                ui.painter().hline(
                    r.x_range(),
                    r.top(),
                    Stroke::new(1.0, Color32::from_white_alpha(9)),
                );
            }
        }
    });
}

/// Radio option as a card with a title and an explanation. Returns true when
/// it was clicked.
fn option_card(ui: &mut egui::Ui, selected: bool, title: &str, text: &str) -> bool {
    let width = ui.available_width();
    let text_width = width - 50.0;
    let title_g = ui.painter().layout(
        title.to_string(),
        egui::FontId::proportional(14.0),
        theme::TEXT,
        text_width,
    );
    let text_g = ui.painter().layout(
        text.to_string(),
        egui::FontId::proportional(12.0),
        theme::TEXT_WEAK,
        text_width,
    );
    let height = title_g.size().y + text_g.size().y + 22.0;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::RadioButton, ui.is_enabled(), selected, title)
    });
    let (fill, stroke) = if selected {
        (ACCENT.gamma_multiply(0.10), ACCENT.gamma_multiply(0.65))
    } else if resp.hovered() {
        (Color32::from_white_alpha(10), Color32::from_white_alpha(30))
    } else {
        (Color32::from_white_alpha(5), Color32::from_white_alpha(14))
    };
    let p = ui.painter();
    p.rect(
        rect,
        theme::RADIUS,
        fill,
        Stroke::new(1.0, stroke),
        egui::StrokeKind::Inside,
    );
    let dot = egui::pos2(
        rect.left() + 21.0,
        rect.top() + 10.0 + title_g.size().y / 2.0,
    );
    if selected {
        p.circle_stroke(dot, 7.0, Stroke::new(1.5, ACCENT));
        p.circle_filled(dot, 3.5, ACCENT);
    } else {
        p.circle_stroke(dot, 7.0, Stroke::new(1.5, theme::TEXT_WEAK));
    }
    let pos = rect.left_top() + egui::vec2(38.0, 10.0);
    let title_h = title_g.size().y;
    p.galley(pos, title_g, theme::TEXT);
    p.galley(
        pos + egui::vec2(0.0, title_h + 2.0),
        text_g,
        theme::TEXT_WEAK,
    );
    focus_ring(ui, &resp, theme::RADIUS);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}

/// A text with a button at the right. If there is not enough room, the text is
/// shortened.
fn label_and_button(ui: &mut egui::Ui, text: RichText, button: impl FnOnce(&mut egui::Ui)) {
    let size = egui::vec2(ui.available_width(), ui.spacing().interact_size.y);
    let layout = egui::Layout::right_to_left(egui::Align::Center);
    ui.allocate_ui_with_layout(size, layout, |ui| {
        button(ui);
        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
            ui.add(egui::Label::new(text).truncate());
        });
    });
}

/// Card inside `ui.columns`, whose justified layout would stretch the text.
fn column_card(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
        theme::surface(ui, Surface::Card, |ui| {
            ui.set_width(ui.available_width());
            add(ui);
        });
    });
}

fn link(ui: &mut egui::Ui, text: &str, url: &str) {
    let resp = ui
        .add(
            egui::Label::new(RichText::new(text).small().color(ACCENT)).sense(egui::Sense::click()),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(url);
    if resp.clicked() {
        ui.ctx().open_url(egui::OpenUrl::new_tab(url));
    }
}

fn section_label(ui: &mut egui::Ui, text: &str) {
    ui.add_space(4.0);
    ui.label(theme::title(text, 12.0).color(theme::TEXT_WEAK));
    ui.add_space(2.0);
}

fn page_title(ui: &mut egui::Ui, title: &str, subtitle: &str) {
    ui.label(theme::title(title, 22.0));
    ui.label(RichText::new(subtitle).weak());
    ui.add_space(14.0);
}

fn empty_state(ui: &mut egui::Ui, icon: &str, title: &str, text: &str, error: Option<&str>) {
    ui.vertical_centered(|ui| {
        ui.add_space(ui.available_height() * 0.2);
        ui.label(RichText::new(icon).size(46.0).weak());
        ui.add_space(6.0);
        ui.label(theme::title(title, 17.0));
        ui.label(RichText::new(text).weak());
        if let Some(e) = error {
            ui.add_space(8.0);
            ui.label(RichText::new(e).color(RED).small());
        }
    });
}

const TILE_GAP: f32 = 12.0;

/// Wrapping grid for [`tool_tile`]s, which share the full width.
fn tile_grid(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(TILE_GAP, TILE_GAP);
        add(ui);
    });
}

/// Large clickable tile inside a [`tile_grid`]. Returns true when clicked.
fn tool_tile(ui: &mut egui::Ui, icon: &str, title: &str, text: &str, enabled: bool) -> bool {
    const PAD: f32 = 14.0;
    const ICON: f32 = 40.0;
    let total = ui.max_rect().width();
    let columns = ((total + TILE_GAP) / (270.0 + TILE_GAP))
        .floor()
        .clamp(1.0, 3.0);
    let width = ((total - (columns - 1.0) * TILE_GAP) / columns).floor() - 1.0;
    let (rect, resp) = ui.allocate_exact_size(
        egui::vec2(width, 72.0),
        if enabled {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        },
    );
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, title));
    let hovered = enabled && resp.hovered();
    let p = ui.painter();
    p.rect(
        rect,
        theme::RADIUS_CARD,
        Color32::from_white_alpha(if hovered { 14 } else { 6 }),
        Stroke::new(
            1.0,
            Color32::from_white_alpha(if hovered { 36 } else { 12 }),
        ),
        egui::StrokeKind::Inside,
    );
    let fade = if enabled { 1.0 } else { 0.4 };
    let icon_color = if enabled { ACCENT } else { theme::TEXT_WEAK };
    let icon_rect = egui::Rect::from_min_size(
        egui::pos2(rect.left() + PAD, rect.center().y - ICON / 2.0),
        egui::vec2(ICON, ICON),
    );
    p.rect_filled(
        icon_rect,
        theme::RADIUS,
        icon_color.gamma_multiply(0.12 * fade),
    );
    p.text(
        icon_rect.center(),
        egui::Align2::CENTER_CENTER,
        icon,
        egui::FontId::proportional(22.0),
        icon_color.gamma_multiply(fade),
    );
    let left = icon_rect.right() + 12.0;
    let line = |text: &str, size: f32, color: Color32| {
        let mut job = egui::text::LayoutJob::simple_singleline(
            text.to_string(),
            egui::FontId::proportional(size),
            color.gamma_multiply(fade),
        );
        job.wrap = egui::text::TextWrapping::truncate_at_width(rect.right() - PAD - left);
        ui.painter().layout_job(job)
    };
    let title_g = line(title, 14.5, theme::TEXT);
    let text_g = line(text, 12.0, theme::TEXT_WEAK);
    let top = rect.center().y - (title_g.size().y + 2.0 + text_g.size().y) / 2.0;
    let title_h = title_g.size().y;
    let truncated = text_g.elided;
    p.galley(egui::pos2(left, top), title_g, theme::TEXT);
    p.galley(
        egui::pos2(left, top + title_h + 2.0),
        text_g,
        theme::TEXT_WEAK,
    );
    focus_ring(ui, &resp, theme::RADIUS_CARD);
    let resp = if truncated {
        resp.on_hover_text(text)
    } else {
        resp
    };
    enabled
        && resp
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .clicked()
}

/// Draw a stylized iPhone / iPad of the given height.
fn device_picture(ui: &mut egui::Ui, kind: &str, height: f32, screen_on: bool) {
    let is_ipad = kind == "iPad";
    let width = if is_ipad {
        height * 0.74
    } else {
        height * 0.49
    };
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let p = ui.painter();
    let radius = width * if is_ipad { 0.08 } else { 0.16 };

    // Soft shadow, body and frame.
    p.rect_filled(
        rect.translate(egui::vec2(0.0, 6.0)).expand(2.0),
        radius + 2.0,
        Color32::from_black_alpha(70),
    );
    p.rect(
        rect,
        radius,
        Color32::from_rgb(0x14, 0x16, 0x1b),
        Stroke::new(2.0, Color32::from_rgb(0x5a, 0x61, 0x6e)),
        egui::StrokeKind::Inside,
    );

    // Screen with a gentle gradient.
    let bezel = width * if is_ipad { 0.05 } else { 0.06 };
    let screen = rect.shrink(bezel);
    let (top, bottom) = if screen_on {
        (
            Color32::from_rgb(0x2a, 0x4f, 0x8a),
            Color32::from_rgb(0x12, 0x1c, 0x30),
        )
    } else {
        (
            Color32::from_rgb(0x1c, 0x1f, 0x26),
            Color32::from_rgb(0x0c, 0x0d, 0x10),
        )
    };
    let mut mesh = egui::epaint::Mesh::default();
    mesh.colored_vertex(screen.left_top(), top);
    mesh.colored_vertex(screen.right_top(), top);
    mesh.colored_vertex(screen.right_bottom(), bottom);
    mesh.colored_vertex(screen.left_bottom(), bottom);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    // Clip the square gradient to the rounded screen by drawing it first and
    // re-stroking the rounded corners in body color.
    p.add(mesh);
    p.rect_stroke(
        screen.expand(bezel * 0.5),
        radius - bezel * 0.5,
        Stroke::new(bezel, Color32::from_rgb(0x14, 0x16, 0x1b)),
        egui::StrokeKind::Middle,
    );

    // Dynamic Island for iPhones.
    if !is_ipad {
        let island = egui::Rect::from_center_size(
            egui::pos2(screen.center().x, screen.top() + width * 0.07),
            egui::vec2(width * 0.3, width * 0.08),
        );
        p.rect_filled(island, width * 0.04, Color32::BLACK);
    }

    // top edge highlight
    p.line_segment(
        [
            rect.left_top() + egui::vec2(radius, 1.5),
            rect.right_top() + egui::vec2(-radius, 1.5),
        ],
        Stroke::new(1.0, Color32::from_white_alpha(70)),
    );
}

fn mode_badge(ui: &mut egui::Ui, mode: &Mode) {
    let color = match mode {
        Mode::Normal => GREEN,
        Mode::Recovery => ORANGE,
        Mode::Dfu => RED,
        Mode::Other(_) => theme::TEXT_WEAK,
    };
    pill(ui, &format!("● {}", trf("{} Mode", &[mode])), color);
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Where firmware is stored. The folder may be missing.
fn firmware_folder(settings: &Settings) -> PathBuf {
    let custom = settings.firmware_dir.clone();
    custom.unwrap_or_else(firmware::default_firmware_dir)
}

/// Downloads Apple's installer and unpacks the driver package, checking the
/// signature of both.
fn fetch_driver(cancel: &AtomicBool, report: &job::Report) -> anyhow::Result<drivers::Sealed> {
    let text = tr("Downloading the iTunes installer from apple.com ...");
    report.status(text);
    let mut last = None;
    let installer = drivers::download_installer(cancel, |done, total| {
        let percent = (done * 100).checked_div(total);
        if percent != last {
            last = percent;
            report.progress(text, percent.map(|p| p as f32));
        }
    })?;
    report.log(format!("Installer verified: {}", installer.display()));
    report.status(tr("Unpacking the driver package ..."));
    let msi = drivers::extract_driver(&installer)?;
    crate::download::check(cancel)?;
    Ok(msi)
}

enum FolderAction {
    Changed,
    /// The folder that was chosen can't be used.
    Refused(String),
    Open(PathBuf),
}

/// Shows a folder with buttons to change, reset and open it.
fn folder_setting(
    ui: &mut egui::Ui,
    title: &str,
    custom: &mut Option<PathBuf>,
    default: impl FnOnce() -> PathBuf,
    synced: &str,
) -> Option<FolderAction> {
    let current = custom.clone().unwrap_or_else(default);
    ui.label(RichText::new(current.display().to_string()).small());
    if firmware::is_cloud_synced(&current) {
        ui.label(RichText::new(synced).color(ORANGE).small());
    }
    let mut action = None;
    ui.horizontal(|ui| {
        if ui.button(tr("Change ...")).clicked() {
            let chosen = rfd::FileDialog::new()
                .set_title(title)
                .set_directory(&current)
                .pick_folder();
            if let Some(dir) = chosen {
                action = Some(match firmware::check_writable(&dir) {
                    Ok(()) => {
                        *custom = Some(dir);
                        FolderAction::Changed
                    }
                    Err(e) => FolderAction::Refused(format!("{e:#}")),
                });
            }
        }
        if custom.is_some() && ui.button(tr("Reset to default")).clicked() {
            *custom = None;
            action = Some(FolderAction::Changed);
        }
        if ui.button(tr("Open")).clicked() {
            action = Some(FolderAction::Open(current.clone()));
        }
    });
    action
}

fn steps(ui: &mut egui::Ui, steps: &[&'static str]) {
    for (i, step) in steps.iter().enumerate() {
        ui.horizontal_top(|ui| {
            let (rect, _) = ui.allocate_exact_size(egui::vec2(22.0, 22.0), egui::Sense::hover());
            ui.painter()
                .circle_filled(rect.center(), 11.0, ACCENT.gamma_multiply(0.14));
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                (i + 1).to_string(),
                egui::FontId::proportional(12.0),
                ACCENT,
            );
            ui.add(egui::Label::new(tr(step)).wrap());
        });
        ui.add_space(4.0);
    }
}

/// Large instruction with countdown for the DFU assistant.
fn big_step(ui: &mut egui::Ui, text: &str, hint: Option<&str>, seconds_left: f32, progress: f32) {
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.set_width(430.0);
            ui.add(egui::Label::new(theme::title(text, 20.0)).wrap());
            if let Some(h) = hint {
                ui.label(RichText::new(h).weak());
            }
        });
        if seconds_left > 0.0 {
            ui.label(
                RichText::new(format!("{seconds_left:.0}"))
                    .size(40.0)
                    .strong()
                    .color(ACCENT),
            );
        }
    });
    ui.add_space(6.0);
    ui.add(
        egui::ProgressBar::new(progress.clamp(0.0, 1.0))
            .desired_height(6.0)
            .fill(ACCENT),
    );
}

/// Compact list of all assistant steps; the current one is highlighted.
fn steps_overview(ui: &mut egui::Ui, timeline: &[crate::guides::Phase], current: Option<usize>) {
    for (i, phase) in timeline.iter().enumerate() {
        let (marker, color) = match current {
            Some(c) if i < c => ("\u{e182}", GREEN),
            Some(c) if i == c => ("\u{e3d0}", ACCENT),
            _ => ("•", Color32::from_gray(140)),
        };
        ui.horizontal(|ui| {
            ui.label(RichText::new(marker).color(color));
            let duration = if phase.secs < 3.0 {
                tr("quick").to_string()
            } else {
                format!("{:.0} s", phase.secs)
            };
            let text = format!("{}  ({duration})", tr(phase.text));
            let text = if current == Some(i) {
                RichText::new(text).strong()
            } else {
                RichText::new(text).weak()
            };
            ui.label(text);
        });
    }
}

/// Card at the bottom of the sidebar that marks Obsidia as a MirraNET
/// open-source project.
fn project_card(ui: &mut egui::Ui) {
    ui.horizontal(|ui| {
        ui.add_space(4.0);
        ui.label(RichText::new(icons::SEAL_CHECK).color(GREEN).size(16.0));
        ui.label(RichText::new(tr("Open source")).weak())
            .on_hover_text(tr(
                "Free software by the MirraNET organization, MIT licensed.",
            ));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            for (icon, hint, url) in [
                (icons::GLOBE, "MirraNET.de", MIRRANET_URL),
                (icons::GITHUB_LOGO, tr("View on GitHub"), GITHUB_URL),
            ] {
                if header_button(ui, icon, hint).clicked() {
                    ui.ctx().open_url(egui::OpenUrl::new_tab(url));
                }
            }
        });
    });
}

/// Square icon button for the header toolbar.
fn header_button(ui: &mut egui::Ui, icon: &str, tooltip: &str) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(icon).size(17.0))
            .frame_when_inactive(false)
            .min_size(egui::vec2(34.0, 32.0)),
    )
    .on_hover_text(tooltip)
}

fn battery_card(ui: &mut egui::Ui, battery: Option<&diagnostics::Battery>) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(tr("\u{e0c0}  Battery")).strong());
        if let Some(b) = battery {
            if b.charging == Some(true) {
                ui.label(RichText::new(tr("\u{e0ba} Charging")).small().color(GREEN));
            } else if b.external_power == Some(true) {
                ui.label(RichText::new(tr("Connected to power")).small().weak());
            }
        }
    });
    ui.add_space(8.0);
    let Some(b) = battery else {
        ui.label(RichText::new(tr("The device did not report battery details.")).weak());
        return;
    };
    if let Some(health) = b.health() {
        let color = if health >= 80.0 {
            GREEN
        } else if health >= 70.0 {
            ORANGE
        } else {
            RED
        };
        ui.horizontal(|ui| {
            ui.label(theme::title(format!("{health:.0} %"), 30.0).color(color));
            ui.vertical(|ui| {
                ui.add_space(6.0);
                ui.label(RichText::new(tr("Maximum capacity")).weak());
                let verdict = if health >= 80.0 {
                    tr("Good condition")
                } else if health >= 70.0 {
                    tr("Worn - replacement recommended soon")
                } else {
                    tr("Replacement recommended")
                };
                ui.label(RichText::new(verdict).small().color(color));
            });
        });
        ui.add(
            egui::ProgressBar::new(health / 100.0)
                .desired_height(6.0)
                .fill(color),
        );
        ui.add_space(8.0);
    }
    let mut rows = Vec::new();
    let mut row = |k: &'static str, v: String| rows.push((k, v));
    if let Some(c) = b.cycles {
        row(tr("Charge cycles"), c.to_string());
    }
    match (b.full_capacity, b.design_capacity) {
        (Some(f), Some(d)) => row(tr("Capacity"), trf("{} of {} mAh", &[&f, &d])),
        (None, Some(d)) => row(tr("Design capacity"), format!("{d} mAh")),
        _ => {}
    }
    if let Some(l) = b.level {
        row(tr("Charge level"), format!("{l} %"));
    }
    if let Some(t) = b.temperature {
        row(tr("Temperature"), format!("{t:.1} °C"));
    }
    if let Some(v) = b.voltage {
        row(tr("Voltage"), format!("{v:.2} V"));
    }
    if let Some(sn) = &b.serial {
        row(tr("Battery serial"), sn.clone());
    }
    info_rows(ui, &rows);
    ui.add_space(6.0);
    ui.label(
        RichText::new(tr(
            "Measured by the battery itself; the value in iOS Settings can differ slightly.",
        ))
        .small()
        .weak(),
    );
}

fn hardware_card(ui: &mut egui::Ui, report: &Report) {
    ui.horizontal(|ui| ui.label(RichText::new(tr("\u{e610}  Hardware")).strong()));
    ui.add_space(8.0);
    if let (Some(total), Some(free)) = (report.storage_total, report.storage_free) {
        let used = total.saturating_sub(free);
        ui.horizontal(|ui| {
            ui.label(RichText::new(tr("Storage")).weak());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(trf(
                    "{} used of {}",
                    &[&HumanBytes(used), &HumanBytes(total)],
                ));
            });
        });
        ui.add(
            egui::ProgressBar::new(used as f32 / total.max(1) as f32)
                .desired_height(6.0)
                .fill(ACCENT),
        );
        ui.add_space(8.0);
    }
    let rows: Vec<_> = report
        .hardware
        .iter()
        .map(|(k, v)| (tr(k), v.clone()))
        .collect();
    info_rows(ui, &rows);
}

/// "4:05" or "1:02:03".
fn format_duration(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}
