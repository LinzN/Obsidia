//! Flashing: choosing the firmware, everything that is checked before it
//! starts, the confirmation, and the progress.

use super::*;
use crate::restore::{self, Order, Source};
use jobs::{dialog, Ended, JobKind};

/// What the Flash button will install.
#[derive(Clone, PartialEq)]
pub(super) enum Selection {
    /// Address of the firmware.
    Firmware(String),
    Local(PathBuf),
}

pub(super) struct FlashRequest {
    device: Device,
    source: Source,
    label: String,
    /// Version and models of the firmware.
    version: String,
    products: Vec<String>,
    erase: bool,
    /// Other connected devices the same firmware fits, and whether to
    /// flash them as well (one after another).
    others: Vec<(Device, bool)>,
    /// The user knows the Apple ID of a device that is locked to it.
    owner_known: bool,
    /// The firmware folder is synced with the cloud.
    synced: bool,
}

impl FlashRequest {
    fn targets(&self) -> impl Iterator<Item = &Device> {
        let others = self.others.iter().filter(|(_, on)| *on).map(|(d, _)| d);
        std::iter::once(&self.device).chain(others)
    }
}

/// Full-size progress / result view shown in place of the firmware list.
pub(super) struct FlashView {
    pub label: String,
    pub result: Option<Ended>,
}

impl App {
    fn start_flash(&mut self, req: FlashRequest) {
        let title = if req.erase {
            trf("Restore to {}", &[&req.label])
        } else {
            trf("Update to {}", &[&req.label])
        };
        let order = Order {
            targets: req.targets().cloned().collect(),
            source: req.source,
            erase: req.erase,
            retry: self.settings.auto_retry,
            debug: false,
        };
        self.flash_view = Some(FlashView {
            label: req.label,
            result: None,
        });
        self.tab = Tab::Flash;
        self.page = FlashPage::SmartFlash;
        self.start_job(JobKind::Flash, &title, move |cancel, report| {
            restore::run(order, cancel, report)
        });
    }

    /// Version, build and models of the selected firmware, or why it can't be
    /// used.
    fn selected_firmware(&self, dev: &Device) -> Result<(String, String, Vec<String>), String> {
        match &self.selection {
            None => Err(tr("Select a firmware first").into()),
            Some(Selection::Local(path)) => match self.described.get(path) {
                Some(Some(Ok(info))) => Ok((
                    info.version.clone(),
                    info.build.clone(),
                    info.products.clone(),
                )),
                Some(Some(Err(e))) => Err(e.clone()),
                _ => Err(tr("Reading the firmware file ...").into()),
            },
            Some(Selection::Firmware(url)) => match self.find_firmware(&dev.product, url) {
                Some(fw) => Ok((
                    fw.version.clone(),
                    fw.buildid.clone(),
                    vec![dev.product.clone()],
                )),
                None => Err(tr("Select a firmware for the connected device").into()),
            },
        }
    }

    /// The device, with its version even if it is in recovery mode now.
    fn with_version(devices: &Devices, dev: &Device) -> Device {
        let version = devices.version_of(dev).map(String::from);
        Device {
            version,
            ..dev.clone()
        }
    }

    /// Prepare the confirmation dialog for the current selection.
    fn request_flash(&mut self) {
        let Some(device) = self.device().cloned() else {
            return;
        };
        let Ok((version, build, mut products)) = self.selected_firmware(&device) else {
            return;
        };
        let (source, label) = match self.selection.clone() {
            Some(Selection::Local(path)) => {
                let label = format!("{version} ({build}) - {}", file_name(&path));
                (Source::File(path), label)
            }
            Some(Selection::Firmware(url)) => {
                let Some(fw) = self.find_firmware(&device.product, &url).cloned() else {
                    return;
                };
                (Source::Firmware(fw), format!("{version} ({build})"))
            }
            None => return,
        };
        let fits = |dev: &Device| match &source {
            Source::File(_) => products.contains(&dev.product),
            // the same address is listed for every model it is made for
            Source::Firmware(fw) => self.find_firmware(&dev.product, &fw.url).is_some(),
        };
        let others: Vec<(Device, bool)> = self
            .devices
            .list()
            .iter()
            .filter(|d| !d.is(&device) && !d.is_locked() && fits(d))
            .map(|d| (d.clone(), false))
            .collect();
        for d in std::iter::once(&device).chain(others.iter().map(|(d, _)| d)) {
            self.check_find_my(d);
        }
        products.extend(others.iter().map(|(d, _)| d.product.clone()));
        self.pending_flash = Some(FlashRequest {
            device,
            source,
            label,
            version,
            products,
            erase: self.erase,
            others,
            owner_known: false,
            synced: firmware::firmware_dir().is_ok_and(|d| firmware::is_cloud_synced(&d)),
        });
    }

    /// Reads the "Find My" state again each time the flash dialog opens, as
    /// it can be turned off while Obsidia is running.
    fn check_find_my(&mut self, dev: &Device) {
        if dev.mode != Mode::Normal {
            return;
        }
        let key = dev.key().to_string();
        self.find_my.insert(key.clone(), Answer::Asking);
        let dev = dev.clone();
        self.spawn(move |out| {
            let answer = jobs::answered(|| Ok(media::find_my_enabled(&dev)));
            let (state, raw) = answer.unwrap_or_else(|e| (None, e));
            out.send(Msg::Log(format!("Find My ({}): {raw}", dev.label())));
            out.send(Msg::FindMy(key, state.into()));
        });
    }

    fn find_firmware(&self, product: &str, url: &str) -> Option<&Firmware> {
        self.info(product)?.firmwares.iter().find(|f| f.url == url)
    }

    fn listed<'a>(
        lists: &'a HashMap<String, FirmwareList>,
        product: &str,
    ) -> Option<&'a [Firmware]> {
        match &lists.get(product)?.state {
            Load::Ready(info) => Some(&info.firmwares),
            _ => None,
        }
    }

    /// Why the Flash button is disabled, or `None` if flashing is possible.
    fn flash_blocker(&self) -> Option<String> {
        if !self.missing_tools.is_empty() {
            return Some(tr("Required tools are missing").into());
        }
        if self.busy() {
            return Some(tr("Another operation is running").into());
        }
        let Some(dev) = self.device() else {
            return Some(match self.devices.missing() {
                Some(gone) => trf("{} is no longer connected.", &[&gone.label()]),
                None => tr("Connect a device first").into(),
            });
        };
        if dev.is_locked() {
            return Some(tr("Unlock the device and confirm \"Trust this computer\". If that is not possible, start it in recovery mode.").into());
        }
        let (version, build, products) = match self.selected_firmware(dev) {
            Ok(firmware) => firmware,
            Err(reason) => return Some(reason),
        };
        let listed = products
            .iter()
            .filter_map(|p| self.info(p))
            .flat_map(|i| &i.firmwares)
            .find(|f| f.buildid == build);
        if listed.is_some_and(|f| !f.signed) {
            return Some(tr("Apple no longer signs this version").into());
        }
        let dev = Self::with_version(&self.devices, dev);
        restore::check_fit(&version, &products, &dev, self.erase)
            .err()
            .map(|e| e.to_string())
    }

    /// Selects an IPSW file for flashing and looks what is in it.
    pub(super) fn select_local(&mut self, path: PathBuf) {
        self.log(format!("Selected local firmware: {}", path.display()));
        self.described.insert(path.clone(), None);
        self.selection = Some(Selection::Local(path.clone()));
        self.tab = Tab::Flash;
        self.page = FlashPage::SmartFlash;
        self.spawn(move |out| {
            let info = jobs::answered(|| firmware::describe(&path));
            out.send(Msg::Described(path, info));
        });
    }

    pub(super) fn import_local_firmware(&mut self) {
        let picked = rfd::FileDialog::new()
            .set_title(tr("Import local firmware"))
            .add_filter("iOS / iPadOS firmware", &["ipsw"])
            .pick_file();
        if let Some(path) = picked {
            self.select_local(path);
        }
    }

    pub(super) fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        });
        let ipsw = |p: &PathBuf| {
            p.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("ipsw"))
        };
        match dropped.iter().find(|p| ipsw(p)) {
            Some(path) => self.select_local(path.clone()),
            None if !dropped.is_empty() => {
                let text = tr("Only firmware files (.ipsw) can be dropped here.");
                self.warn(text);
            }
            None => {}
        }
    }

    pub(super) fn smart_flash_page(&mut self, ui: &mut egui::Ui) {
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
                self.open_firmware_folder();
            }
            if ui.button(tr("\u{e036} Refresh")).clicked() {
                if let Some(p) = self.device_product() {
                    self.firmwares.remove(&p);
                }
                self.rescan();
            }
            ui.checkbox(&mut self.show_unsigned, tr("Show unsigned"));
        });
        ui.add_space(8.0);

        if let Some(Selection::Local(path)) = self.selection.clone() {
            self.local_selection_card(ui, &path);
            ui.add_space(8.0);
        }

        match self.device_product() {
            Some(product) => self.firmware_table(ui, &product, true),
            None if self.device().is_some() => empty_state(
                ui,
                "\u{e1e0}",
                tr("The device does not say which model it is"),
                tr("Unlock it and confirm \"Trust this computer\", or disconnect it and connect it again."),
                None,
            ),
            None => self.no_device_state(ui),
        }
    }

    /// The file that was chosen instead of a firmware from the list.
    fn local_selection_card(&mut self, ui: &mut egui::Ui, path: &Path) {
        theme::surface(ui, Surface::Card, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new("\u{eb08}").color(ACCENT));
                ui.label(RichText::new(tr("Local firmware:")).weak());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button(tr("\u{e4f6} Remove")).clicked() {
                        self.selection = None;
                    }
                    match self.described.get(path) {
                        Some(Some(Ok(info))) => {
                            ui.label(RichText::new(format!("{} ({})", info.version, info.build)));
                        }
                        Some(Some(Err(_))) => {
                            pill(ui, tr("Can't be used"), RED);
                        }
                        _ => {
                            ui.spinner();
                        }
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        let name = RichText::new(file_name(path)).strong();
                        ui.add(egui::Label::new(name).truncate())
                            .on_hover_text(path.display().to_string());
                    });
                });
            });
            if let Some(Some(Err(e))) = self.described.get(path) {
                ui.label(RichText::new(e).color(RED).small());
            }
        });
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
            ui.add_space((avail * 0.10).max(10.0));

            // Hero image: the Obsidia logo, with a status badge.
            let size = 170.0;
            let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
            if let Some(logo) = &self.logo {
                egui::Image::new(logo).paint_at(ui, rect);
            }
            let badge = match &result {
                Some(Ended::Done(_)) => Some((GREEN, "\u{e182}")),
                Some(Ended::Stopped(_)) => Some((ORANGE, "\u{e46c}")),
                Some(Ended::Failed(_)) => Some((DANGER, "\u{e4f6}")),
                None => None,
            };
            if let Some((color, icon)) = badge {
                let center = rect.right_bottom() - egui::vec2(18.0, 18.0);
                ui.painter().circle_filled(center, 22.0, color);
                ui.painter().text(
                    center,
                    egui::Align2::CENTER_CENTER,
                    icon,
                    egui::FontId::proportional(23.0),
                    Color32::WHITE,
                );
            }

            ui.add_space(28.0);
            let width = (ui.available_width() * 0.7).min(640.0);
            let bar = |value: f32, color: Color32| {
                egui::ProgressBar::new(value)
                    .desired_width(width)
                    .desired_height(8.0)
                    .fill(color)
            };
            let mut finished = |ui: &mut egui::Ui, button: &str| {
                ui.add_space(14.0);
                let button = theme::accent_button(button, ACCENT, true);
                if ui.add(button.min_size(egui::vec2(160.0, 34.0))).clicked() {
                    close = true;
                }
            };
            // errors can be several lines long
            let message = |ui: &mut egui::Ui, text: RichText| {
                ui.scope(|ui| {
                    ui.set_max_width(width.max(420.0));
                    ui.add(egui::Label::new(text).wrap());
                });
            };
            let weak = |text: &str| RichText::new(text).weak();
            match (&result, &self.job) {
                (None, Some(job)) => {
                    ui.add(match job.percent {
                        Some(p) => bar(p / 100.0, ACCENT),
                        None => bar(0.0, ACCENT).animate(true),
                    });
                    ui.add_space(14.0);
                    ui.label(
                        RichText::new(trf("Flashing {}", &[&label]))
                            .size(17.0)
                            .strong(),
                    );
                    ui.add_space(4.0);
                    if job.action {
                        message(ui, RichText::new(&job.status).color(ORANGE));
                    } else {
                        message(ui, weak(&job.status));
                        ui.add(egui::Label::new(weak(&job.detail).small()).truncate());
                        ui.add_space(10.0);
                        ui.label(
                            RichText::new(tr("Do not disconnect the device."))
                                .color(ORANGE)
                                .small(),
                        );
                    }
                    ui.add_space(14.0);
                    self.cancel_button(ui);
                }
                (Some(Ended::Done(text)), _) => {
                    ui.add(bar(1.0, GREEN));
                    ui.add_space(14.0);
                    ui.label(theme::title(tr("Congratulations!"), 18.0));
                    message(ui, weak(text));
                    finished(ui, tr("Done"));
                }
                (Some(Ended::Stopped(text)), _) => {
                    ui.add(bar(1.0, ORANGE));
                    ui.add_space(14.0);
                    ui.label(theme::title(tr("Flashing stopped"), 18.0));
                    message(ui, weak(text));
                    finished(ui, tr("Back"));
                }
                (Some(Ended::Failed(text)), _) => {
                    ui.add(bar(1.0, DANGER));
                    ui.add_space(14.0);
                    ui.label(theme::title(tr("Flashing failed"), 18.0).color(RED));
                    egui::ScrollArea::vertical()
                        .max_height((ui.available_height() - 110.0).max(60.0))
                        .show(ui, |ui| message(ui, weak(text)));
                    finished(ui, tr("Back"));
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
    pub(super) fn device_side_panel(&mut self, ui: &mut egui::Ui) {
        let Some(dev) = self.device().cloned() else {
            self.no_device_panel(ui);
            return;
        };
        if dev.product != "?" {
            self.ensure_firmwares(&dev.product);
        }
        let model = self
            .model_name(&dev.product)
            .unwrap_or(dev.kind())
            .to_string();

        // The Flash button stays visible, with the reason if it is disabled;
        // everything above it scrolls when the window is too low.
        const BUTTON: f32 = 42.0;
        let blocker = self.flash_blocker();
        let reason = blocker.as_ref().map(|text| {
            ui.painter().layout(
                text.clone(),
                egui::TextStyle::Small.resolve(ui.style()),
                theme::TEXT_WEAK,
                ui.available_width(),
            )
        });
        let footer = BUTTON + 12.0 + reason.map_or(0.0, |g| g.size().y + 8.0);
        let height = (ui.available_height() - footer).max(80.0);
        egui::ScrollArea::vertical()
            .max_height(height)
            .auto_shrink([false, false])
            .show(ui, |ui| self.device_side_details(ui, &dev, &model));

        // Flash button pinned to the bottom of the panel.
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
            let flashing = self.job.as_ref().is_some_and(|j| j.kind == JobKind::Flash);
            let label = if flashing {
                tr("Flashing ...")
            } else {
                tr("\u{e2de}  Flash")
            };
            let button = theme::accent_button(label, ACCENT, blocker.is_none())
                .min_size(egui::vec2(ui.available_width(), BUTTON));
            if ui.add_enabled(blocker.is_none(), button).clicked() {
                self.request_flash();
            }
            if let Some(reason) = blocker {
                ui.add(egui::Label::new(RichText::new(reason).small().weak()).wrap());
            }
        });
    }

    /// Side panel while the selected device is not connected.
    fn no_device_panel(&mut self, ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(30.0);
            device_picture(ui, "iPhone", 132.0, false);
            ui.add_space(14.0);
            ui.label(theme::title(tr("No device"), 16.0));
            if self.devices.list().is_empty() {
                ui.label(RichText::new(tr("Connect via USB")).weak());
            } else {
                ui.label(RichText::new(tr("Choose a device:")).weak());
                ui.add_space(8.0);
                self.device_buttons(ui);
            }
        });
    }

    /// One button per connected device, to choose one.
    pub(super) fn device_buttons(&mut self, ui: &mut egui::Ui) {
        for dev in self.devices.list().to_vec() {
            let text = format!("{} [{}]", dev.label(), dev.mode);
            if ui.button(text).clicked() {
                self.select_device(&dev);
            }
        }
    }

    pub(super) fn select_device(&mut self, dev: &Device) {
        self.devices.select(dev);
        // a file stays selected, it is checked against the new device
        if matches!(self.selection, Some(Selection::Firmware(_))) {
            self.selection = None;
        }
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

        if self.devices.list().len() > 1 {
            ui.add_enabled_ui(!self.busy(), |ui| {
                egui::ComboBox::from_id_salt("device_select")
                    .selected_text(model)
                    .width(ui.available_width())
                    .show_ui(ui, |ui| {
                        for d in self.devices.list().to_vec() {
                            let text = format!("{} [{}]", d.label(), d.mode);
                            let current = self.devices.is_current(&d);
                            if ui.selectable_label(current, text).clicked() && !current {
                                self.select_device(&d);
                            }
                        }
                    });
            });
        } else {
            ui.vertical_centered(|ui| ui.label(theme::title(model, 18.0)));
        }
        if dev.name != model && !matches!(dev.name.as_str(), "-" | "?" | "") {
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

    pub(super) fn flash_dialog(&mut self, ctx: &egui::Context) {
        let Some(req) = &mut self.pending_flash else {
            return;
        };
        // the devices as they are now, they can be unplugged or restarted
        // while the dialog is open
        let mut gone = Vec::new();
        for dev in std::iter::once(&mut req.device).chain(req.others.iter_mut().map(|(d, _)| d)) {
            match self.devices.find(dev) {
                Some(now) => *dev = Self::with_version(&self.devices, now),
                None => gone.push(dev.label()),
            }
        }
        let mut problems: Vec<String> = Vec::new();
        for dev in req.targets() {
            if gone.contains(&dev.label()) {
                problems.push(trf("{} is no longer connected.", &[&dev.label()]));
            } else if let Err(e) = restore::check_fit(&req.version, &req.products, dev, req.erase) {
                problems.push(e.to_string());
            }
        }
        // an erased device can only be set up again by its owner
        let mut owned = Vec::new();
        let mut checking = false;
        if req.erase {
            for dev in req.targets().filter(|d| d.mode == Mode::Normal) {
                match self.find_my.get(dev.key()) {
                    Some(Answer::Yes) => owned.push(dev.label()),
                    Some(Answer::Asking) => checking = true,
                    _ => {}
                }
            }
        }

        // whether this version is older can only be seen if the installed one
        // is known
        let newest = |dev: &Device| {
            let list = Self::listed(&self.firmwares, &dev.product);
            list.is_some_and(|all| {
                let version = firmware::version_key(&req.version);
                all.iter()
                    .all(|f| firmware::version_key(&f.version) <= version)
            })
        };
        let unknown: Vec<String> = req
            .targets()
            .filter(|d| !req.erase && d.version.is_none() && !newest(d))
            .map(Device::label)
            .collect();

        let mut action = None;
        dialog(ctx, "flash_confirm", 460.0, |ui| {
            ui.heading(tr("Flash firmware"));
            ui.add_space(8.0);
            egui::Grid::new("flash_info")
                .num_columns(2)
                .spacing([12.0, 4.0])
                .show(ui, |ui| {
                    let mut row = |name: &str, value: RichText| {
                        ui.label(RichText::new(name).weak());
                        ui.add(egui::Label::new(value).wrap());
                        ui.end_row();
                    };
                    row(tr("Device"), RichText::new(req.device.label()).strong());
                    if !req.device.ecid.is_empty() {
                        row("ECID", RichText::new(&req.device.ecid));
                    }
                    if let Some(v) = &req.device.version {
                        row(tr("Installed"), RichText::new(v));
                    }
                    row(tr("Firmware"), RichText::new(&req.label).strong());
                    let mode = if req.erase {
                        tr("Erase (clean restore)")
                    } else {
                        tr("Keep data (update)")
                    };
                    row(tr("Mode"), RichText::new(mode));
                });
            if !req.others.is_empty() {
                ui.add_space(10.0);
                ui.label(
                    RichText::new(tr("Also flash these devices (one after another)")).strong(),
                );
                for (d, on) in &mut req.others {
                    ui.checkbox(on, d.label());
                }
            }
            ui.add_space(10.0);
            for problem in &problems {
                ui.label(RichText::new(format!("\u{e4e0} {problem}")).color(RED));
            }
            if !owned.is_empty() {
                ui.label(
                    RichText::new(trf(
                        "\u{e4e0} \"Find My\" is on: {}. After the restore the device can only be set up with the Apple ID and password of its owner. Turn it off in Settings first if the device is handed over.",
                        &[&owned.join(", ")],
                    ))
                    .color(RED),
                );
                ui.checkbox(
                    &mut req.owner_known,
                    tr("The Apple ID and password of the owner are known"),
                );
            }
            if req.erase {
                ui.label(
                    RichText::new(tr("\u{e4e0} All data on the device will be deleted. Create a backup first and make sure you know \
                                      the Apple ID password (Activation Lock)."))
                    .color(ORANGE),
                );
            } else {
                ui.label(
                    RichText::new(tr("Apps and data are kept. A backup is still recommended."))
                        .weak(),
                );
            }
            if !unknown.is_empty() {
                ui.label(
                    RichText::new(trf(
                        "\u{e4e0} In recovery mode the installed version is not known: {}. If it is newer than {}, all data will be lost.",
                        &[&unknown.join(", "), &req.version],
                    ))
                    .color(ORANGE),
                );
            }
            ui.label(
                RichText::new(tr("Do not disconnect the device until it has rebooted.")).weak(),
            );
            if let Some(b) = req
                .targets()
                .filter_map(|d| d.battery)
                .filter(|b| *b < 20)
                .min()
            {
                ui.label(
                    RichText::new(trf(
                        "\u{e4e0} Battery is at {} %. Charge the device first for a reliable restore.",
                        &[&b],
                    ))
                    .color(ORANGE),
                );
            }
            if req.synced {
                ui.label(
                    RichText::new(tr("\u{e4e0} The firmware folder is synced with OneDrive. Pause OneDrive or choose a local \
                                      folder in the settings if the restore fails."))
                    .color(ORANGE)
                    .small(),
                );
            }
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                if ui.button(tr("Cancel")).clicked() {
                    action = Some(false);
                }
                let (text, color) = if req.erase {
                    (tr("Erase & flash"), DANGER)
                } else {
                    (tr("Update"), ACCENT)
                };
                let ready =
                    problems.is_empty() && !checking && (owned.is_empty() || req.owner_known);
                let button = theme::accent_button(text, color, ready);
                if ui.add_enabled(ready, button).clicked() {
                    action = Some(true);
                }
                if checking {
                    ui.spinner();
                    ui.label(RichText::new(tr("Checking \"Find My\" ...")).weak().small());
                }
            });
        });
        match action {
            Some(true) => {
                if let Some(req) = self.pending_flash.take() {
                    self.start_flash(req);
                }
            }
            Some(false) => self.pending_flash = None,
            None => {}
        }
    }
}
