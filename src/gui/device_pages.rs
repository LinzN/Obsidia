//! Device tab: backups, apps, photos & media and the live console.

use super::*;
use crate::apps;
use crate::backup::{self, BackupInfo};
use crate::media;
use std::collections::VecDeque;
use std::sync::Mutex;

/// Lines kept in the console.
const CONSOLE_LIMIT: usize = 5000;
const INCOMPLETE: &str =
    "The backup is incomplete and can't be restored. Back up again to complete it.";

#[derive(PartialEq, Clone, Copy)]
pub(super) enum DevicePage {
    Overview,
    Backups,
    Apps,
    Media,
    Console,
}

pub(super) struct AppsState {
    pub list: Option<Result<Vec<apps::App>, String>>,
    pub loading: bool,
}

/// The dialogs belong to the device they were opened for, not to the one that
/// happens to be selected when they are confirmed.
pub(super) struct RestoreDialog {
    pub target: Device,
    pub backup: BackupInfo,
    pub password: String,
}

pub(super) struct EncryptionDialog {
    pub device: Device,
    pub enable: bool,
    pub password: String,
    pub repeat: String,
}

pub(super) struct Console {
    pub device: Device,
    pub log: Option<media::SysLog>,
    pub lines: Arc<Mutex<VecDeque<String>>>,
    /// Set when the log stopped by itself, with the reason.
    pub ended: Arc<Mutex<Option<String>>>,
    pub stopped: Option<String>,
    pub filter: String,
    pub paused: Option<Vec<String>>,
}

impl App {
    pub(super) fn device_sidebar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);
        section_label(ui, tr("DEVICE"));
        let pages = [
            (DevicePage::Overview, tr("\u{e1e0}  Overview")),
            (DevicePage::Backups, tr("\u{e248}  Backups")),
            (DevicePage::Apps, tr("\u{e464}  Apps")),
            (DevicePage::Media, tr("\u{e2ca}  Photos & Media")),
            (DevicePage::Console, tr("\u{eae8}  Console")),
        ];
        for (page, label) in pages {
            if nav_button(ui, label, self.device_page == page).clicked() {
                self.device_page = page;
                if page == DevicePage::Backups {
                    self.load_backups();
                }
            }
        }
        self.sidebar_footer(ui);
    }

    pub(super) fn device_content(&mut self, ui: &mut egui::Ui) {
        match self.device_page {
            DevicePage::Overview => {
                self.device_tab(ui);
            }
            DevicePage::Backups => self.backups_page(ui),
            DevicePage::Apps => self.apps_page(ui),
            DevicePage::Media => self.media_page(ui),
            DevicePage::Console => self.console_page(ui),
        }
    }

    /// Selected device if it runs normally, otherwise shows a hint.
    fn normal_device(&mut self, ui: &mut egui::Ui) -> Option<Device> {
        match self.device() {
            Some(d) if d.is_locked() => {
                empty_state(
                    ui,
                    "\u{e2fe}",
                    tr("Device is locked"),
                    tr("Unlock the device and confirm \"Trust this computer\"."),
                    None,
                );
                None
            }
            Some(d) if d.mode == Mode::Normal => Some(d.clone()),
            Some(_) => {
                empty_state(
                    ui,
                    "\u{e1e0}",
                    tr("Device is in recovery or DFU mode"),
                    tr("This needs the device started normally and trusting this computer."),
                    None,
                );
                None
            }
            None => {
                self.no_device_state(ui);
                None
            }
        }
    }

    // ----- Backups -------------------------------------------------------

    pub(super) fn load_backups(&mut self) {
        if self.backups_loading {
            return;
        }
        self.backups_loading = true;
        let dir = self.backup_dir();
        self.spawn(move |out| {
            let list = answered(|| Ok(backup::list(&dir))).unwrap_or_default();
            out.send(Msg::Backups(dir, list));
        });
    }

    /// Asks the device whether it encrypts its backups.
    fn check_encryption(&mut self, dev: &Device) {
        let key = dev.key().to_string();
        self.encryption.insert(key.clone(), Answer::Asking);
        let dev = dev.clone();
        self.spawn(move |out| {
            let state = answered(|| Ok(backup::encryption_enabled(&dev))).unwrap_or(None);
            out.send(Msg::Encryption(key, state.into()));
        });
    }

    fn backups_page(&mut self, ui: &mut egui::Ui) {
        page_title(
            ui,
            tr("Backups"),
            tr("Back up a device, restore a backup or manage the backups on this computer."),
        );
        if self.backups.is_none() && !self.backups_loading {
            self.load_backups();
        }
        let dev = self
            .device()
            .filter(|d| d.mode == Mode::Normal && !d.is_locked())
            .cloned();
        let busy = self.busy();

        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    dev.is_some() && !busy,
                    theme::accent_button(
                        tr("\u{e248}  Back up now"),
                        ACCENT,
                        dev.is_some() && !busy,
                    ),
                )
                .on_disabled_hover_text(tr("Connect a device that is started normally"))
                .clicked()
            {
                if let Some(d) = dev.clone() {
                    self.start_backup(d);
                }
            }
            if ui.button(tr("\u{e256}  Open folder")).clicked() {
                self.open_folder(&self.backup_dir());
            }
            if ui
                .add_enabled(
                    !self.backups_loading,
                    egui::Button::new(tr("\u{e094}  Refresh")),
                )
                .clicked()
            {
                self.load_backups();
            }
            if self.backups_loading {
                ui.spinner();
            }
        });

        // backup encryption of the connected device
        if let Some(d) = &dev {
            if !busy && !self.encryption.contains_key(d.key()) {
                self.check_encryption(d);
            }
            let answer = self.encryption.get(d.key()).copied();
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                match answer {
                    Some(Answer::Yes) => {
                        ui.label(RichText::new(tr("\u{e2fe}  Backups of this device are encrypted")).color(GREEN));
                        if ui.add_enabled(!busy, egui::Button::new(tr("Turn off"))).clicked() {
                            self.enc_dialog = Some(EncryptionDialog {
                                device: d.clone(),
                                enable: false,
                                password: String::new(),
                                repeat: String::new(),
                            });
                        }
                    }
                    Some(Answer::No) => {
                        ui.label(
                            RichText::new(tr("Backups are not encrypted - passwords, Health and Wi-Fi data are left out."))
                                .weak(),
                        );
                        if ui.add_enabled(!busy, egui::Button::new(tr("Encrypt backups"))).clicked() {
                            self.enc_dialog = Some(EncryptionDialog {
                                device: d.clone(),
                                enable: true,
                                password: String::new(),
                                repeat: String::new(),
                            });
                        }
                    }
                    Some(Answer::Unknown) => {
                        ui.label(
                            RichText::new(tr("The device did not tell whether its backups are encrypted."))
                                .color(ORANGE),
                        );
                        if ui.add_enabled(!busy, egui::Button::new(tr("Try again"))).clicked() {
                            self.check_encryption(d);
                        }
                    }
                    Some(Answer::Asking) | None => {
                        ui.label(RichText::new(tr("Checking backup encryption ...")).weak());
                    }
                }
            });
        }
        ui.add_space(10.0);

        let Some(list) = self.backups.clone() else {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(tr("Reading backups ..."));
            });
            return;
        };
        if list.is_empty() {
            empty_state(
                ui,
                "\u{e248}",
                tr("No backups yet"),
                &trf("Backups are stored in {}.", &[&self.backup_dir().display()]),
                None,
            );
            return;
        }

        let mut restore = None;
        let mut delete = None;
        let mut show = None;
        TableBuilder::new(ui)
            .striped(true)
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::remainder().at_least(160.0).clip(true))
            .column(Column::auto().at_least(90.0))
            .column(Column::auto().at_least(130.0))
            .column(Column::auto().at_least(80.0))
            .column(Column::auto().at_least(220.0))
            .header(26.0, |mut h| {
                for t in [tr("Device"), "iOS", tr("Date"), tr("Size"), ""] {
                    h.col(|ui| table_header(ui, t));
                }
            })
            .body(|body| {
                body.rows(52.0, list.len(), |mut row| {
                    let b = &list[row.index()];
                    row.col(|ui| {
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 1.0;
                            ui.add_space(7.0);
                            let lock = if b.encrypted { "\u{e2fe} " } else { "" };
                            let name = format!("{lock}{}", b.device_name);
                            ui.add(egui::Label::new(name).truncate());
                            let model = format!("{}  {}", b.product, b.serial);
                            let model = RichText::new(model).small().weak();
                            ui.add(egui::Label::new(model).truncate());
                        });
                    });
                    row.col(|ui| {
                        ui.label(&b.version);
                    });
                    row.col(|ui| {
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 1.0;
                            ui.add_space(if b.complete { 16.0 } else { 7.0 });
                            ui.label(&b.date);
                            if !b.complete {
                                ui.label(RichText::new(tr("Incomplete")).small().color(ORANGE))
                                    .on_hover_text(tr(INCOMPLETE));
                            }
                        });
                    });
                    row.col(|ui| {
                        ui.label(HumanBytes(b.size).to_string());
                    });
                    row.col(|ui| {
                        ui.horizontal(|ui| {
                            let hint = if b.complete {
                                tr("Connect the target device")
                            } else {
                                tr(INCOMPLETE)
                            };
                            if ui
                                .add_enabled(
                                    dev.is_some() && b.complete && !busy,
                                    egui::Button::new(tr("\u{e08a}  Restore")),
                                )
                                .on_disabled_hover_text(hint)
                                .clicked()
                            {
                                restore = Some(b.clone());
                            }
                            if ui
                                .button("\u{e256}")
                                .on_hover_text(tr("Show in folder"))
                                .clicked()
                            {
                                show = Some(b.dir.clone());
                            }
                            if ui
                                .add_enabled(!busy, egui::Button::new("\u{e4a6}"))
                                .on_hover_text(tr("Delete backup"))
                                .clicked()
                            {
                                delete = Some(b.clone());
                            }
                        });
                    });
                });
            });
        if let Some(dir) = show {
            self.open_folder(&dir);
        }
        if let (Some(b), Some(target)) = (restore, dev) {
            self.backup_restore = Some(RestoreDialog {
                target,
                backup: b,
                password: String::new(),
            });
        }
        if let Some(b) = delete {
            self.confirm_delete_backup = Some(b);
        }
    }

    pub(super) fn backup_dialogs(&mut self, ctx: &egui::Context) {
        self.restore_dialog(ctx);
        self.delete_backup_dialog(ctx);
        self.encryption_dialog(ctx);
    }

    fn restore_dialog(&mut self, ctx: &egui::Context) {
        let busy = self.busy();
        let Some(dlg) = &mut self.backup_restore else {
            return;
        };
        let connected = self
            .devices
            .find(&dlg.target)
            .is_some_and(|d| d.mode == Mode::Normal);
        let (mut close, mut start) = (false, false);
        dialog(ctx, "backup_restore", 440.0, |ui| {
            ui.heading(tr("Restore backup"));
            ui.add_space(8.0);
            let backup = &dlg.backup;
            ui.label(trf(
                "Backup of {} ({}, iOS {}) from {}",
                &[
                    &backup.device_name,
                    &backup.product,
                    &backup.version,
                    &backup.date,
                ],
            ));
            ui.label(
                RichText::new(trf(
                    "Target: {}, {}",
                    &[&dlg.target.label(), &dlg.target.product],
                ))
                .strong(),
            );
            ui.add_space(8.0);
            ui.label(
                RichText::new(
                    tr("\u{e4e0} Apps, data and settings on the device are replaced by the backup. Turn off \
                     \"Find My\" on the device first. The device restarts when the restore is done."),
                )
                .color(ORANGE),
            );
            if dlg.backup.encrypted {
                ui.add_space(8.0);
                ui.label(tr("Backup password"));
                ui.add(egui::TextEdit::singleline(&mut dlg.password).password(true));
            }
            if !connected {
                ui.add_space(8.0);
                ui.label(RichText::new(tr("This device is no longer connected.")).color(RED));
            }
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                close = ui.button(tr("Cancel")).clicked();
                let ok = connected && !busy && (!dlg.backup.encrypted || !dlg.password.is_empty());
                let button = theme::accent_button(tr("Restore"), DANGER, ok);
                start = ui.add_enabled(ok, button).clicked();
            });
        });
        if !close && !start {
            return;
        }
        let Some(dlg) = self.backup_restore.take().filter(|_| start) else {
            return;
        };
        self.start_job(
            JobKind::Restore,
            tr("Restore backup"),
            move |cancel, report| {
                report.status(trf(
                    "Restoring the backup to {} ...",
                    &[&dlg.target.label()],
                ));
                backup::restore(&dlg.target, &dlg.backup, &dlg.password, cancel, report)?;
                Ok(tr("Backup restored - the device restarts now.").into())
            },
        );
    }

    fn delete_backup_dialog(&mut self, ctx: &egui::Context) {
        let Some(b) = &self.confirm_delete_backup else {
            return;
        };
        let (mut close, mut delete) = (false, false);
        let busy = self.busy();
        dialog(ctx, "backup_delete", 400.0, |ui| {
            ui.heading(tr("Delete backup?"));
            ui.add_space(8.0);
            ui.label(trf(
                "The backup of {} from {} ({}) is removed from this computer.",
                &[&b.device_name, &b.date, &HumanBytes(b.size)],
            ));
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                close = ui.button(tr("Cancel")).clicked();
                let button = theme::accent_button(tr("Delete"), DANGER, !busy);
                delete = ui.add_enabled(!busy, button).clicked();
            });
        });
        if !close && !delete {
            return;
        }
        if let Some(b) = self.confirm_delete_backup.take().filter(|_| delete) {
            self.start_job(JobKind::Fixed, tr("Delete backup"), move |_, report| {
                backup::delete(&b)?;
                report.log(format!("Deleted {}", b.dir.display()));
                Ok(trf("The backup of {} was deleted.", &[&b.device_name]))
            });
        }
    }

    fn encryption_dialog(&mut self, ctx: &egui::Context) {
        let busy = self.busy();
        let Some(dlg) = &mut self.enc_dialog else {
            return;
        };
        let connected = self
            .devices
            .find(&dlg.device)
            .is_some_and(|d| d.mode == Mode::Normal);
        let (mut close, mut apply) = (false, false);
        dialog(ctx, "backup_encryption", 420.0, |ui| {
            ui.heading(if dlg.enable {
                tr("Encrypt backups")
            } else {
                tr("Turn off encryption")
            });
            ui.label(RichText::new(dlg.device.label()).weak());
            ui.add_space(8.0);
            if dlg.enable {
                ui.label(
                    tr("Encrypted backups also contain saved passwords, Wi-Fi settings and Health data. \
                     Without the password the backup cannot be restored."),
                );
                ui.add_space(8.0);
                ui.label(tr("New password"));
                ui.add(egui::TextEdit::singleline(&mut dlg.password).password(true));
                ui.label(tr("Repeat password"));
                ui.add(egui::TextEdit::singleline(&mut dlg.repeat).password(true));
                if !dlg.repeat.is_empty() && dlg.password != dlg.repeat {
                    ui.label(RichText::new(tr("The passwords are different.")).color(RED));
                }
            } else {
                ui.label(tr(
                    "Enter the current backup password. The device may ask for its passcode.",
                ));
                ui.add_space(8.0);
                ui.add(egui::TextEdit::singleline(&mut dlg.password).password(true));
            }
            if !connected {
                ui.add_space(8.0);
                ui.label(RichText::new(tr("This device is no longer connected.")).color(RED));
            }
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                close = ui.button(tr("Cancel")).clicked();
                let ok = connected
                    && !busy
                    && !dlg.password.is_empty()
                    && (!dlg.enable || dlg.password == dlg.repeat);
                let button = theme::accent_button(tr("Apply"), ACCENT, ok);
                apply = ui.add_enabled(ok, button).clicked();
            });
        });
        if !close && !apply {
            return;
        }
        let Some(dlg) = self.enc_dialog.take().filter(|_| apply) else {
            return;
        };
        self.start_job(
            JobKind::Harmless,
            tr("Backup encryption"),
            move |cancel, report| {
                report.status(tr(
                    "Confirm the change on the device if it asks for the passcode ...",
                ));
                backup::set_encryption(&dlg.device, dlg.enable, &dlg.password, cancel, report)?;
                Ok(if dlg.enable {
                    tr("Backups of this device are now encrypted.").into()
                } else {
                    tr("Backup encryption turned off.").into()
                })
            },
        );
    }

    // ----- Apps ----------------------------------------------------------

    fn load_apps(&mut self, dev: &Device) {
        let key = dev.key().to_string();
        let state = self.apps.entry(key.clone()).or_insert(AppsState {
            list: None,
            loading: false,
        });
        if state.loading {
            return;
        }
        state.loading = true;
        let dev = dev.clone();
        self.spawn(move |out| {
            let res = answered(|| apps::list(&dev));
            out.send(Msg::Apps(key, res));
        });
    }

    fn apps_page(&mut self, ui: &mut egui::Ui) {
        page_title(ui, tr("Apps"), tr("Apps installed on the device."));
        let Some(dev) = self.normal_device(ui) else {
            return;
        };
        let busy = self.busy();
        if !self.apps.contains_key(dev.key()) && !busy {
            self.load_apps(&dev);
        }
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    !busy,
                    theme::accent_button(tr("\u{e4c0}  Install .ipa"), ACCENT, !busy),
                )
                .clicked()
            {
                if let Some(path) = rfd::FileDialog::new()
                    .add_filter(tr("iOS app"), &["ipa"])
                    .pick_file()
                {
                    let d = dev.clone();
                    let name = file_name(&path);
                    let title = trf("Install {}", &[&name]);
                    self.start_job(JobKind::Harmless, &title, move |cancel, report| {
                        report.status(trf("Installing {} ...", &[&name]));
                        apps::install(&d, &path, cancel, report)?;
                        Ok(trf("{} installed.", &[&name]))
                    });
                }
            }
            let loading = self.apps.get(dev.key()).is_some_and(|a| a.loading);
            if ui
                .add_enabled(
                    !loading && !busy,
                    egui::Button::new(tr("\u{e094}  Refresh")),
                )
                .clicked()
            {
                self.load_apps(&dev);
            }
            if loading {
                ui.spinner();
            }
            ui.add_space(12.0);
            ui.add(
                egui::TextEdit::singleline(&mut self.apps_filter)
                    .hint_text(tr("\u{e30c}  Search apps"))
                    .desired_width(220.0),
            );
        });
        ui.add_space(10.0);

        let list = match self.apps.get(dev.key()).and_then(|a| a.list.clone()) {
            None if busy => {
                ui.label(RichText::new(tr("Another operation is running")).weak());
                return;
            }
            None => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(tr("Reading apps ..."));
                });
                return;
            }
            Some(Err(e)) => {
                ui.label(RichText::new(format!("\u{e4e0}  {e}")).color(ORANGE));
                return;
            }
            Some(Ok(list)) => list,
        };
        let filter = self.apps_filter.to_lowercase();
        let shown: Vec<&apps::App> = list
            .iter()
            .filter(|a| {
                filter.is_empty()
                    || a.name.to_lowercase().contains(&filter)
                    || a.bundle_id.to_lowercase().contains(&filter)
            })
            .collect();
        let total: u64 = list.iter().filter_map(|a| a.size).sum();
        ui.label(
            RichText::new(trf(
                "{} apps, {} in total",
                &[&list.len(), &HumanBytes(total)],
            ))
            .weak()
            .small(),
        );
        ui.add_space(4.0);
        let mut remove = None;
        TableBuilder::new(ui)
            .striped(true)
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::remainder().at_least(200.0).clip(true))
            .column(Column::auto().at_least(80.0))
            .column(Column::auto().at_least(90.0))
            .column(Column::auto().at_least(150.0))
            .header(26.0, |mut h| {
                for t in [tr("App"), tr("Version"), tr("Size"), ""] {
                    h.col(|ui| table_header(ui, t));
                }
            })
            .body(|body| {
                body.rows(52.0, shown.len(), |mut row| {
                    let a = shown[row.index()];
                    row.col(|ui| {
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 1.0;
                            ui.add_space(7.0);
                            ui.add(egui::Label::new(&a.name).truncate());
                            let id = RichText::new(&a.bundle_id).small().weak();
                            ui.add(egui::Label::new(id).truncate());
                        });
                    });
                    row.col(|ui| {
                        ui.label(&a.version);
                    });
                    row.col(|ui| {
                        ui.label(
                            a.size
                                .map(|s| HumanBytes(s).to_string())
                                .unwrap_or_default(),
                        );
                    });
                    row.col(|ui| {
                        if ui
                            .add_enabled(!busy, egui::Button::new(tr("\u{e4a6}  Uninstall")))
                            .clicked()
                        {
                            remove = Some(a.clone());
                        }
                    });
                });
            });
        if let Some(a) = remove {
            self.confirm_uninstall = Some((dev, a));
        }
    }

    pub(super) fn apps_dialog(&mut self, ctx: &egui::Context) {
        let Some((dev, app)) = &self.confirm_uninstall else {
            return;
        };
        let connected = self
            .devices
            .find(dev)
            .is_some_and(|d| d.mode == Mode::Normal);
        let ok = connected && !self.busy();
        let (mut close, mut remove) = (false, false);
        dialog(ctx, "app_uninstall", 400.0, |ui| {
            ui.heading(trf("Uninstall {}?", &[&app.name]));
            ui.add_space(8.0);
            ui.label(trf(
                "The app and its data are removed from {}.",
                &[&dev.label()],
            ));
            if !connected {
                ui.add_space(8.0);
                ui.label(RichText::new(tr("This device is no longer connected.")).color(RED));
            }
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                close = ui.button(tr("Cancel")).clicked();
                let button = theme::accent_button(tr("Uninstall"), DANGER, ok);
                remove = ui.add_enabled(ok, button).clicked();
            });
        });
        if !close && !remove {
            return;
        }
        if let Some((dev, app)) = self.confirm_uninstall.take().filter(|_| remove) {
            let title = trf("Uninstall {}", &[&app.name]);
            self.start_job(JobKind::Harmless, &title, move |cancel, report| {
                apps::uninstall(&dev, &app.bundle_id, cancel, report)?;
                Ok(trf("{} uninstalled.", &[&app.name]))
            });
        }
    }

    // ----- Photos & media ------------------------------------------------

    fn media_page(&mut self, ui: &mut egui::Ui) {
        page_title(
            ui,
            tr("Photos & Media"),
            tr("Copy photos and crash reports to this computer or take a screenshot."),
        );
        let Some(dev) = self.normal_device(ui) else {
            return;
        };
        let busy = self.busy();
        tile_grid(ui, |ui| {
            if tool_tile(
                ui,
                "\u{e2ca}",
                tr("Export photos"),
                tr("Copy the camera roll"),
                !busy,
            ) {
                let d = dev.clone();
                self.start_job(
                    JobKind::Harmless,
                    tr("Export photos"),
                    move |cancel, report| {
                        let (dir, files, size) = media::export_photos(&d, cancel, report)?;
                        if files == 0 {
                            return Ok(tr("There are no photos on the device.").into());
                        }
                        system::open(&dir);
                        Ok(trf(
                            "{} files ({}) copied to {}",
                            &[&files, &HumanBytes(size), &dir.display()],
                        ))
                    },
                );
            }
            if tool_tile(
                ui,
                "\u{e10e}",
                tr("Screenshot"),
                tr("Capture the screen"),
                !busy,
            ) {
                let d = dev.clone();
                self.start_job(JobKind::Fixed, tr("Screenshot"), move |_, _| {
                    let path = media::screenshot(&d)?;
                    system::open(&path);
                    Ok(trf("Screenshot saved to {}", &[&path.display()]))
                });
            }
            if tool_tile(
                ui,
                "\u{e4e0}",
                tr("Crash reports"),
                tr("Copy app and system crashes"),
                !busy,
            ) {
                let d = dev.clone();
                self.start_job(
                    JobKind::Harmless,
                    tr("Crash reports"),
                    move |cancel, report| {
                        report.status(tr("Copying crash reports ..."));
                        let (dir, copied, skipped) = media::crash_reports(&d, cancel, report)?;
                        if copied == 0 {
                            return Ok(tr("There are no crash reports on the device.").into());
                        }
                        system::open(&dir);
                        Ok(if skipped == 0 {
                            trf("{} crash reports copied to {}", &[&copied, &dir.display()])
                        } else {
                            trf(
                                "{} crash reports copied to {}, {} could not be read",
                                &[&copied, &dir.display(), &skipped],
                            )
                        })
                    },
                );
            }
            if tool_tile(
                ui,
                "\u{e256}",
                tr("Open folder"),
                tr("Photos, screenshots, reports"),
                true,
            ) {
                self.open_folder(&firmware::data_dir());
            }
        });
        ui.add_space(12.0);
        ui.label(
            RichText::new(
                tr("Photos are copied in their original format (HEIC/MOV). Photos that are only stored in iCloud \
                 are not on the device and cannot be copied. Screenshots need Developer Mode and only work \
                 up to iOS 16."),
            )
            .weak()
            .small(),
        );
    }

    // ----- Console -------------------------------------------------------

    fn console_page(&mut self, ui: &mut egui::Ui) {
        page_title(ui, tr("Console"), tr("Live system log of the device."));
        let Some(dev) = self.normal_device(ui) else {
            return;
        };
        if let Some(c) = &mut self.console {
            let reason = c.ended.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let (Some(reason), Some(_)) = (reason, &c.log) {
                c.log = None;
                c.stopped = Some(if reason.is_empty() {
                    tr("The device closed the connection.").into()
                } else {
                    device::explain(&reason)
                });
            }
        }
        let running = self
            .console
            .as_ref()
            .is_some_and(|c| c.device.is(&dev) && c.log.is_some());

        ui.horizontal(|ui| {
            if running {
                if ui.button(tr("\u{e46c}  Stop")).clicked() {
                    if let Some(c) = &mut self.console {
                        c.log = None;
                    }
                }
            } else if ui
                .add_enabled(
                    !self.busy(),
                    theme::accent_button(tr("\u{e3d0}  Start"), ACCENT, !self.busy()),
                )
                .clicked()
            {
                self.start_console(&dev);
            }
            if let Some(c) = &mut self.console {
                let paused = c.paused.is_some();
                if ui
                    .add_enabled(
                        running,
                        egui::Button::new(if paused {
                            tr("\u{e3d0}  Resume")
                        } else {
                            tr("\u{e39e}  Pause")
                        }),
                    )
                    .clicked()
                {
                    c.paused = if paused {
                        None
                    } else {
                        Some(
                            c.lines
                                .lock()
                                .map(|l| l.iter().cloned().collect())
                                .unwrap_or_default(),
                        )
                    };
                }
                if ui.button(tr("\u{e4a6}  Clear")).clicked() {
                    if let Ok(mut l) = c.lines.lock() {
                        l.clear();
                    }
                    c.paused = None;
                }
                if ui.button(tr("\u{eaf0}  Save")).clicked() {
                    let lines: Vec<String> = c
                        .lines
                        .lock()
                        .map(|l| l.iter().cloned().collect())
                        .unwrap_or_default();
                    match media::save_syslog(&c.device, &lines) {
                        Ok(p) => {
                            self.inform(trf("Log saved to {}", &[&p.display()]));
                            if let Some(d) = p.parent() {
                                self.open_folder(d);
                            }
                        }
                        Err(e) => {
                            let text = trf("Could not save the log: {}", &[&format!("{e:#}")]);
                            self.warn(text);
                        }
                    }
                    return;
                }
                ui.add_space(12.0);
                ui.add(
                    egui::TextEdit::singleline(&mut c.filter)
                        .hint_text(tr("\u{e30c}  Filter (text or process)"))
                        .desired_width(260.0),
                );
            }
        });
        ui.add_space(8.0);
        if let Some(reason) = self.console.as_ref().and_then(|c| c.stopped.as_ref()) {
            let text = trf("The console has stopped: {}", &[reason]);
            ui.label(RichText::new(text).color(ORANGE));
            ui.add_space(6.0);
        }

        let Some(c) = &self.console else {
            ui.label(
                RichText::new(tr("Press Start to show the log of the connected device.")).weak(),
            );
            return;
        };
        if !c.device.is(&dev) {
            let text = trf("This is the log of {}.", &[&c.device.label()]);
            ui.label(RichText::new(text).color(ORANGE));
            ui.add_space(6.0);
        }
        let filter = c.filter.to_lowercase();
        let lines: Vec<String> = match &c.paused {
            Some(p) => p.clone(),
            None => c
                .lines
                .lock()
                .map(|l| l.iter().cloned().collect())
                .unwrap_or_default(),
        };
        let shown: Vec<&String> = lines
            .iter()
            .filter(|l| filter.is_empty() || l.to_lowercase().contains(&filter))
            .collect();
        theme::surface(ui, Surface::Card, |ui| {
            ui.set_width(ui.available_width());
            let row_h = ui.text_style_height(&egui::TextStyle::Monospace);
            egui::ScrollArea::both()
                .stick_to_bottom(c.paused.is_none())
                .auto_shrink([false, false])
                .show_rows(ui, row_h, shown.len(), |ui, range| {
                    for l in &shown[range] {
                        ui.label(RichText::new(l.as_str()).monospace().size(12.0));
                    }
                });
        });
    }

    fn start_console(&mut self, dev: &Device) {
        let lines = Arc::new(Mutex::new(VecDeque::new()));
        let ended = Arc::new(Mutex::new(None));
        let (sink, ctx) = (lines.clone(), self.out.ctx.clone());
        let (end, ctx2) = (ended.clone(), ctx.clone());
        let log = media::SysLog::start(
            dev,
            move |line| {
                let mut l = sink.lock().unwrap_or_else(|e| e.into_inner());
                l.push_back(line);
                while l.len() > CONSOLE_LIMIT {
                    l.pop_front();
                }
                drop(l);
                ctx.request_repaint_after(Duration::from_millis(100));
            },
            move |reason| {
                *end.lock().unwrap_or_else(|e| e.into_inner()) = Some(reason);
                ctx2.request_repaint();
            },
        );
        match log {
            Ok(log) => {
                let filter = self.console.take().map(|c| c.filter).unwrap_or_default();
                self.console = Some(Console {
                    device: dev.clone(),
                    log: Some(log),
                    lines,
                    ended,
                    stopped: None,
                    filter,
                    paused: None,
                });
            }
            Err(e) => {
                let text = trf("Could not start the console: {}", &[&format!("{e:#}")]);
                self.warn(text);
            }
        }
    }
}
