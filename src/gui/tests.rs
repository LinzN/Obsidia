//! The whole window, used without a screen, a device or the internet.

use super::devices::tests::device;
use super::*;
use crate::backup::BackupInfo;
use crate::i18n;
use eframe::egui::{UserAttentionType, ViewportCommand, ViewportEvent, ViewportId};
use egui_kittest::kittest::{NodeT, Queryable};
use egui_kittest::Harness;

/// Model of the devices in these tests.
const MODEL: &str = "iPhone15,2";
const FLASH: &str = "\u{e2de}  Flash";

/// Collects what the window is told to do. A click takes several frames, but
/// the harness only keeps the output of the last one.
#[derive(Default)]
struct Commands(Vec<ViewportCommand>);

impl egui::Plugin for Commands {
    fn debug_name(&self) -> &'static str {
        "commands"
    }

    fn output_hook(&mut self, _: &egui::Context, output: &mut egui::FullOutput) {
        let window = &output.viewport_output[&ViewportId::ROOT];
        self.0.extend(window.commands.iter().cloned());
    }
}

struct Window(Harness<'static, Option<App>>);

impl Window {
    fn new() -> Self {
        static FOLDER: std::sync::Once = std::sync::Once::new();
        FOLDER.call_once(|| {
            let name = format!("obsidia-window-{}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            firmware::set_firmware_dir(Some(dir));
        });
        let mut window = Window(
            Harness::builder()
                .with_size([1280.0, 800.0])
                .with_context_setup(theme::apply)
                .build_ui_state(
                    |ui, app: &mut Option<App>| {
                        if let Some(app) = app {
                            app.show(ui)
                        }
                    },
                    None,
                ),
        );
        window.0.ctx.add_plugin(Commands::default());
        let mut app = App::create(&window.0.ctx, Settings::default(), Journal::none());
        app.missing_tools.clear();
        *window.0.state_mut() = Some(app);
        window.list(&[("18.3", true), ("18.2", true), ("17.0", false)]);
        window.found(&[], &[]);
        window
    }

    fn app(&mut self) -> &mut App {
        self.0.state_mut().as_mut().unwrap()
    }

    /// Draws a few frames. Returns what the window was told to do.
    fn draw(&mut self) -> Vec<ViewportCommand> {
        self.0.run_steps(4);
        std::mem::take(&mut self.0.ctx.plugin::<Commands>().lock().0)
    }

    /// Draws until `done`, and once more so that the window shows it.
    fn wait(&mut self, done: impl Fn(&App) -> bool) -> Vec<ViewportCommand> {
        let start = Instant::now();
        let mut commands = Vec::new();
        while !done(self.app()) {
            assert!(start.elapsed() < Duration::from_secs(20), "nothing happens");
            std::thread::sleep(Duration::from_millis(10));
            commands.extend(self.draw());
        }
        commands.extend(self.draw());
        commands
    }

    fn sees(&self, text: &str) -> bool {
        self.0.query_all_by_label_contains(text).next().is_some()
    }

    fn enabled(&self, button: &str) -> bool {
        !self.0.get_by_label(button).accesskit_node().is_disabled()
    }

    fn click(&mut self, label: &str) -> Vec<ViewportCommand> {
        self.0.get_by_label(label).click();
        self.draw()
    }

    /// The user closes the window.
    fn close(&mut self) -> Vec<ViewportCommand> {
        let viewports = &mut self.0.input_mut().viewports;
        let window = viewports.get_mut(&ViewportId::ROOT).unwrap();
        window.events.push(ViewportEvent::Close);
        self.draw()
    }

    /// What a scan has found.
    fn found(&mut self, normal: &[Device], recovery: &[Device]) {
        let app = self.app();
        app.handle(Msg::Normal(Ok(normal.to_vec()), None));
        app.handle(Msg::Recovery(Ok(recovery.to_vec())));
        // nobody looks for real devices
        app.normal_scan.running = true;
        app.recovery_scan.running = true;
        self.draw();
    }

    /// The versions Apple offers, and which it signs.
    fn list(&mut self, versions: &[(&str, bool)]) {
        let firmwares = versions.iter().map(|(version, signed)| Firmware {
            identifier: MODEL.into(),
            version: version.to_string(),
            buildid: format!("B{version}"),
            url: format!("https://firmware.invalid/{version}.ipsw"),
            sha1sum: None,
            filesize: 8_000_000_000,
            releasedate: None,
            signed: *signed,
        });
        let info = DeviceInfo {
            name: "iPhone 14 Pro".into(),
            firmwares: firmwares.collect(),
        };
        self.app().handle(Msg::Firmwares(MODEL.into(), Ok(info)));
        self.draw();
    }

    /// Something that runs until it is stopped.
    fn start(&mut self, kind: JobKind) {
        self.app().start_job(kind, "Testing", |cancel, _| {
            crate::download::pause(Duration::from_secs(60), cancel)?;
            Ok(String::new())
        });
        self.draw();
    }
}

fn phone(ecid: u64, version: &str) -> Device {
    Device {
        version: Some(version.into()),
        ..device(ecid, Mode::Normal)
    }
}

fn recovery(ecid: u64) -> Device {
    device(ecid, Mode::Recovery)
}

fn backup(name: &str, complete: bool) -> BackupInfo {
    BackupInfo {
        dir: std::env::temp_dir().join(name),
        udid: name.into(),
        device_name: name.into(),
        product: MODEL.into(),
        version: "18.2".into(),
        serial: "F2LXYZ".into(),
        date: "2026-12-22 20:45".into(),
        size: 1000,
        encrypted: false,
        complete,
    }
}

#[test]
fn the_flash_dialog_belongs_to_one_device() {
    let mut w = Window::new();
    let (one, two) = (phone(1, "18.2"), phone(2, "18.2"));
    w.found(&[one.clone(), two.clone()], &[]);
    w.app().select_device(&two);
    w.draw();
    w.click("Keep data (update)");
    w.click(FLASH);
    assert!(w.sees("Flash firmware") && w.sees(&two.label()));
    assert!(w.enabled("Update"));

    // it is unplugged, the other one must not take its place
    for _ in 0..3 {
        w.found(std::slice::from_ref(&one), &[]);
    }
    assert!(w.sees(&format!("{} is no longer connected", two.label())));
    assert!(!w.enabled("Update"));

    w.found(&[one], &[recovery(2)]);
    assert!(w.sees(&recovery(2).ecid));
    assert!(w.enabled("Update"));
    // the version is still known, although the device does not tell it now
    assert!(!w.sees("the installed version is not known"));
}

#[test]
fn older_versions_need_an_erased_device() {
    let mut w = Window::new();
    w.found(&[phone(1, "18.3")], &[]);
    let old = Selection::Firmware("https://firmware.invalid/18.2.ipsw".into());
    w.app().selection = Some(old.clone());
    w.draw();
    assert!(w.enabled(FLASH), "erasing is the default");
    w.click("Keep data (update)");
    assert!(!w.enabled(FLASH));
    assert!(w.sees("only possible with \"Erase\""));
    w.click("Erase (clean restore)");
    assert!(w.enabled(FLASH));

    // nobody knows what is installed on this one
    for _ in 0..3 {
        w.found(&[], &[recovery(9)]);
    }
    w.app().selection = Some(old);
    w.click("Keep data (update)");
    w.click(FLASH);
    assert!(w.sees("the installed version is not known"));
}

#[test]
fn firmware_that_can_t_be_installed_can_t_be_flashed() {
    let mut w = Window::new();
    w.found(&[phone(1, "18.2")], &[]);
    assert!(w.enabled(FLASH));
    // Apple withdraws the version that is selected
    w.list(&[("18.3", false), ("18.2", true)]);
    assert!(!w.enabled(FLASH));
    assert!(w.sees("Apple no longer signs this version"));

    let file = PathBuf::from("other.ipsw");
    w.app().selection = Some(Selection::Local(file.clone()));
    for (info, reason) in [
        (
            Ok(IpswInfo {
                version: "18.3".into(),
                build: "B18.3x".into(),
                products: vec!["iPad13,18".into()],
                unpacked: 0,
            }),
            "This firmware is not made for",
        ),
        (Err("The file is damaged".into()), "The file is damaged"),
    ] {
        w.app().handle(Msg::Described(file.clone(), info));
        w.draw();
        assert!(!w.enabled(FLASH));
        assert!(w.sees(reason), "{reason}");
    }
}

#[test]
fn a_locked_owner_has_to_be_known() {
    let mut w = Window::new();
    let one = phone(1, "18.2");
    w.found(std::slice::from_ref(&one), &[]);
    w.click("Erase (clean restore)");
    w.click(FLASH);
    w.wait(|app| app.find_my.values().all(|a| *a != Answer::Asking));
    assert!(w.enabled("Erase & flash"));
    w.app().find_my.insert(one.key().into(), Answer::Asking);
    w.draw();
    assert!(!w.enabled("Erase & flash"));
    w.app().find_my.insert(one.key().into(), Answer::Yes);
    w.draw();
    assert!(!w.enabled("Erase & flash"));
    w.click("The Apple ID and password of the owner are known");
    assert!(w.enabled("Erase & flash"));
}

#[test]
fn the_window_stays_open_while_something_is_running() {
    let mut w = Window::new();
    assert_eq!(w.close(), [], "nothing is running");

    w.start(JobKind::Flash);
    assert_eq!(w.close(), [ViewportCommand::CancelClose]);
    assert!(w.sees("Testing is still running"));
    w.click("Keep running");
    assert!(!w.sees("Testing is still running"));
    assert!(w.app().job.as_ref().unwrap().stopping.is_none());

    w.close();
    let mut commands = w.click("Stop and close");
    commands.extend(w.wait(|app| app.job.is_none()));
    assert_eq!(commands, [ViewportCommand::Close]);
}

#[test]
fn what_can_t_be_stopped_goes_on_without_the_window() {
    let mut w = Window::new();
    w.start(JobKind::Fixed);
    assert!(w.0.query_by_label("Cancel").is_none());
    w.close();
    assert_eq!(w.click("Close anyway"), [ViewportCommand::Close]);
    assert_eq!(w.close(), []);
}

#[test]
fn only_dangerous_operations_ask_before_they_stop() {
    let mut w = Window::new();
    w.start(JobKind::Harmless);
    w.click("Cancel");
    w.wait(|app| app.job.is_none());

    w.start(JobKind::Restore);
    w.click("Cancel");
    assert!(w.sees("incomplete data"));
    assert!(w.app().job.as_ref().unwrap().stopping.is_none());
    w.click("Stop");
    w.wait(|app| app.job.is_none());
}

#[test]
fn a_failure_is_shown_until_it_was_read() {
    let mut w = Window::new();
    w.app().start_job(JobKind::Harmless, "Backup", |_, _| {
        anyhow::bail!("There is not enough free space.")
    });
    w.wait(|app| app.job.is_none());
    assert!(w.sees("Backup failed") && w.sees("There is not enough free space."));
    w.click("Close");
    assert!(!w.sees("There is not enough free space."));

    // a crash is reported, and does not leave the window waiting forever
    let crash = |_: &AtomicBool, _: &job::Report| panic!("this is a test");
    w.app().start_job(JobKind::Harmless, "Backup", crash);
    w.wait(|app| app.job.is_none());
    assert!(w.sees("internal error"));
}

#[test]
fn the_user_is_called_when_something_has_to_be_done() {
    let mut w = Window::new();
    let label = phone(1, "18.2").label();
    w.start(JobKind::Flash);
    w.app().flash_view = Some(FlashView {
        label,
        result: None,
    });
    w.draw();
    assert!(w.sees("Do not disconnect the device."));

    let restart = || {
        Msg::Job(job::Event::Action(
            "Force restart it\n\nHold the button".into(),
        ))
    };
    w.app().handle(restart());
    assert_eq!(w.draw(), [], "somebody is looking at the window");
    assert!(w.sees("Hold the button"));
    assert!(!w.sees("Do not disconnect the device."));

    w.0.input_mut().focused = false;
    w.draw();
    w.app().handle(restart());
    let blink = ViewportCommand::RequestUserAttention;
    assert_eq!(w.draw(), [blink(UserAttentionType::Critical)]);
    let status = job::Event::Status("Restarting".into(), None);
    w.app().handle(Msg::Job(status));
    assert_eq!(w.draw(), []);
    assert!(w.sees("Do not disconnect the device."));
    w.app()
        .handle(Msg::JobDone(jobs::Ended::Failed("It did not work".into())));
    assert_eq!(w.draw(), [blink(UserAttentionType::Informational)]);
}

#[test]
fn an_update_waits_for_the_running_operation() {
    let mut w = Window::new();
    let update = Update {
        version: "9.0.0".into(),
        notes: String::new(),
        page: String::new(),
        asset: None,
        checksums_url: None,
    };
    w.start(JobKind::Flash);
    w.app().update = Some(UpdateState::Downloading {
        update,
        done: 0,
        total: 0,
        cancel: Arc::default(),
    });
    let file = PathBuf::from("/nonexistent/obsidia.msi");
    w.app().handle(Msg::UpdateDownloaded(Ok(file)));
    w.draw();
    assert!(matches!(w.app().update, Some(UpdateState::Ready(..))));
    assert!(w.sees("is ready to be installed"));
    assert!(!w.enabled("Install update"));
}

#[test]
fn incomplete_backups_can_t_be_restored() {
    let mut w = Window::new();
    let one = phone(1, "18.2");
    w.found(std::slice::from_ref(&one), &[]);
    w.app().tab = Tab::Device;
    w.app().device_page = DevicePage::Backups;
    let restore = "\u{e08a}  Restore";
    w.app().backups = Some(vec![backup("broken", false)]);
    w.draw();
    assert!(w.sees("Incomplete") && !w.enabled(restore));

    w.app().backups = Some(vec![backup("good", true)]);
    w.draw();
    w.click(restore);
    assert!(w.sees("Backup of good") && w.sees(&format!("Target: {}", one.label())));
    assert!(w.enabled("Restore"));
    // the dialog does not turn to another device
    for _ in 0..3 {
        w.found(&[phone(2, "18.2")], &[]);
    }
    assert!(w.sees(&format!("Target: {}", one.label())));
    assert!(!w.enabled("Restore"));
}

#[test]
fn automatic_downloads_are_not_repeated_all_the_time() {
    let mut w = Window::new();
    w.app().settings.auto_download = true;
    // the list was there before the device
    w.found(&[phone(1, "18.2")], &[]);
    assert_eq!(w.app().prefetched.len(), 1);
    // this address is not from Apple, so it fails at once
    w.wait(|app| app.downloads.is_empty() && !app.finished_downloads.is_empty());
    for _ in 0..3 {
        w.found(&[phone(1, "18.2")], &[]);
    }
    assert!(w.app().downloads.is_empty());
    assert_eq!(w.app().finished_downloads.len(), 1);
}

#[test]
fn undeletable_firmware_is_not_deleted_all_the_time() {
    let mut w = Window::new();
    w.app().settings.auto_clean = true;
    let expired = || {
        vec![firmware::LocalFirmware {
            path: PathBuf::from("/nonexistent/17.0.ipsw"),
            size: 1000,
            product: Some(MODEL.into()),
            version: Some("17.0".into()),
            buildid: Some("B17.0".into()),
            damaged: false,
        }]
    };
    w.app().handle(Msg::LocalFirmware(expired()));
    w.draw();
    w.wait(|app| app.job.is_none() && !app.cleaned.is_empty());
    w.app().failure = None;
    w.app().handle(Msg::LocalFirmware(expired()));
    w.draw();
    assert!(w.app().job.is_none() && w.app().failure.is_none());
}

#[test]
fn problems_with_the_connection_are_shown() {
    let mut w = Window::new();
    for _ in 0..3 {
        let failed = Err("usbmuxd is not running".to_string());
        w.app().handle(Msg::Normal(failed, None));
        w.app().normal_scan.running = true;
    }
    w.draw();
    assert!(w.sees("usbmuxd is not running"));
}

/// Nothing may crash, whatever is connected and however large the window is.
fn draw_everything(language: &str) {
    i18n::set_language(language);
    let locked = Device {
        trusted: Some(false),
        product: "?".into(),
        ..device(3, Mode::Normal)
    };
    let states: [(&[Device], &[Device]); 5] = [
        (&[], &[]),
        (&[phone(1, "18.2")], &[]),
        (&[phone(1, "18.2")], &[recovery(2), device(4, Mode::Dfu)]),
        (&[locked], &[]),
        (&[], &[recovery(2)]),
    ];
    let mut w = Window::new();
    for (normal, recovery) in states {
        for _ in 0..3 {
            w.found(normal, recovery);
        }
        for size in [[1280.0, 800.0], [1040.0, 640.0]] {
            w.0.set_size(size.into());
            w.app().tab = Tab::Flash;
            for page in [
                FlashPage::SmartFlash,
                FlashPage::FirmwareDownload,
                FlashPage::LocalFirmware,
                FlashPage::Guide,
            ] {
                w.app().page = page;
                w.0.run_steps(2);
            }
            w.app().tab = Tab::Device;
            w.app().backups = Some(vec![backup("a", true), backup("b", false)]);
            for page in [
                DevicePage::Overview,
                DevicePage::Backups,
                DevicePage::Apps,
                DevicePage::Media,
                DevicePage::Console,
            ] {
                w.app().device_page = page;
                w.0.run_steps(2);
            }
            w.app().tab = Tab::Toolbox;
            w.app().show_settings = true;
            w.app().show_about = true;
            w.app().show_log = true;
            w.app().show_downloads = true;
            w.app().open_dfu_assistant(None);
            w.app().open_drivers();
            w.app().confirm_delete_backup = Some(backup("a", true));
            w.app().failure = Some(("Title".into(), "Text\n".repeat(50)));
            w.0.run_steps(3);
            w.app().show_settings = false;
            w.app().show_about = false;
            w.app().show_log = false;
            w.app().show_downloads = false;
            w.app().dfu = None;
            w.app().drivers = None;
            w.app().confirm_delete_backup = None;
            w.app().failure = None;
        }
    }
}

/// Windows and macOS come with light colours, Obsidia only has dark ones.
#[test]
fn light_system_colours_change_nothing() {
    let mut w = Window::new();
    // the harness has chosen dark ones, a real window starts like this
    w.0.ctx.set_theme(egui::ThemePreference::System);
    theme::apply(&w.0.ctx);
    let before = w.0.ctx.global_style();
    w.0.input_mut().system_theme = Some(egui::Theme::Light);
    w.draw();
    assert_eq!(w.0.ctx.global_style(), before);
}

#[test]
fn everything_can_be_drawn_in_english() {
    draw_everything("en");
}

#[test]
fn everything_can_be_drawn_in_german() {
    draw_everything("de");
}

const LOG_LINE: &str = "12:00:00  A long line in the log. ";

/// Letters that can be seen, and the area they cover.
struct Ink {
    text: String,
    rect: egui::Rect,
}

/// Texts on top of each other, and texts that are cut off at the side.
fn unreadable(w: &Window) -> Vec<String> {
    /// Rounding, and letters that lean out of their box.
    const SLACK: f32 = 1.5;
    let output = w.0.output();
    let screen = w.0.ctx.content_rect();
    let mut problems = Vec::new();
    let mut inks: Vec<Ink> = Vec::new();
    // what comes later is drawn on top; windows cover what is behind them
    let mut covers: Vec<(usize, egui::Rect)> = Vec::new();
    let mut shapes: Vec<_> = output
        .shapes
        .iter()
        .rev()
        .map(|s| (s.clip_rect, &s.shape))
        .collect();
    while let Some((clip, shape)) = shapes.pop() {
        match shape {
            egui::Shape::Vec(inner) => shapes.extend(inner.iter().rev().map(|s| (clip, s))),
            egui::Shape::Rect(r) if r.fill.is_opaque() => {
                covers.push((inks.len(), r.rect.intersect(clip)));
            }
            egui::Shape::Text(t) if t.opacity_factor > 0.0 => {
                for row in &t.galley.rows {
                    let text = row.text();
                    if text.trim().is_empty() {
                        continue;
                    }
                    let offset = t.pos.to_vec2() + row.pos.to_vec2();
                    let full = row.row.visuals.mesh_bounds.translate(offset);
                    let clip = clip.intersect(screen);
                    let rect = full.intersect(clip);
                    if !rect.is_positive() {
                        continue;
                    }
                    // the log can be scrolled to the side
                    if text.starts_with(LOG_LINE) {
                        continue;
                    }
                    if full.left() < clip.left() - SLACK || full.right() > clip.right() + SLACK {
                        problems.push(format!("cut off: {text:?} at {full:?}, visible {clip:?}"));
                    }
                    let index = inks.len();
                    for (i, other) in inks.iter().enumerate() {
                        let both = rect.intersect(other.rect);
                        let covered = |(at, r): &(usize, egui::Rect)| {
                            *at > i && *at <= index && r.expand(0.5).contains_rect(both)
                        };
                        if both.width() > SLACK
                            && both.height() > SLACK
                            && !covers.iter().any(covered)
                        {
                            problems.push(format!("{text:?} is on {:?} at {both:?}", other.text));
                        }
                    }
                    inks.push(Ink { text, rect });
                }
            }
            _ => {}
        }
    }
    assert!(!inks.is_empty(), "nothing is drawn");
    problems
}

/// Everything that can be on the screen, in the smallest window, a usual one,
/// and one that is high enough to show what is otherwise reached by scrolling.
fn read_everything(language: &str, name: &'static str) {
    i18n::set_language(language);
    let mut problems = std::collections::BTreeSet::new();
    let mut w = Window::new();
    let phone = Device {
        name: name.into(),
        build: Some("22C152".into()),
        serial: Some("F2LXK9Q1P7".into()),
        battery: Some(100),
        capacity: Some(1_024_000_000_000),
        ..phone(0x1A_0D0E_3C21_801E, "18.2.1")
    };
    let locked = Device {
        trusted: Some(false),
        product: "?".into(),
        name: name.into(),
        ..device(3, Mode::Normal)
    };
    let others = [recovery(2), device(4, Mode::Dfu)];
    let mut check = |w: &mut Window, what: &str| {
        for size in [[1040.0, 640.0], [1280.0, 800.0], [1040.0, 2400.0]] {
            w.0.set_size(size.into());
            w.0.run_steps(6);
            for problem in unreadable(w) {
                problems.insert(format!("{what}, {}x{}: {problem}", size[0], size[1]));
            }
        }
    };

    let states: [(&str, &[Device], &[Device]); 5] = [
        ("no device", &[], &[]),
        ("phone", std::slice::from_ref(&phone), &[]),
        ("three devices", std::slice::from_ref(&phone), &others),
        ("locked", std::slice::from_ref(&locked), &[]),
        ("recovery", &[], &others[..1]),
    ];
    for (state, normal, recovery) in states {
        for _ in 0..3 {
            w.found(normal, recovery);
        }
        fill(w.app(), &phone, name);
        w.app().tab = Tab::Flash;
        for (page, what) in [
            (FlashPage::SmartFlash, "smart flash"),
            (FlashPage::FirmwareDownload, "firmware download"),
            (FlashPage::LocalFirmware, "local firmware"),
            (FlashPage::Guide, "guide"),
        ] {
            w.app().page = page;
            check(&mut w, &format!("{state}, {what}"));
        }
        w.app().tab = Tab::Device;
        for (page, what) in [
            (DevicePage::Overview, "overview"),
            (DevicePage::Backups, "backups"),
            (DevicePage::Apps, "apps"),
            (DevicePage::Media, "media"),
            (DevicePage::Console, "console"),
        ] {
            w.app().device_page = page;
            check(&mut w, &format!("{state}, {what}"));
        }
        w.app().tab = Tab::Toolbox;
        check(&mut w, &format!("{state}, toolbox"));
    }

    for _ in 0..3 {
        w.found(std::slice::from_ref(&phone), &others);
    }
    fill(w.app(), &phone, name);
    w.app().tab = Tab::Flash;
    w.app().page = FlashPage::SmartFlash;
    type Change = Box<dyn Fn(&mut App)>;
    let set = |change: fn(&mut App)| Box::new(change) as Change;
    let (target, target2, target3) = (phone.clone(), phone.clone(), phone.clone());
    let windows: Vec<(&str, Change, Change)> = vec![
        (
            "settings",
            set(|a| a.show_settings = true),
            set(|a| a.show_settings = false),
        ),
        (
            "about",
            set(|a| a.show_about = true),
            set(|a| a.show_about = false),
        ),
        (
            "log",
            set(|a| a.show_log = true),
            set(|a| a.show_log = false),
        ),
        (
            "downloads",
            set(|a| a.show_downloads = true),
            set(|a| a.show_downloads = false),
        ),
        (
            "drivers",
            set(|a| a.open_drivers()),
            set(|a| a.drivers = None),
        ),
        (
            "dfu",
            set(|a| a.open_dfu_assistant(None)),
            set(|a| a.dfu = None),
        ),
        (
            "delete backup",
            set(|a| a.confirm_delete_backup = Some(backup("a", true))),
            set(|a| a.confirm_delete_backup = None),
        ),
        (
            "restore",
            Box::new(move |a| {
                a.backup_restore = Some(device_pages::RestoreDialog {
                    target: target.clone(),
                    backup: BackupInfo {
                        encrypted: true,
                        ..backup("a", true)
                    },
                    password: String::new(),
                })
            }),
            set(|a| a.backup_restore = None),
        ),
        (
            "encryption",
            Box::new(move |a| {
                a.enc_dialog = Some(device_pages::EncryptionDialog {
                    device: target2.clone(),
                    enable: true,
                    password: "a".into(),
                    repeat: "b".into(),
                })
            }),
            set(|a| a.enc_dialog = None),
        ),
        (
            "uninstall",
            Box::new(move |a| a.confirm_uninstall = Some((target3.clone(), an_app(name)))),
            set(|a| a.confirm_uninstall = None),
        ),
        (
            "delete firmware",
            set(|a| a.confirm_delete_firmware = Some(a_file())),
            set(|a| a.confirm_delete_firmware = None),
        ),
        (
            "failure",
            set(|a| a.failure = Some(("Backup".into(), "It did not work. ".repeat(20)))),
            set(|a| a.failure = None),
        ),
        (
            "update",
            set(|a| {
                a.update = Some(UpdateState::Available(Update {
                    version: "1.10.12".into(),
                    notes: "- A long line about what has changed. ".repeat(8),
                    page: String::new(),
                    asset: None,
                    checksums_url: None,
                }))
            }),
            set(|_| ()),
        ),
        (
            "notes",
            set(|a| a.show_release_notes = true),
            set(|a| a.show_release_notes = false),
        ),
    ];
    for (what, open, close) in &windows {
        open(w.app());
        check(&mut w, what);
        close(w.app());
        w.draw();
    }

    w.click(tr(FLASH));
    check(&mut w, "flash dialog");
    w.app().pending_flash = None;
    w.start(JobKind::Flash);
    w.app().handle(Msg::Job(job::Event::Status(
        "Downloading a file that is needed for this device, this takes some time ...".into(),
        Some(42.0),
    )));
    check(&mut w, "job");
    let steps = Family::IPhoneModern.recovery_steps().iter().map(|s| tr(s));
    let steps = steps.collect::<Vec<_>>().join("\n");
    w.app().handle(Msg::Job(job::Event::Action(steps)));
    w.app().flash_view = Some(FlashView {
        label: phone.label(),
        result: None,
    });
    check(&mut w, "action");
    w.close();
    check(&mut w, "leaving");
    w.app().leaving = None;
    for result in [
        None,
        Some(jobs::Ended::Done("The device starts now.".into())),
        Some(jobs::Ended::Failed("It did not work. ".repeat(20))),
    ] {
        w.app().flash_view = Some(FlashView {
            label: phone.label(),
            result,
        });
        check(&mut w, "progress");
    }
    let problems: Vec<_> = problems.into_iter().collect();
    assert!(
        problems.is_empty(),
        "{} problems:\n{}",
        problems.len(),
        problems.join("\n")
    );
}

fn an_app(name: &str) -> crate::apps::App {
    crate::apps::App {
        bundle_id: format!("com.example.{}", name.to_lowercase().replace(' ', "-")),
        name: name.into(),
        version: "2026.12.22.1234".into(),
        size: Some(123_456_789_000),
    }
}

fn a_file() -> firmware::LocalFirmware {
    firmware::LocalFirmware {
        path: "iPhone15,2_18.2.1_22C152_Restore.ipsw".into(),
        size: 8_000_000_000,
        product: Some(MODEL.into()),
        version: Some("18.2.1".into()),
        buildid: Some("22C152".into()),
        damaged: false,
    }
}

/// Content for every page, with values as long as they can be.
fn fill(app: &mut App, phone: &Device, name: &str) {
    let long = |complete| BackupInfo {
        device_name: name.into(),
        version: "18.2.1".into(),
        size: 123_456_789_000,
        encrypted: true,
        ..backup("a", complete)
    };
    app.backups = Some(vec![long(true), long(false)]);
    let damaged = firmware::LocalFirmware {
        damaged: true,
        ..a_file()
    };
    let renamed = firmware::LocalFirmware {
        path: format!("{name} {name}.ipsw").into(),
        product: None,
        version: None,
        ..a_file()
    };
    app.local_files = vec![a_file(), damaged, renamed];
    let key = phone.key().to_string();
    let list = Some(Ok(vec![an_app(name), an_app("Notes")]));
    app.apps.insert(
        key.clone(),
        device_pages::AppsState {
            list,
            loading: false,
        },
    );
    app.encryption.insert(key.clone(), Answer::No);
    app.find_my.insert(key.clone(), Answer::Yes);
    let battery = diagnostics::Battery {
        level: Some(100),
        cycles: Some(1412),
        design_capacity: Some(3200),
        full_capacity: Some(2784),
        temperature: Some(31.4),
        voltage: Some(4.21),
        charging: Some(true),
        external_power: Some(true),
        serial: Some("F8Y1234567890ABCDEF".into()),
    };
    let report = Report {
        battery: Some(battery),
        hardware: vec![
            (tr("Model number"), "MQ0G3ZD/A".into()),
            (tr("Wi-Fi address"), "aa:bb:cc:dd:ee:ff".into()),
        ],
        storage_total: Some(1_000_000_000_000),
        storage_free: Some(123_000_000_000),
    };
    let state = DiagState {
        report: Some(Ok(report)),
        loading: false,
        fetched: Instant::now(),
    };
    app.diag.insert(key, state);
    let label = format!("{name} - 18.2.1 (22C152)");
    let (done, total) = (3_000_000_000, 8_000_000_000);
    for (i, progress) in [
        Progress::Downloading { done, total },
        Progress::Reconnecting { done, total },
        Progress::Verifying { done, total },
    ]
    .into_iter()
    .enumerate()
    {
        let download = Download {
            label: label.clone(),
            progress,
            cancel: Default::default(),
            speed: 123_456_789.0,
            sample: (Instant::now(), done),
        };
        app.downloads
            .insert(format!("https://firmware.invalid/{i}"), download);
    }
    app.finished_downloads = [
        jobs::Ended::Done(String::new()),
        jobs::Ended::Failed("The connection was lost. ".repeat(5)),
    ]
    .into_iter()
    .map(|result| FinishedDownload {
        label: label.clone(),
        result,
        file: Some("folder/file.ipsw".into()),
    })
    .collect();
    app.log = vec![LOG_LINE.repeat(10)];
}

const LONG_NAME: &str = "The very long name of Maximilian's work telephone";

#[test]
fn all_texts_can_be_read_in_english() {
    read_everything("en", "iPhone");
}

#[test]
fn all_texts_can_be_read_in_german() {
    read_everything("de", "iPhone");
}

#[test]
fn long_names_can_be_read_in_english() {
    read_everything("en", LONG_NAME);
}

#[test]
fn long_names_can_be_read_in_german() {
    read_everything("de", LONG_NAME);
}
