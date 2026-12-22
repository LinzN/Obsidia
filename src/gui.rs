//! Desktop GUI built with egui.

mod device_pages;

use crate::device::{self, Device, Mode};
use crate::diagnostics::{self, Report};
use crate::drivers;
use crate::firmware::{self, CatalogEntry, DeviceInfo, Firmware, Progress};
use crate::guides::Family;
use crate::i18n::{tr, trf};
use crate::icons;
use crate::media;
use crate::settings::Settings;
use crate::theme::{self, Surface, ACCENT, DANGER, GREEN, ORANGE, RED};
use crate::updater::{self, Update};
use device_pages::DevicePage;
use eframe::egui::{self, Color32, RichText, Stroke};
use egui_extras::{Column, TableBuilder};
use indicatif::HumanBytes;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

const SCAN_INTERVAL: Duration = Duration::from_millis(1500);
const LOG_LIMIT: usize = 5000;
const MIRRANET_URL: &str = "https://mirranet.de";
const GITHUB_URL: &str = "https://github.com/LinzN/obsidia";
const ICON_PNG: &[u8] = include_bytes!("../assets/icon-256.png");

pub fn run() -> anyhow::Result<()> {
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

fn load_logo(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let icon = eframe::icon_data::from_png_bytes(ICON_PNG).ok()?;
    let image = egui::ColorImage::from_rgba_unmultiplied(
        [icon.width as usize, icon.height as usize],
        &icon.rgba,
    );
    Some(ctx.load_texture("obsidia-logo", image, egui::TextureOptions::LINEAR))
}

enum Msg {
    Devices(Result<Vec<Device>, String>),
    Catalog(Result<Vec<CatalogEntry>, String>),
    Firmwares(String, Result<DeviceInfo, String>),
    DlProgress(String, Progress),
    DlDone(String, Result<PathBuf, String>),
    Log(String),
    JobStatus(String),
    JobDone(Result<String, String>),
    UpdateChecked(Result<Option<Update>, String>, bool),
    UpdateProgress(u64, u64),
    UpdateDownloaded(Result<PathBuf, String>),
    DriverStatus(drivers::Status),
    LocalFirmwareChanged,
    AppleService(Option<device::ServiceState>),
    Diagnostics(String, Result<Report, String>),
    FindMy(String, Option<bool>),
    Backups(Vec<crate::backup::BackupInfo>),
    Encryption(String, Option<bool>),
    Apps(String, Result<Vec<crate::apps::App>, String>),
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
    result: Result<PathBuf, String>,
}

#[derive(PartialEq, Clone, Copy)]
enum JobKind {
    Flash,
    Other,
}

struct Job {
    kind: JobKind,
    title: String,
    status: String,
    percent: Option<f32>,
    started: Instant,
}

#[derive(Clone)]
enum FlashSource {
    Firmware(Firmware),
    Local(PathBuf),
}

struct FlashRequest {
    device: Device,
    source: FlashSource,
    label: String,
    erase: bool,
    /// Other connected devices the same firmware fits, and whether to
    /// flash them as well (one after another).
    others: Vec<(Device, bool)>,
}

/// Full-size progress / result view shown in place of the firmware list.
struct FlashView {
    label: String,
    result: Option<Result<String, String>>,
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

/// What the Flash button will install.
#[derive(Clone, PartialEq)]
enum Selection {
    Firmware(String), // firmware URL
    Local(PathBuf),
}

struct App {
    logo: Option<egui::TextureHandle>,
    out: Out,
    rx: Receiver<Msg>,

    tab: Tab,
    page: FlashPage,

    missing_tools: Vec<&'static str>,
    devices: Vec<Device>,
    selected_device: Option<String>,
    scanning: bool,
    last_scan: Option<Instant>,
    scan_error: Option<String>,

    catalog: Option<Load<Vec<CatalogEntry>>>,
    browse: Option<CatalogEntry>,
    search: String,
    firmwares: HashMap<String, Load<DeviceInfo>>,
    show_unsigned: bool,
    downloads: HashMap<String, Download>,
    finished_downloads: Vec<FinishedDownload>,
    show_downloads: bool,
    local_files: Vec<firmware::LocalFirmware>,
    clean_pending: bool,

    selection: Option<Selection>,
    erase: bool,

    job: Option<Job>,
    flash_view: Option<FlashView>,
    log: Vec<String>,
    show_log: bool,
    pending_flash: Option<FlashRequest>,
    notice: Option<(String, bool)>,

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
    /// "Find My" state per device key (None while it is being read).
    find_my: HashMap<String, Option<bool>>,
    device_page: DevicePage,
    backups: Option<Vec<crate::backup::BackupInfo>>,
    backups_loading: bool,
    backup_restore: Option<device_pages::RestoreDialog>,
    confirm_delete_backup: Option<crate::backup::BackupInfo>,
    encryption: HashMap<String, Option<bool>>,
    enc_dialog: Option<device_pages::EncryptionDialog>,
    apps: HashMap<String, device_pages::AppsState>,
    apps_filter: String,
    confirm_uninstall: Option<crate::apps::App>,
    console: Option<device_pages::Console>,
}

impl App {
    fn new(ctx: &egui::Context) -> Self {
        theme::apply(ctx);
        let settings = Settings::load();
        crate::i18n::set_language(&settings.language);
        firmware::set_firmware_dir(settings.firmware_dir.clone());
        let (tx, rx) = channel();
        let mut app = Self {
            logo: load_logo(ctx),
            out: Out {
                tx,
                ctx: ctx.clone(),
            },
            rx,
            tab: Tab::Flash,
            page: FlashPage::SmartFlash,
            missing_tools: device::missing_tools(),
            devices: Vec::new(),
            selected_device: None,
            scanning: false,
            last_scan: None,
            scan_error: None,
            catalog: None,
            browse: None,
            search: String::new(),
            firmwares: HashMap::new(),
            show_unsigned: false,
            downloads: HashMap::new(),
            finished_downloads: Vec::new(),
            show_downloads: false,
            local_files: Vec::new(),
            clean_pending: false,
            selection: None,
            erase: true,
            job: None,
            flash_view: None,
            log: vec![format!("Obsidia {} started", env!("CARGO_PKG_VERSION"))],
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
        };
        if updater::auto_check_enabled() && app.settings.check_updates {
            app.check_for_updates(false);
        }
        app.refresh_local_files();
        app.check_apple_service();
        app.spawn(|out| {
            let moved = firmware::migrate_user_firmware();
            if moved > 0 {
                out.send(Msg::Log(format!(
                    "Moved {moved} firmware file(s) to {}",
                    firmware::default_firmware_dir().display()
                )));
                out.send(Msg::LocalFirmwareChanged);
            }
        });
        app
    }

    fn spawn(&self, f: impl FnOnce(Out) + Send + 'static) {
        let out = self.out.clone();
        std::thread::spawn(move || f(out));
    }

    fn log(&mut self, line: impl Into<String>) {
        self.log.push(line.into());
        if self.log.len() > LOG_LIMIT {
            self.log.drain(..self.log.len() - LOG_LIMIT);
        }
    }

    fn device(&self) -> Option<&Device> {
        let key = self.selected_device.as_deref()?;
        self.devices.iter().find(|d| d.key() == key)
    }

    fn device_product(&self) -> Option<String> {
        self.device()
            .map(|d| d.product.clone())
            .filter(|p| p != "?")
    }

    fn model_name(&self, product: &str) -> Option<&str> {
        match self.firmwares.get(product) {
            Some(Load::Ready(info)) => Some(&info.name),
            _ => None,
        }
    }

    fn busy(&self) -> bool {
        self.job.is_some()
    }

    fn refresh_local_files(&mut self) {
        self.local_files = firmware::local_firmware();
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
    }

    fn local_status(&self, file: &firmware::LocalFirmware) -> LocalStatus {
        let (Some(product), Some(build)) = (&file.product, &file.buildid) else {
            return LocalStatus::Unknown;
        };
        match self.firmwares.get(product) {
            Some(Load::Ready(info)) => match info.firmwares.iter().find(|f| &f.buildid == build) {
                Some(fw) if fw.signed => LocalStatus::Signed,
                Some(_) => LocalStatus::Expired,
                None => LocalStatus::Unknown,
            },
            Some(Load::Loading) | None => LocalStatus::Checking,
            Some(Load::Failed(_)) => LocalStatus::Unknown,
        }
    }

    /// Delete downloaded firmware that Apple no longer signs. Files that are
    /// selected for flashing or in use by a running job are kept.
    fn remove_expired(&mut self, reason: &str) -> usize {
        if self.busy() {
            return 0;
        }
        let expired: Vec<PathBuf> = self
            .local_files
            .iter()
            .filter(|f| self.local_status(f) == LocalStatus::Expired)
            .filter(|f| self.selection != Some(Selection::Local(f.path.clone())))
            .map(|f| f.path.clone())
            .collect();
        let mut removed = 0;
        for path in expired {
            match firmware::delete_local(&path) {
                Ok(()) => {
                    removed += 1;
                    self.log(format!(
                        "{reason}: removed {} (no longer signed)",
                        path.display()
                    ));
                }
                Err(e) => self.log(format!("Could not delete {}: {e}", path.display())),
            }
        }
        if removed > 0 {
            self.local_files = firmware::local_firmware();
        }
        removed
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
        self.remove_expired(tr("Auto-clean"));
    }

    fn process_messages(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Devices(res) => {
                    self.scanning = false;
                    self.last_scan = Some(Instant::now());
                    match res {
                        Ok(devs) => {
                            self.scan_error = None;
                            for d in &devs {
                                if !self.devices.iter().any(|o| o.key() == d.key()) {
                                    self.log(format!(
                                        "Connected: {} {} [{}]",
                                        d.kind(),
                                        d.product,
                                        d.mode
                                    ));
                                }
                            }
                            let gone: Vec<String> = self
                                .devices
                                .iter()
                                .filter(|o| !devs.iter().any(|d| d.key() == o.key()))
                                .map(|o| format!("Disconnected: {} {}", o.kind(), o.product))
                                .collect();
                            for g in gone {
                                self.log(g);
                            }
                            self.devices = devs;
                            if self.device().is_none() {
                                self.selected_device =
                                    self.devices.first().map(|d| d.key().to_string());
                            }
                        }
                        Err(e) => self.scan_error = Some(e),
                    }
                }
                Msg::Catalog(res) => {
                    self.catalog = Some(match res {
                        Ok(c) => Load::Ready(c),
                        Err(e) => Load::Failed(e),
                    })
                }
                Msg::Firmwares(product, res) => {
                    let state = match res {
                        Ok(info) => Load::Ready(info),
                        Err(e) => {
                            self.log(format!("Firmware list for {product} failed: {e}"));
                            Load::Failed(e)
                        }
                    };
                    self.firmwares.insert(product.clone(), state);
                    self.clean_pending = true;
                    self.prefetch(&product);
                }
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
                Msg::DlDone(url, res) => {
                    let label = self
                        .downloads
                        .remove(&url)
                        .map(|d| d.label)
                        .unwrap_or_default();
                    match &res {
                        Ok(path) => self.log(format!("Download complete: {}", path.display())),
                        Err(e) => self.log(format!("Download failed: {e}")),
                    }
                    self.finished_downloads
                        .insert(0, FinishedDownload { label, result: res });
                    self.finished_downloads.truncate(5);
                    self.refresh_local_files();
                }
                Msg::Log(line) => {
                    if let Some(job) = &mut self.job {
                        if let Some(p) = parse_percent(&line) {
                            job.percent = Some(p);
                        }
                        job.status = line.clone();
                    }
                    self.log(line);
                }
                Msg::JobStatus(s) => {
                    if let Some(job) = &mut self.job {
                        job.status = s;
                        job.percent = None;
                    }
                }
                Msg::UpdateChecked(res, manual) => {
                    self.update = Some(match res {
                        Ok(Some(update)) => {
                            self.log(format!("Update available: Obsidia {}", update.version));
                            self.update_dismissed = false;
                            UpdateState::Available(update)
                        }
                        Ok(None) => {
                            if manual {
                                self.notice = Some((tr("Obsidia is up to date.").into(), false));
                            }
                            UpdateState::UpToDate
                        }
                        Err(e) => {
                            self.log(format!("Update check failed: {e}"));
                            if manual {
                                self.notice = Some((format!("Update check failed: {e}"), true));
                            }
                            UpdateState::Failed(None, e)
                        }
                    });
                }
                Msg::LocalFirmwareChanged => self.refresh_local_files(),
                Msg::AppleService(state) => self.apple_service = state,
                Msg::Backups(list) => {
                    self.backups = Some(list);
                    self.backups_loading = false;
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
                    let update = match self.update.take() {
                        Some(UpdateState::Downloading { update, .. }) => Some(update),
                        _ => None,
                    };
                    match res {
                        Ok(path) => match updater::install(&path) {
                            Ok(()) => {
                                self.log(format!("Starting installer {}", path.display()));
                                self.out.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            }
                            Err(e) => {
                                self.log(format!("Update failed: {e:#}"));
                                self.update = Some(UpdateState::Failed(update, format!("{e:#}")));
                            }
                        },
                        Err(e) => {
                            self.log(format!("Update download failed: {e}"));
                            self.update = Some(UpdateState::Failed(update, e));
                        }
                    }
                }
                Msg::JobDone(res) => {
                    // e.g. after installing the Apple drivers
                    self.check_apple_service();
                    let job = self.job.take();
                    let title = job.as_ref().map(|j| j.title.clone()).unwrap_or_default();
                    match &res {
                        Ok(msg) => {
                            self.log(format!("{title}: {msg}"));
                            self.notice = Some((msg.clone(), false));
                        }
                        Err(e) => {
                            self.log(format!("{title} failed: {e}"));
                            self.notice = Some((format!("{title} failed: {e}"), true));
                        }
                    }
                    if job.is_some_and(|j| j.kind == JobKind::Flash) {
                        if let Some(view) = &mut self.flash_view {
                            view.result = Some(res);
                        }
                    }
                    self.refresh_local_files();
                    // lists may have changed (installed apps, new backups)
                    self.apps.clear();
                    self.encryption.clear();
                    if self.device_page == DevicePage::Backups {
                        self.load_backups();
                    } else {
                        self.backups = None;
                    }
                    self.last_scan = None; // rescan right away
                }
            }
        }
    }

    fn maybe_scan(&mut self) {
        // Never poll the device while a job (restore / backup) is running.
        if self.scanning || self.busy() || !self.missing_tools.is_empty() {
            return;
        }
        // poll every second while the DFU assistant is waiting for the device
        let interval = if self.dfu.as_ref().is_some_and(|d| d.active()) {
            Duration::from_secs(1)
        } else {
            SCAN_INTERVAL
        };
        if self.last_scan.is_some_and(|t| t.elapsed() < interval) {
            return;
        }
        self.scanning = true;
        self.spawn(|out| {
            out.send(Msg::Devices(
                device::all_devices().map_err(|e| format!("{e:#}")),
            ))
        });
    }

    fn ensure_firmwares(&mut self, product: &str) {
        if self.firmwares.contains_key(product) {
            return;
        }
        self.firmwares.insert(product.to_string(), Load::Loading);
        let product = product.to_string();
        self.spawn(move |out| {
            let res = firmware::fetch_device_info(&product).map_err(|e| format!("{e:#}"));
            out.send(Msg::Firmwares(product, res));
        });
    }

    fn ensure_catalog(&mut self) {
        if self.catalog.is_none() {
            self.catalog = Some(Load::Loading);
            self.spawn(|out| {
                out.send(Msg::Catalog(
                    firmware::fetch_catalog().map_err(|e| format!("{e:#}")),
                ))
            });
        }
    }

    /// Starts downloading the newest signed firmware for `product` if the
    /// setting is on and it is not on this computer yet.
    fn prefetch(&mut self, product: &str) {
        if !self.settings.auto_download || !self.devices.iter().any(|d| d.product == product) {
            return;
        }
        let Some(Load::Ready(info)) = self.firmwares.get(product) else {
            return;
        };
        let Some(fw) = info.firmwares.iter().find(|f| f.signed).cloned() else {
            return;
        };
        let present = firmware::firmware_dir().is_ok_and(|d| d.join(fw.file_name()).is_file());
        if !present && !self.downloads.contains_key(&fw.url) {
            self.log(format!(
                "Downloading {} {} in the background (automatic download)",
                info.name, fw.version
            ));
            self.start_download(&fw);
        }
    }

    fn start_download(&mut self, fw: &Firmware) {
        if self.downloads.contains_key(&fw.url) {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let model = match self.firmwares.get(&fw.identifier) {
            Some(Load::Ready(info)) => info.name.clone(),
            _ => fw.identifier.clone(),
        };
        self.downloads.insert(
            fw.url.clone(),
            Download {
                label: format!("{model} - {} ({})", fw.version, fw.buildid),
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
            let mut last = Instant::now() - Duration::from_secs(1);
            let res = firmware::download(&fw, &cancel, |p| {
                // Throttle UI updates to ~10 per second.
                if matches!(p, Progress::Verifying) || last.elapsed() > Duration::from_millis(100) {
                    last = Instant::now();
                    out.send(Msg::DlProgress(fw.url.clone(), p));
                }
            });
            out.send(Msg::DlDone(
                fw.url.clone(),
                res.map_err(|e| format!("{e:#}")),
            ));
        });
    }

    fn start_job(
        &mut self,
        kind: JobKind,
        title: &str,
        work: impl FnOnce(&Out) -> Result<String, String> + Send + 'static,
    ) {
        self.job = Some(Job {
            kind,
            title: title.to_string(),
            status: tr("Starting ...").into(),
            percent: None,
            started: Instant::now(),
        });
        self.notice = None;
        self.log(format!("--- {title} ---"));
        self.spawn(move |out| {
            let res = work(&out);
            out.send(Msg::JobDone(res));
        });
    }

    fn start_flash(&mut self, req: FlashRequest) {
        let FlashRequest {
            device: dev,
            source,
            label,
            erase,
            others,
        } = req;
        let mut targets = vec![dev];
        targets.extend(others.into_iter().filter(|(_, on)| *on).map(|(d, _)| d));
        let title = if erase {
            format!("Restore to {label}")
        } else {
            format!("Update to {label}")
        };
        self.flash_view = Some(FlashView {
            label: label.clone(),
            result: None,
        });
        let auto_retry = self.settings.auto_retry;
        self.tab = Tab::Flash;
        self.page = FlashPage::SmartFlash;
        self.start_job(JobKind::Flash, &title, move |out| {
            let ipsw = match source {
                FlashSource::Local(p) => p,
                FlashSource::Firmware(fw) => {
                    out.send(Msg::JobStatus(format!(
                        "Downloading {} ...",
                        fw.file_name()
                    )));
                    let cancel = AtomicBool::new(false);
                    let mut last = Instant::now() - Duration::from_secs(1);
                    firmware::download(&fw, &cancel, |p| {
                        if last.elapsed() > Duration::from_millis(250) {
                            last = Instant::now();
                            let line = match p {
                                Progress::Downloading { done, total } if total > 0 => format!(
                                    "Downloading firmware ... {:.1}%",
                                    done as f64 * 100.0 / total as f64
                                ),
                                Progress::Downloading { .. } => {
                                    tr("Downloading firmware ...").to_string()
                                }
                                Progress::Verifying => tr("Verifying firmware ...").to_string(),
                            };
                            // The progress bar reads the percentage from the status line.
                            out.send(Msg::JobStatus(line));
                        }
                    })
                    .map_err(|e| format!("{e:#}"))?
                }
            };
            // Keep the computer awake until the restore is finished.
            let _awake = device::KeepAwake::new();
            preflight(&ipsw).map_err(|e| e.to_string())?;

            let count = targets.len();
            if count == 1 {
                restore_device(targets.remove(0), &ipsw, erase, auto_retry, out, "")?;
                return Ok(
                    tr("Flashing completed successfully - the device will now reboot.").to_string(),
                );
            }
            let mut failed = Vec::new();
            for (i, dev) in targets.into_iter().enumerate() {
                let name = format!(
                    "{} {}",
                    dev.kind(),
                    dev.serial.clone().unwrap_or_else(|| dev.ecid.clone())
                );
                let prefix = trf("Device {} of {} ({}): ", &[&(i + 1), &count, &name]);
                out.send(Msg::Log(format!(
                    "=== Device {} of {count}: {name} ===",
                    i + 1
                )));
                if let Err(e) = restore_device(dev, &ipsw, erase, auto_retry, out, &prefix) {
                    out.send(Msg::Log(format!("{name} failed: {e}")));
                    failed.push(format!("{name}: {e}"));
                }
            }
            if failed.is_empty() {
                Ok(trf(
                    "All {} devices were flashed successfully and will now reboot.",
                    &[&count],
                ))
            } else {
                Err(format!(
                    "{} of {count} devices failed - {}",
                    failed.len(),
                    failed.join("; ")
                ))
            }
        });
    }

    fn check_for_updates(&mut self, manual: bool) {
        if updater::store_managed() {
            return;
        }
        if matches!(
            self.update,
            Some(UpdateState::Checking | UpdateState::Downloading { .. })
        ) {
            return;
        }
        self.update = Some(UpdateState::Checking);
        self.spawn(move |out| {
            let res = updater::check().map_err(|e| format!("{e:#}"));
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
            let mut last = Instant::now() - Duration::from_secs(1);
            let res = updater::download(&update, &cancel, |done, total| {
                if last.elapsed() > Duration::from_millis(100) {
                    last = Instant::now();
                    out.send(Msg::UpdateProgress(done, total));
                }
            });
            out.send(Msg::UpdateDownloaded(res.map_err(|e| format!("{e:#}"))));
        });
    }

    /// Fluent-style info bar shown below the header when an update is available.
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
            self.last_scan = None;
        }
    }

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
                    ui.label(format!(
                        "Obsidia {} is available (you have {}).",
                        update.version,
                        updater::CURRENT_VERSION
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
                Some(UpdateState::Failed(_, e)) => {
                    ui.label(RichText::new("\u{e4e0}").color(ORANGE));
                    ui.label(RichText::new(format!("Update failed: {e}")).color(RED));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("\u{e4f6}").clicked() {
                            action = Some("dismiss");
                        }
                        if ui.button(tr("Open release page")).clicked() {
                            action = Some("page");
                        }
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
                Some(UpdateState::Available(_) | UpdateState::Downloading { .. })
                    | Some(UpdateState::Failed(Some(_), _))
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

    fn start_backup(&mut self, dev: Device) {
        self.start_job(JobKind::Other, tr("Backup"), move |out| {
            let dir = device::default_backup_dir();
            let cmd = device::backup_cmd(&dev, &dir).map_err(|e| format!("{e:#}"))?;
            let _lock = device::exclusive();
            let o = out.clone();
            device::run_streaming(cmd, move |l| o.send(Msg::Log(l)))
                .map_err(|e| format!("{e:#}"))?;
            Ok(trf("Backup stored in {}", &[&dir.display()]))
        });
    }

    fn start_enter_recovery(&mut self, dev: Device) {
        self.start_job(JobKind::Other, tr("Enter recovery"), move |_| {
            device::enter_recovery(&dev).map_err(|e| format!("{e:#}"))?;
            Ok(tr("Device is entering recovery mode.").into())
        });
    }

    fn start_exit_recovery(&mut self) {
        self.start_job(JobKind::Other, tr("Exit recovery"), |_| {
            device::exit_recovery().map_err(|e| format!("{e:#}"))?;
            Ok(tr("Reboot to normal mode requested.").into())
        });
    }

    /// Prepare the confirmation dialog for the current selection.
    fn request_flash(&mut self) {
        let Some(dev) = self.device().cloned() else {
            return;
        };
        let req = match self.selection.clone() {
            Some(Selection::Local(path)) => FlashRequest {
                label: file_name(&path),
                source: FlashSource::Local(path),
                device: dev,
                erase: self.erase,
                others: Vec::new(),
            },
            Some(Selection::Firmware(url)) => {
                let Some(fw) = self.find_firmware(&dev.product, &url) else {
                    return;
                };
                FlashRequest {
                    label: format!("{} ({})", fw.version, fw.buildid),
                    source: FlashSource::Firmware(fw),
                    device: dev,
                    erase: self.erase,
                    others: Vec::new(),
                }
            }
            None => return,
        };
        let mut req = req;
        req.others = self
            .devices
            .iter()
            .filter(|d| d.key() != req.device.key() && self.fits(d, &req.source))
            .map(|d| (d.clone(), false))
            .collect();
        for d in std::iter::once(&req.device).chain(req.others.iter().map(|(d, _)| d)) {
            self.check_find_my(d);
        }
        self.pending_flash = Some(req);
    }

    /// Whether the firmware of `source` can be installed on `dev`.
    fn fits(&self, dev: &Device, source: &FlashSource) -> bool {
        match source {
            FlashSource::Firmware(fw) => self.find_firmware(&dev.product, &fw.url).is_some(),
            // "iPhone15,2,iPhone15,3_27.2.1_24B156_Restore.ipsw"
            FlashSource::Local(path) => {
                dev.product != "?"
                    && file_name(path).split('_').next().is_some_and(|ids| {
                        ids.split(',')
                            .collect::<Vec<_>>()
                            .chunks(2)
                            .any(|c| c.join(",") == dev.product)
                    })
            }
        }
    }

    /// Reads the "Find My" state in the background for the flash dialog.
    /// Reads the "Find My" state again each time the flash dialog opens, as
    /// it can be turned off while Obsidia is running.
    fn check_find_my(&mut self, dev: &Device) {
        if dev.mode != Mode::Normal {
            return;
        }
        let key = dev.key().to_string();
        self.find_my.insert(key.clone(), None);
        let dev = dev.clone();
        self.spawn(move |out| {
            let (state, raw) = media::find_my_enabled(&dev);
            out.send(Msg::Log(format!(
                "Find My ({}): {}",
                dev.serial.as_deref().unwrap_or(&dev.udid),
                if raw.is_empty() { "no answer" } else { &raw }
            )));
            out.send(Msg::FindMy(key, state));
        });
    }

    fn find_firmware(&self, product: &str, url: &str) -> Option<Firmware> {
        match self.firmwares.get(product) {
            Some(Load::Ready(info)) => info.firmwares.iter().find(|f| f.url == url).cloned(),
            _ => None,
        }
    }

    /// Why the Flash button is disabled, or `None` if flashing is possible.
    fn flash_blocker(&self) -> Option<&'static str> {
        if !self.missing_tools.is_empty() {
            return Some(tr("Required tools are missing"));
        }
        if self.busy() {
            return Some(tr("Another operation is running"));
        }
        let Some(dev) = self.device() else {
            return Some(tr("Connect a device first"));
        };
        match &self.selection {
            None => Some(tr("Select a firmware first")),
            Some(Selection::Local(_)) => None,
            Some(Selection::Firmware(url)) => match self.find_firmware(&dev.product, url) {
                Some(fw) if fw.signed => None,
                Some(_) => Some(tr("Apple no longer signs this version")),
                None => Some(tr("Select a firmware for the connected device")),
            },
        }
    }

    fn import_local_firmware(&mut self) {
        let picked = rfd::FileDialog::new()
            .set_title(tr("Import local firmware"))
            .add_filter("iOS / iPadOS firmware", &["ipsw"])
            .pick_file();
        if let Some(path) = picked {
            self.log(format!("Selected local firmware: {}", path.display()));
            self.selection = Some(Selection::Local(path));
            self.page = FlashPage::SmartFlash;
        }
    }

    fn header(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if let Some(logo) = &self.logo {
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
                            Progress::Downloading { done, total } => (d + done, t + total),
                            Progress::Verifying => (d, t),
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
            let n = self.devices.len();
            ui.label(
                RichText::new(match n {
                    0 => tr("No device").to_string(),
                    1 => tr("1 device connected").to_string(),
                    n => trf("{} devices connected", &[&n]),
                })
                .small(),
            );
            if self.scanning {
                ui.add(egui::Spinner::new().size(12.0).color(theme::TEXT_WEAK));
            }
            if let Some(job) = &self.job {
                ui.separator();
                ui.label(
                    RichText::new(format!(
                        "{} - {}s",
                        job.title,
                        job.started.elapsed().as_secs()
                    ))
                    .small(),
                );
            } else if let Some((msg, err)) = &self.notice {
                ui.separator();
                ui.label(
                    RichText::new(msg)
                        .small()
                        .color(if *err { RED } else { GREEN }),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button(tr("View log")).clicked() {
                    self.show_log = !self.show_log;
                }
            });
        });
    }

    /// Version and update state shown under the project card.
    fn version_status(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.add_space(4.0);
            ui.label(RichText::new(trf("Version {}", &[&updater::CURRENT_VERSION])).small());
            ui.label(RichText::new("·").small().weak());
            if updater::store_managed() {
                ui.label(RichText::new("Microsoft Store").small().weak())
                    .on_hover_text(tr("Updates are installed by the Microsoft Store"));
                return;
            }
            match &self.update {
                Some(UpdateState::Checking) => {
                    ui.label(RichText::new(tr("Checking for updates ...")).small().weak());
                }
                Some(UpdateState::UpToDate) => {
                    ui.label(
                        RichText::new(format!("\u{e182} {}", tr("Up to date")))
                            .small()
                            .color(GREEN),
                    );
                }
                Some(UpdateState::Available(u))
                | Some(UpdateState::Downloading { update: u, .. }) => {
                    let text = RichText::new(trf("Update {} available", &[&u.version]))
                        .small()
                        .color(ACCENT);
                    if ui
                        .add(egui::Label::new(text).sense(egui::Sense::click()))
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(tr("Show update"))
                        .clicked()
                    {
                        self.update_dismissed = false;
                    }
                }
                Some(UpdateState::Failed(..)) => {
                    if ui
                        .add(
                            egui::Label::new(
                                RichText::new(tr("Update check failed"))
                                    .small()
                                    .color(ORANGE),
                            )
                            .sense(egui::Sense::click()),
                        )
                        .on_hover_text(tr("Click to try again"))
                        .clicked()
                    {
                        self.check_for_updates(true);
                    }
                }
                None => {
                    let text = if updater::auto_check_enabled() {
                        tr("Check for updates")
                    } else {
                        tr("Updates managed by IT")
                    };
                    if ui
                        .add(
                            egui::Label::new(RichText::new(text).small().weak())
                                .sense(egui::Sense::click()),
                        )
                        .on_hover_text(tr("Check now"))
                        .clicked()
                    {
                        self.check_for_updates(true);
                    }
                }
            }
        });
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

    fn smart_flash_page(&mut self, ui: &mut egui::Ui) {
        if self.flash_view.is_some() {
            self.flash_progress_view(ui);
            return;
        }

        page_title(
            ui,
            tr("Smart Flash"),
            tr("Pick a firmware, choose your options on the right and press Flash."),
        );
        ui.horizontal_wrapped(|ui| {
            if ui.button(tr("\u{e61e} Import Local Firmware")).clicked() {
                self.import_local_firmware();
            }
            if ui.button(tr("\u{e256} Open Folder")).clicked() {
                if let Ok(dir) = firmware::firmware_dir() {
                    open_path(&dir);
                }
            }
            if ui.button(tr("\u{e036} Refresh")).clicked() {
                if let Some(p) = self.device_product() {
                    self.firmwares.remove(&p);
                }
                self.last_scan = None;
            }
            ui.checkbox(&mut self.show_unsigned, tr("Show unsigned"));
        });
        ui.add_space(8.0);

        if let Some(Selection::Local(path)) = self.selection.clone() {
            theme::surface(ui, Surface::Card, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new("\u{eb08}").color(ACCENT));
                    ui.label(RichText::new(tr("Local firmware:")).weak());
                    ui.label(RichText::new(file_name(&path)).strong());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button(tr("\u{e4f6} Remove")).clicked() {
                            self.selection = None;
                        }
                    });
                });
            });
            ui.add_space(8.0);
        }

        let Some(product) = self.device_product() else {
            empty_state(
                ui,
                "\u{e1e0}",
                tr("No device connected"),
                &trf(
                    "Connect an iPhone or iPad via USB and {}.",
                    &[&tr(device::no_device_hint())],
                ),
                self.scan_error.as_deref(),
            );
            return;
        };
        self.firmware_table(ui, &product, true);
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
                            ui.colored_label(RED, format!("Could not load models: {e}"));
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
        });
    }

    /// Advance the assistant's timeline and react to the detected device mode.
    fn dfu_tick(&mut self) {
        let dfu_found = self.devices.iter().any(|d| d.mode == Mode::Dfu);
        let recovery_found = self.devices.iter().any(|d| d.mode == Mode::Recovery);
        let normal_found = self.devices.iter().any(|d| d.mode == Mode::Normal);
        let tools_ok = self.missing_tools.is_empty();
        let Some(dfu) = &mut self.dfu else { return };

        if dfu.active() && dfu_found {
            dfu.state = DfuState::Success;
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
                    self.last_scan = None;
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

        ui.horizontal(|ui| {
            if ui
                .add(theme::accent_button(
                    tr("\u{e3d0}  Start DFU assistant"),
                    ACCENT,
                    true,
                ))
                .on_hover_text(tr(
                    "Guides you through the button sequence with a timer and detects DFU mode",
                ))
                .clicked()
            {
                self.open_dfu_assistant(Some(family));
            }
            ui.add_space(12.0);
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
        });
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
        let mut open = true;
        let mut cancel = None;
        let mut clear = false;
        egui::Window::new(tr("Downloads"))
            .open(&mut open)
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
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&dl.label).strong());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if matches!(dl.progress, Progress::Downloading { .. })
                                && ui
                                    .small_button("\u{e4f6}")
                                    .on_hover_text(tr("Cancel (can be resumed)"))
                                    .clicked()
                            {
                                cancel = Some(url.clone());
                            }
                        });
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
                        Progress::Verifying => {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(RichText::new(tr("Verifying ...")).small().weak());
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
                        ui.horizontal(|ui| match &f.result {
                            Ok(path) => {
                                ui.label(RichText::new("\u{e182}").color(GREEN));
                                ui.label(&f.label);
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui
                                            .small_button("\u{e256}")
                                            .on_hover_text(tr("Show in folder"))
                                            .clicked()
                                        {
                                            if let Some(dir) = path.parent() {
                                                open_path(dir);
                                            }
                                        }
                                    },
                                );
                            }
                            Err(e) => {
                                ui.label(RichText::new("\u{e4f6}").color(RED));
                                ui.label(&f.label).on_hover_text(e);
                            }
                        });
                    }
                }
                ui.add_space(8.0);
                if ui.button(tr("\u{e256}  Open firmware folder")).clicked() {
                    if let Ok(dir) = firmware::firmware_dir() {
                        open_path(&dir);
                    }
                }
            });
        if !open {
            self.show_downloads = false;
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
                            "{}  Free and open-source software",
                            icons::SEAL_CHECK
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
        self.spawn(|out| out.send(Msg::DriverStatus(drivers::status())));
        self.check_apple_service();
    }

    fn check_apple_service(&mut self) {
        if cfg!(windows) {
            self.spawn(|out| out.send(Msg::AppleService(device::apple_service_state())));
        }
    }

    /// Store version: download Apple's installer and show the driver
    /// package, the user installs it.
    fn start_driver_download(&mut self) {
        self.start_job(JobKind::Other, tr("Download Apple drivers"), move |out| {
            let fail = |e: anyhow::Error| format!("{e:#}");
            out.send(Msg::JobStatus(
                tr("Downloading the iTunes installer from apple.com ...").into(),
            ));
            let installer = drivers::download_installer(|done, _| {
                out.send(Msg::JobStatus(trf(
                    "Downloading the iTunes installer ... {}",
                    &[&HumanBytes(done)],
                )));
            })
            .map_err(fail)?;
            out.send(Msg::JobStatus(
                tr("Unpacking the driver package ...").into(),
            ));
            let msi = drivers::extract_driver(&installer).map_err(fail)?;
            let file = drivers::stage_for_manual_install(&msi).map_err(fail)?;
            out.send(Msg::Log(format!(
                "Driver package ready: {}",
                file.display()
            )));
            drivers::reveal(&file);
            Ok(trf(
                "Run {} in the folder that just opened, then restart Obsidia.",
                &[&file.file_name().unwrap_or_default().to_string_lossy()],
            ))
        });
    }

    fn start_driver_install(&mut self, remove_store: bool) {
        self.start_job(JobKind::Other, tr("Install Apple drivers"), move |out| {
            let fail = |e: anyhow::Error| format!("{e:#}");
            if remove_store {
                out.send(Msg::JobStatus(
                    tr("Removing the Apple Devices app ...").into(),
                ));
                out.send(Msg::Log(
                    "Removing Store packages AppleInc.AppleDevices / AppleInc.iTunes".into(),
                ));
                drivers::remove_store_apps().map_err(fail)?;
            }
            out.send(Msg::JobStatus(
                tr("Downloading the iTunes installer from apple.com ...").into(),
            ));
            let mut last = 0u64;
            let installer = drivers::download_installer(|done, total| {
                let pct = (done * 100).checked_div(total).unwrap_or(0);
                if pct != last {
                    last = pct;
                    out.send(Msg::JobStatus(format!(
                        "Downloading the iTunes installer ... {pct}% ({})",
                        HumanBytes(done)
                    )));
                }
            })
            .map_err(fail)?;
            out.send(Msg::Log(format!(
                "Installer verified: {}",
                installer.display()
            )));
            out.send(Msg::JobStatus(
                tr("Unpacking the driver package ...").into(),
            ));
            let msi = drivers::extract_driver(&installer).map_err(fail)?;
            out.send(Msg::Log(format!("Driver package: {}", msi.display())));
            out.send(Msg::JobStatus(
                tr("Installing drivers - confirm the Windows prompt ...").into(),
            ));
            drivers::install_msi(&msi).map_err(fail)?;
            out.send(Msg::DriverStatus(drivers::status()));
            Ok(tr(
                "Apple drivers installed. Unplug the device and connect it again before flashing.",
            )
            .into())
        });
    }

    fn drivers_window(&mut self, ctx: &egui::Context) {
        let Some(panel) = &mut self.drivers else {
            return;
        };
        let mut open = true;
        let mut install = None;
        let busy = self.job.is_some();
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
        egui::Window::new(tr("Settings"))
            .open(&mut open)
            .vscroll(true)
            .max_height((ctx.content_rect().height() - 140.0).max(300.0))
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
                let current = firmware::firmware_dir()
                    .unwrap_or_else(|_| firmware::default_firmware_dir());
                ui.label(RichText::new(current.display().to_string()).small());
                if firmware::is_cloud_synced(&current) {
                    ui.label(
                        RichText::new(
                            tr("\u{e4e0} This folder is synced with OneDrive. Firmware files are several GB and syncing \
                             can lock files during a restore - a local folder is recommended."),
                        )
                        .color(ORANGE)
                        .small(),
                    );
                }
                ui.horizontal(|ui| {
                    if ui.button(tr("Change ...")).clicked() {
                        if let Some(dir) = rfd::FileDialog::new()
                            .set_title(tr("Choose firmware folder"))
                            .set_directory(&current)
                            .pick_folder()
                        {
                            self.settings.firmware_dir = Some(dir);
                            changed = true;
                        }
                    }
                    if self.settings.firmware_dir.is_some() && ui.button(tr("Reset to default")).clicked() {
                        self.settings.firmware_dir = None;
                        changed = true;
                    }
                    if ui.button(tr("Open")).clicked() {
                        open_path(&current);
                    }
                });
                ui.label(
                    RichText::new(tr("Existing files are not moved; copy them over if you want to keep them."))
                        .weak()
                        .small(),
                );
                ui.add_space(10.0);

                ui.label(RichText::new(tr("Updates")).strong());
                if updater::store_managed() {
                    ui.label(
                        RichText::new(tr("Obsidia is installed from the Microsoft Store, which keeps it up to date."))
                            .weak()
                            .small(),
                    );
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
                        RichText::new(tr("Disabled by your administrator (policy or OBSIDIA_NO_UPDATE_CHECK)."))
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

                ui.label(RichText::new(tr("Folders")).strong());
                let base = firmware::data_dir();
                egui::Grid::new("folders").num_columns(3).spacing([10.0, 6.0]).show(ui, |ui| {
                    for (label, dir) in [
                        (tr("Backups"), base.join(tr("Backups"))),
                        (tr("Logs"), base.join(tr("Logs"))),
                    ] {
                        ui.label(RichText::new(label).weak());
                        ui.label(RichText::new(dir.display().to_string()).small());
                        if ui.button(tr("Open")).clicked() {
                            let _ = std::fs::create_dir_all(&dir);
                            open_path(&dir);
                        }
                        ui.end_row();
                    }
                });
            });
        self.show_settings = open;
        if changed {
            firmware::set_firmware_dir(self.settings.firmware_dir.clone());
            self.settings.save();
            self.refresh_local_files();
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
                if let Ok(dir) = firmware::firmware_dir() {
                    open_path(&dir);
                }
            }
            if ui.button(tr("\u{e036} Refresh")).clicked() {
                self.refresh_local_files();
            }
            let expired = self
                .local_files
                .iter()
                .filter(|f| self.local_status(f) == LocalStatus::Expired)
                .count();
            if ui
                .add_enabled(
                    expired > 0 && !self.busy(),
                    egui::Button::new(trf("\u{e4a6} Remove expired ({})", &[&expired])),
                )
                .clicked()
            {
                let n = self.remove_expired(tr("Cleanup"));
                self.notice = Some((trf("Removed {} expired firmware file(s).", &[&n]), false));
            }
            if ui
                .checkbox(&mut self.settings.auto_clean, tr("Auto-clean"))
                .on_hover_text(tr(
                    "Automatically delete firmware that Apple no longer signs",
                ))
                .changed()
            {
                self.settings.save();
                self.clean_pending = true;
            }
        });
        ui.add_space(8.0);

        if self.local_files.is_empty() {
            empty_state(
                ui,
                "\u{e256}",
                tr("No firmware downloaded yet"),
                &format!(
                    "Downloaded firmware is stored in {}.",
                    firmware::data_dir().join(tr("Firmware")).display()
                ),
                None,
            );
            return;
        }

        let files = self.local_files.clone();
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
                        });
                        row.col(|ui| {
                            let usable = status != LocalStatus::Expired;
                            if ui
                                .add_enabled(usable, egui::Button::new(tr("Use for flashing")))
                                .on_disabled_hover_text(tr("Apple no longer signs this firmware"))
                                .clicked()
                            {
                                select = Some(file.path.clone());
                            }
                            if ui.button(tr("\u{e4a6} Delete")).clicked() {
                                delete = Some(file.path.clone());
                            }
                        });
                    });
                }
            });

        if let Some(p) = select {
            self.selection = Some(Selection::Local(p));
            self.page = FlashPage::SmartFlash;
        }
        if let Some(p) = delete {
            match firmware::delete_local(&p) {
                Ok(()) => self.log(format!("Deleted {}", p.display())),
                Err(e) => self.log(format!("Could not delete {}: {e}", p.display())),
            }
            if self.selection == Some(Selection::Local(p)) {
                self.selection = None;
            }
            self.refresh_local_files();
        }
    }

    /// Firmware list for `product`. With `selectable`, rows can be picked for flashing.
    fn firmware_table(&mut self, ui: &mut egui::Ui, product: &str, selectable: bool) {
        self.ensure_firmwares(product);
        let firmwares: Vec<Firmware> = match self.firmwares.get(product) {
            Some(Load::Ready(info)) => info
                .firmwares
                .iter()
                .filter(|f| self.show_unsigned || f.signed)
                .cloned()
                .collect(),
            Some(Load::Failed(e)) => {
                let e = e.clone();
                ui.colored_label(RED, format!("Could not load firmware list: {e}"));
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
                                    Progress::Downloading { done, total } => {
                                        let frac = if total > 0 {
                                            done as f32 / total as f32
                                        } else {
                                            0.0
                                        };
                                        ui.add(
                                            egui::ProgressBar::new(frac)
                                                .desired_width(96.0)
                                                .fill(ACCENT.gamma_multiply(0.55))
                                                .show_percentage(),
                                        );
                                        if ui
                                            .button("\u{e4f6}")
                                            .on_hover_text(tr("Cancel (can be resumed)"))
                                            .clicked()
                                        {
                                            cancel = Some(fw.url.clone());
                                        }
                                    }
                                    Progress::Verifying => {
                                        ui.spinner();
                                        ui.label(tr("Verifying ..."));
                                    }
                                }
                            } else if fw.is_cached() {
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

    fn flash_progress_view(&mut self, ui: &mut egui::Ui) {
        let Some(view) = &self.flash_view else { return };
        let label = view.label.clone();
        let result = view.result.clone();
        let mut close = false;

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
            if ui.button(tr("View log")).clicked() {
                self.show_log = true;
            }
        });

        ui.vertical_centered(|ui| {
            let avail = ui.available_height();
            ui.add_space((avail * 0.12).max(10.0));

            // Hero image: the Obsidia crystal, with a status badge.
            let size = 170.0;
            let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
            if let Some(logo) = &self.logo {
                egui::Image::new(logo).paint_at(ui, rect);
            }
            let badge = rect.right_bottom() - egui::vec2(18.0, 18.0);
            match &result {
                Some(Ok(_)) => {
                    ui.painter().circle_filled(badge, 22.0, GREEN);
                    ui.painter().text(
                        badge,
                        egui::Align2::CENTER_CENTER,
                        "\u{e182}",
                        egui::FontId::proportional(24.0),
                        Color32::WHITE,
                    );
                }
                Some(Err(_)) => {
                    ui.painter().circle_filled(badge, 22.0, DANGER);
                    ui.painter().text(
                        badge,
                        egui::Align2::CENTER_CENTER,
                        "\u{e4f6}",
                        egui::FontId::proportional(22.0),
                        Color32::WHITE,
                    );
                }
                None => {}
            }

            ui.add_space(28.0);
            let width = (ui.available_width() * 0.7).min(640.0);
            match (&result, &self.job) {
                (None, Some(job)) => {
                    let pct = job.percent.or_else(|| parse_percent(&job.status));
                    let bar = match pct {
                        Some(p) => egui::ProgressBar::new(p / 100.0),
                        None => egui::ProgressBar::new(0.0).animate(true),
                    };
                    ui.add(bar.desired_width(width).desired_height(8.0).fill(ACCENT));
                    ui.add_space(14.0);
                    ui.label(
                        RichText::new(trf("Flashing {}", &[&label]))
                            .size(17.0)
                            .strong(),
                    );
                    ui.add_space(4.0);
                    ui.label(RichText::new(&job.status).weak());
                    ui.add_space(10.0);
                    ui.label(
                        RichText::new(tr("Do not disconnect the device."))
                            .color(ORANGE)
                            .small(),
                    );
                }
                (Some(Ok(msg)), _) => {
                    ui.add(
                        egui::ProgressBar::new(1.0)
                            .desired_width(width)
                            .desired_height(8.0)
                            .fill(GREEN),
                    );
                    ui.add_space(14.0);
                    ui.label(theme::title(tr("Congratulations!"), 18.0));
                    ui.label(RichText::new(msg).weak());
                    ui.add_space(14.0);
                    if ui
                        .add(
                            theme::accent_button(tr("Done"), ACCENT, true)
                                .min_size(egui::vec2(160.0, 34.0)),
                        )
                        .clicked()
                    {
                        close = true;
                    }
                }
                (Some(Err(e)), _) => {
                    ui.add(
                        egui::ProgressBar::new(1.0)
                            .desired_width(width)
                            .desired_height(8.0)
                            .fill(DANGER),
                    );
                    ui.add_space(14.0);
                    ui.label(theme::title(tr("Flashing failed"), 18.0).color(RED));
                    ui.label(RichText::new(e).weak());
                    ui.add_space(14.0);
                    if ui
                        .add(
                            theme::accent_button(tr("Back"), ACCENT, true)
                                .min_size(egui::vec2(160.0, 34.0)),
                        )
                        .clicked()
                    {
                        close = true;
                    }
                    ui.add_space(6.0);
                    if ui.button(tr("Enter DFU mode (assistant)")).clicked() {
                        close = true;
                        self.open_dfu_assistant(None);
                    }
                }
                (None, None) => close = true,
            }
        });

        if close {
            self.flash_view = None;
        }
    }

    /// Right-hand device panel with options and the Flash button.
    fn device_side_panel(&mut self, ui: &mut egui::Ui) {
        let Some(dev) = self.device().cloned() else {
            ui.vertical_centered(|ui| {
                ui.add_space(30.0);
                device_picture(ui, "iPhone", 132.0, false);
                ui.add_space(14.0);
                ui.label(theme::title(tr("No device"), 16.0));
                ui.label(RichText::new(tr("Connect via USB")).weak());
            });
            return;
        };
        if dev.product != "?" {
            self.ensure_firmwares(&dev.product);
        }
        let model = self
            .model_name(&dev.product)
            .unwrap_or(dev.kind())
            .to_string();

        // The Flash button stays visible; everything above it scrolls when the
        // window is too low.
        const FOOTER: f32 = 68.0;
        let height = (ui.available_height() - FOOTER).max(80.0);
        egui::ScrollArea::vertical()
            .max_height(height)
            .auto_shrink([false, false])
            .show(ui, |ui| self.device_side_details(ui, &dev, &model));

        // Flash button pinned to the bottom of the panel.
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
            let blocker = self.flash_blocker();
            let label = if self.busy() {
                tr("Flashing ...")
            } else {
                tr("\u{e2de}  Flash")
            };
            let btn = theme::accent_button(label, ACCENT, blocker.is_none())
                .min_size(egui::vec2(ui.available_width(), 42.0));
            let resp = ui.add_enabled(blocker.is_none(), btn);
            let resp = match blocker {
                Some(reason) => resp.on_disabled_hover_text(reason),
                None => resp,
            };
            if resp.clicked() {
                self.request_flash();
            }
            if let Some(reason) = blocker {
                ui.label(RichText::new(reason).small().weak());
            }
        });
    }

    /// Picture, key facts and restore options of the selected device.
    fn device_side_details(&mut self, ui: &mut egui::Ui, dev: &Device, model: &str) {
        // In a low window the restore options matter more than the picture.
        let compact = ui.available_height() < 500.0;
        if !compact {
            ui.vertical_centered(|ui| {
                device_picture(ui, dev.kind(), 132.0, dev.mode == Mode::Normal);
            });
            ui.add_space(10.0);
        }

        if self.devices.len() > 1 {
            let devs = self.devices.clone();
            egui::ComboBox::from_id_salt("device_select")
                .selected_text(model)
                .width(ui.available_width())
                .show_ui(ui, |ui| {
                    for d in &devs {
                        let sel = self.selected_device.as_deref() == Some(d.key());
                        if ui
                            .selectable_label(sel, format!("{} [{}] {}", d.kind(), d.mode, d.name))
                            .clicked()
                        {
                            self.selected_device = Some(d.key().to_string());
                            self.selection = None;
                        }
                    }
                });
        } else {
            ui.vertical_centered(|ui| ui.label(theme::title(model, 18.0)));
        }
        if dev.name != model && dev.name != "-" {
            ui.vertical_centered(|ui| ui.label(RichText::new(&dev.name).weak()));
        }
        ui.add_space(8.0);

        let mut rows = Vec::new();
        if let Some(s) = &dev.serial {
            rows.push((tr("Serial number"), s.clone()));
        }
        if let Some(v) = &dev.version {
            rows.push((os_name(dev), v.clone()));
        }
        rows.push((tr("Mode"), trf("{} Mode", &[&dev.mode])));
        if let Some(c) = dev.capacity.filter(|_| !compact) {
            rows.push((tr("Capacity"), HumanBytes(c).to_string()));
        }
        if let Some(b) = dev.battery {
            rows.push((tr("Battery"), format!("{b} %")));
        }
        info_rows(ui, &rows);

        ui.add_space(12.0);
        section_label(ui, tr("Keep data or not"));
        ui.add_enabled_ui(!self.busy(), |ui| {
            if option_card(
                ui,
                !self.erase,
                tr("Keep data (update)"),
                tr("Apps and data are kept. Not possible for downgrades."),
            ) {
                self.erase = false;
            }
            if option_card(
                ui,
                self.erase,
                tr("Erase (clean restore)"),
                tr("All data on the device will be deleted."),
            ) {
                self.erase = true;
            }
        });
    }

    fn device_tab(&mut self, ui: &mut egui::Ui) {
        page_title(
            ui,
            tr("Device"),
            tr("Overview of the connected iPhone or iPad."),
        );
        let Some(dev) = self.device().cloned() else {
            empty_state(
                ui,
                "\u{e1e0}",
                tr("No device connected"),
                &trf(
                    "Connect an iPhone or iPad via USB and {}.",
                    &[&tr(device::no_device_hint())],
                ),
                self.scan_error.as_deref(),
            );
            return;
        };
        if dev.product != "?" {
            self.ensure_firmwares(&dev.product);
        }
        let model = self
            .model_name(&dev.product)
            .unwrap_or(dev.kind())
            .to_string();

        if self.devices.len() > 1 {
            ui.horizontal(|ui| {
                let devs = self.devices.clone();
                for d in &devs {
                    let sel = self.selected_device.as_deref() == Some(d.key());
                    if ui
                        .selectable_label(sel, format!("{} {} [{}]", d.kind(), d.name, d.mode))
                        .clicked()
                    {
                        self.selected_device = Some(d.key().to_string());
                        self.selection = None;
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
                ui.horizontal(|ui| {
                    let busy = self.busy();
                    let normal = dev.mode == Mode::Normal;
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
                        self.start_exit_recovery();
                    }
                    if ui
                        .add(theme::accent_button(tr("\u{e2de}  Flash"), ACCENT, true))
                        .clicked()
                    {
                        self.tab = Tab::Flash;
                        self.page = FlashPage::SmartFlash;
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
                        self.log
                            .push(format!("Device report saved to {}", path.display()));
                        self.notice = Some((trf("Report saved to {}", &[&path.display()]), false));
                        if let Some(dir) = path.parent() {
                            open_path(dir);
                        }
                    }
                    Err(e) => {
                        self.notice = Some((format!("Could not save the report: {e:#}"), true))
                    }
                }
            }
            if ui
                .add_enabled(!busy, egui::Button::new(tr("\u{e036}  Restart device")))
                .clicked()
            {
                let udid = dev.udid.clone();
                self.spawn(move |out| {
                    let msg = match diagnostics::restart(&udid) {
                        Ok(()) => tr("Restarting the device").to_string(),
                        Err(e) => format!("Restart failed: {e:#}"),
                    };
                    out.send(Msg::Log(msg));
                });
            }
            if ui
                .add_enabled(!busy, egui::Button::new(tr("\u{e3da}  Shut down")))
                .clicked()
            {
                let udid = dev.udid.clone();
                self.spawn(move |out| {
                    let msg = match diagnostics::shutdown(&udid) {
                        Ok(()) => tr("Shutting down the device").to_string(),
                        Err(e) => format!("Shut down failed: {e:#}"),
                    };
                    out.send(Msg::Log(msg));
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
            let result = diagnostics::read(&dev).map_err(|e| format!("{e:#}"));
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
                self.start_exit_recovery();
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
                let dir = device::default_backup_dir();
                let _ = std::fs::create_dir_all(&dir);
                open_path(&dir);
            }
            if tool_tile(
                ui,
                "\u{e20c}",
                tr("Firmware"),
                tr("Open the firmware folder"),
                true,
            ) {
                if let Ok(dir) = firmware::firmware_dir() {
                    open_path(&dir);
                }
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
            if !updater::store_managed()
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
                    RichText::new(format!("\u{e4e0} Required tools missing: {}", self.missing_tools.join(", ")))
                        .strong()
                        .color(ORANGE),
                );
                ui.label(tr("Firmware browsing and downloads work, but devices cannot be detected or flashed:"));
                ui.label(RichText::new(device::INSTALL_HINT).monospace());
                if ui.button(tr("Check again")).clicked() {
                    self.missing_tools = device::missing_tools();
                    self.last_scan = None;
                }
            });
        ui.add_space(8.0);
    }

    fn log_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_log;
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
                });
                ui.separator();
                egui::ScrollArea::vertical()
                    .stick_to_bottom(true)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for line in &self.log {
                            ui.label(RichText::new(line).monospace().size(12.0));
                        }
                    });
            });
        self.show_log = open;
    }

    fn flash_dialog(&mut self, ctx: &egui::Context) {
        let find_my = self.find_my.clone();
        let Some(req) = &mut self.pending_flash else {
            return;
        };
        let mut action = None;
        egui::Modal::new(egui::Id::unique("flash_confirm"))
            .backdrop_color(Color32::from_black_alpha(140))
            .frame(theme::surface_frame(Surface::Raised).inner_margin(22))
            .show(ctx, |ui| {
                ui.set_width(440.0);
                ui.heading(tr("Flash firmware"));
                ui.add_space(8.0);
                egui::Grid::new("flash_info").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
                    ui.label(RichText::new(tr("Device")).weak());
                    ui.label(format!("{} {} [{}]", req.device.kind(), req.device.product, req.device.mode));
                    ui.end_row();
                    ui.label(RichText::new(tr("Firmware")).weak());
                    ui.label(RichText::new(&req.label).strong());
                    ui.end_row();
                    ui.label(RichText::new(tr("Mode")).weak());
                    ui.label(if req.erase { tr("Erase (clean restore)") } else { tr("Keep data (update)") });
                    ui.end_row();
                });
                if !req.others.is_empty() {
                    ui.add_space(10.0);
                    ui.label(RichText::new(tr("Also flash these devices (one after another)")).strong());
                    for (d, on) in &mut req.others {
                        let name = format!(
                            "{} {} - {}",
                            d.kind(),
                            d.product,
                            d.serial.clone().unwrap_or_else(|| d.ecid.clone())
                        );
                        ui.checkbox(on, name);
                    }
                }
                ui.add_space(10.0);
                let find_my_on: Vec<String> = std::iter::once(&req.device)
                    .chain(req.others.iter().filter(|(_, on)| *on).map(|(d, _)| d))
                    .filter(|d| find_my.get(d.key()).copied().flatten() == Some(true))
                    .map(|d| d.serial.clone().unwrap_or_else(|| d.kind().to_string()))
                    .collect();
                if req.erase && !find_my_on.is_empty() {
                    ui.label(
                        RichText::new(trf(
                            "\u{e4e0} \"Find My\" is on ({}). After the restore the device can only be set up with the Apple ID and password of its owner. Turn it off in Settings first if the device is handed over.",
                            &[&find_my_on.join(", ")],
                        ))
                        .color(RED),
                    );
                }
                if req.erase {
                    ui.label(
                        RichText::new(
                            tr("\u{e4e0} All data on the device will be deleted. Create a backup first and make sure you know \
                             the Apple ID password (Activation Lock)."),
                        )
                        .color(ORANGE),
                    );
                } else {
                    ui.label(RichText::new(tr("Apps and data are kept. A backup is still recommended.")).weak());
                }
                ui.label(RichText::new(tr("Do not disconnect the device until it has rebooted.")).weak());
                if let Some(b) = req.device.battery.filter(|b| *b < 20) {
                    ui.label(
                        RichText::new(trf(
                            "\u{e4e0} Battery is at {} %. Charge the device first for a reliable restore.",
                            &[&b],
                        ))
                        .color(ORANGE),
                    );
                }
                if firmware::firmware_dir().is_ok_and(|d| firmware::is_cloud_synced(&d)) {
                    ui.label(
                        RichText::new(
                            tr("\u{e4e0} The firmware folder is synced with OneDrive. Pause OneDrive or choose a local \
                             folder in the settings if the restore fails."),
                        )
                        .color(ORANGE)
                        .small(),
                    );
                }
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    if ui.button(tr("Cancel")).clicked() {
                        action = Some(false);
                    }
                    let txt = if req.erase { tr("Erase & flash") } else { tr("Update") };
                    if ui.add(theme::accent_button(txt, if req.erase { DANGER } else { ACCENT }, true)).clicked() {
                        action = Some(true);
                    }
                });
            });
        match action {
            Some(true) => {
                let req = self.pending_flash.take().unwrap();
                self.start_flash(req);
            }
            Some(false) => self.pending_flash = None,
            None => {}
        }
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        });
        if let Some(path) = dropped.into_iter().find(|p| {
            p.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("ipsw"))
        }) {
            self.log(format!("Selected local firmware: {}", path.display()));
            self.selection = Some(Selection::Local(path));
            self.tab = Tab::Flash;
            self.page = FlashPage::SmartFlash;
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.process_messages();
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

/// Restores one device, retrying after the typical connection losses.
fn restore_device(
    dev: Device,
    ipsw: &Path,
    erase: bool,
    auto_retry: bool,
    out: &Out,
    prefix: &str,
) -> Result<(), String> {
    let attempts = if auto_retry { MAX_RESTORE_ATTEMPTS } else { 1 };
    let mut dev = dev;
    let mut attempt = 1;
    loop {
        if attempt > 1 {
            out.send(Msg::Log(format!("--- Attempt {attempt} of {attempts} ---")));
        }
        out.send(Msg::JobStatus(if attempt > 1 {
            format!("{prefix}Preparing device (attempt {attempt} of {attempts}) ...")
        } else {
            format!("{prefix}Preparing device ...")
        }));
        let cmd = device::restore_cmd(&dev, ipsw, erase, false).map_err(|e| format!("{e:#}"))?;
        let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let (line_out, collected) = (out.clone(), lines.clone());
        // no device queries while idevicerestore talks to the device
        let lock = device::exclusive();
        let result = device::run_streaming(cmd, move |l| {
            if let Ok(mut v) = collected.lock() {
                v.push(l.clone());
            }
            line_out.send(Msg::Log(l));
        });
        drop(lock);
        let lines = lines.lock().map(|v| v.clone()).unwrap_or_default();
        if let Some(path) = write_restore_log(&lines) {
            out.send(Msg::Log(format!("Restore log saved to {}", path.display())));
        }

        let Err(e) = result else {
            return Ok(());
        };
        let detail = match last_error_line(&lines) {
            Some(line) => format!("{line} ({e:#})"),
            None => format!("{e:#}"),
        };
        let upload_failed = lines.iter().any(|l| l.contains("Unable to upload data"));
        if attempt >= attempts || !retryable(&lines) || dev.ecid.is_empty() {
            let mut msg = if attempt > 1 {
                format!("{detail} - failed after {attempt} attempts")
            } else {
                detail
            };
            if upload_failed {
                msg.push_str(
                    ". The device does not accept data over USB. Close the Apple Devices app / iTunes, \
                     force restart the device into recovery or DFU mode, use a USB port directly on \
                     the computer and try again.",
                );
                if drivers::supported() {
                    msg.push_str(
                        " Newer iPhones often need the classic iTunes drivers for this: \
                         Toolbox \u{2192} Apple Drivers installs them.",
                    );
                }
            }
            return Err(msg);
        }
        if upload_failed {
            // A USB reset often clears a stuck recovery-mode connection.
            out.send(Msg::Log(
                "Upload failed - resetting the USB connection".into(),
            ));
            let _lock = device::exclusive();
            device::reset_recovery_usb();
            std::thread::sleep(Duration::from_secs(3));
        }

        // Typical failure: the connection to the device is lost when it
        // switches into restore mode and it boots back. Wait until it is
        // back and start over.
        out.send(Msg::Log(format!(
            "Attempt {attempt} failed: {detail}. Waiting for the device to reconnect ..."
        )));
        out.send(Msg::JobStatus(format!(
            "{prefix}Waiting for the device to reconnect ..."
        )));
        let mut found = device::wait_for_device(&dev.ecid, Duration::from_secs(60));
        if found.is_none() {
            // A device that lost the connection in restore mode keeps
            // showing the progress bar and never comes back on its own.
            let steps = Family::from_product(&dev.product)
                .map(|f| f.recovery_steps().join(" "))
                .unwrap_or_else(|| tr("Force restart the device into recovery mode.").into());
            out.send(Msg::Log(format!(
                "The device did not come back by itself. Force restart it into recovery mode: {steps}"
            )));
            out.send(Msg::JobStatus(
                tr("Force restart the device into recovery mode - Obsidia continues automatically")
                    .into(),
            ));
            found = device::wait_for_device(&dev.ecid, Duration::from_secs(600));
        }
        match found {
            Some(found) => {
                out.send(Msg::Log(format!(
                    "Device is back in {} mode, retrying in a few seconds",
                    found.mode
                )));
                dev = found;
                // give the device time to settle after reconnecting
                std::thread::sleep(Duration::from_secs(5));
            }
            None => {
                return Err(format!(
                    "{detail} - the device did not reconnect within 10 minutes. Put it into recovery or DFU mode and try again."
                ))
            }
        }
        attempt += 1;
    }
}

/// Extract a trailing percentage like "... 42.5%" from a progress line.
fn parse_percent(line: &str) -> Option<f32> {
    let end = line.rfind('%')?;
    let start = line[..end]
        .rfind(|c: char| !(c.is_ascii_digit() || c == '.'))
        .map_or(0, |i| i + 1);
    line[start..end]
        .parse::<f32>()
        .ok()
        .filter(|p| (0.0..=100.0).contains(p))
}

fn open_path(path: &Path) {
    let program = if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(program).arg(path).spawn();
}

/// Most useful error printed by idevicerestore. stdout and stderr arrive out
/// of order, so an answer from Apple's signing server wins over the generic
/// last error line.
fn last_error_line(lines: &[String]) -> Option<String> {
    if let Some(tss) = lines.iter().find(|l| l.contains("TSS server returned")) {
        let message = tss
            .split("MESSAGE=")
            .nth(1)
            .map(|m| m.trim().to_string())
            .unwrap_or_else(|| tss.trim().to_string());
        let status = tss
            .split("STATUS=")
            .nth(1)
            .and_then(|s| s.split('&').next())
            .unwrap_or("?");
        let hint = match status {
            "94" => " Apple refused to sign this firmware for this device. Make sure the version is still signed; if it is, the bundled restore tool may be outdated.",
            _ => "",
        };
        return Some(format!(
            "Apple signing server (status {status}): {message}.{hint}"
        ));
    }
    lines
        .iter()
        .rev()
        .find_map(|l| l.find("ERROR:").map(|i| l[i..].trim().to_string()))
}

/// Save the output of a restore to Documents/Obsidia/Logs.
fn write_restore_log(lines: &[String]) -> Option<PathBuf> {
    let dir = firmware::logs_dir().ok()?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let path = dir.join(format!("restore-{stamp}.log"));
    std::fs::write(&path, lines.join("\n")).ok()?;
    Some(path)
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
                "quick".to_string()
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

const MAX_RESTORE_ATTEMPTS: u32 = 3;

/// A retry only makes sense for connection problems, not if Apple refused to
/// sign the firmware or the IPSW does not fit the device.
fn retryable(lines: &[String]) -> bool {
    let fatal = [
        "TSS server returned",
        "isn't eligible",
        tr("not compatible"),
        "No matching build identity",
        "checksum",
        "Unable to open ipsw",
    ];
    !lines.iter().any(|l| fatal.iter().any(|f| l.contains(f)))
}

/// Checks before a restore so it doesn't fail halfway through.
fn preflight(ipsw: &Path) -> anyhow::Result<()> {
    let blocking = device::blocking_apple_apps();
    if !blocking.is_empty() {
        anyhow::bail!(
            "Please close {} first. It takes over devices in recovery mode, so the firmware can't be \
             uploaded.",
            blocking.join(" and ")
        );
    }
    if device::apple_service_running() == Some(false) {
        anyhow::bail!(
            "The Apple Mobile Device Service is not running. Install or repair the Apple Devices app \
             (or iTunes), or start the service in services.msc."
        );
    }
    // idevicerestore extracts the root filesystem next to the IPSW.
    let size = std::fs::metadata(ipsw).map(|m| m.len()).unwrap_or(0);
    let extracted = ipsw.with_extension("").is_dir();
    if let (Some(dir), false) = (ipsw.parent(), extracted) {
        if let Some(free) = firmware::free_space(dir) {
            let needed = size + 1024 * 1024 * 1024;
            if free < needed {
                anyhow::bail!(
                    "Not enough free disk space in {}: {} needed, {} available.",
                    dir.display(),
                    HumanBytes(needed),
                    HumanBytes(free)
                );
            }
        }
    }
    Ok(())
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
