//! Long operations: running one at a time, stopping it, and what happens if
//! the window is closed meanwhile.

use super::*;
use crate::download::is_cancelled;
use crate::job::{Event, Report};
use crate::system::KeepAwake;
use eframe::egui::UserAttentionType;
use std::panic::{catch_unwind, AssertUnwindSafe};

/// What it means to stop an operation half-way.
#[derive(PartialEq, Clone, Copy, Debug)]
pub(super) enum JobKind {
    /// Replaces the system of a device.
    Flash,
    /// Replaces the data of a device with a backup.
    Restore,
    /// Can be stopped at any time.
    Harmless,
    /// Can't be stopped. Closing the window meanwhile does no harm.
    Fixed,
}

/// Something that was told to stop should have ended after this time.
const PATIENCE: Duration = Duration::from_secs(30);

pub(super) struct Job {
    pub kind: JobKind,
    pub title: String,
    /// What is happening or, with `action`, what the user has to do.
    pub status: String,
    pub action: bool,
    /// The last message of the tool that is running.
    pub detail: String,
    pub percent: Option<f32>,
    pub started: Instant,
    cancel: Arc<AtomicBool>,
    /// Since when it should be stopping.
    pub stopping: Option<Instant>,
}

impl Job {
    fn show(&mut self, event: Event) {
        match event {
            Event::Log(line) => {
                // the next step may not report how far it is
                self.percent = self.percent.filter(|p| *p < 99.9);
                self.detail = line.trim().to_string();
            }
            Event::Percent(percent) => {
                self.percent = Some(percent);
                self.detail = format!("{percent:.0} %");
            }
            Event::Status(text, percent) => self.now(text, percent, false),
            Event::Action(text) => self.now(text, None, true),
        }
    }

    fn now(&mut self, status: String, percent: Option<f32>, action: bool) {
        self.status = status;
        self.action = action;
        self.percent = percent;
        self.detail.clear();
    }
}

/// How an operation ended, with the message for the user.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Ended {
    Done(String),
    Stopped(String),
    Failed(String),
}

/// What to say if Obsidia itself is at fault.
pub(super) fn internal_error() -> String {
    trf(
        "Obsidia has made an internal error. Please report it with the log file in {}.",
        &[&firmware::log_dir()
            .map(|d| d.display().to_string())
            .unwrap_or_default()],
    )
}

/// Runs something in the background that has to give an answer, even if it
/// crashes. The window would wait for it forever.
pub(super) fn answered<T>(work: impl FnOnce() -> anyhow::Result<T>) -> Result<T, String> {
    match catch_unwind(AssertUnwindSafe(work)) {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(e)) => Err(format!("{e:#}")),
        Err(_) => Err(internal_error()),
    }
}

pub(super) fn run(work: impl FnOnce() -> anyhow::Result<String>) -> Ended {
    match catch_unwind(AssertUnwindSafe(work)) {
        Ok(Ok(text)) => Ended::Done(text),
        // the outermost message says what it means for the device
        Ok(Err(e)) if is_cancelled(&e) => Ended::Stopped(e.to_string()),
        Ok(Err(e)) => Ended::Failed(format!("{e:#}")),
        Err(_) => Ended::Failed(internal_error()),
    }
}

/// The user wants to stop the operation or to close the window, and has to
/// confirm it.
#[derive(PartialEq, Clone, Copy)]
pub(super) enum Leaving {
    Stop,
    CloseWindow,
}

/// Whether the window may be closed while something is running.
#[derive(PartialEq, Clone, Copy)]
pub(super) enum Closing {
    No,
    WhenDone,
    Now,
}

impl App {
    pub(super) fn busy(&self) -> bool {
        // the installer replaces Obsidia, nothing may be running then
        self.job.is_some() || matches!(self.update, Some(UpdateState::Installing(_)))
    }

    /// Starts `work` in the background. It reports what it is doing and has
    /// to stop when the flag is set.
    pub(super) fn start_job(
        &mut self,
        kind: JobKind,
        title: &str,
        work: impl FnOnce(&AtomicBool, &Report) -> anyhow::Result<String> + Send + 'static,
    ) {
        if self.busy() {
            // the buttons are disabled, but a dialog may have been open
            self.warn(tr("Another operation is running"));
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.job = Some(Job {
            kind,
            title: title.to_string(),
            status: tr("Starting ...").into(),
            action: false,
            detail: String::new(),
            percent: None,
            started: Instant::now(),
            cancel: cancel.clone(),
            stopping: None,
        });
        self.notice = None;
        self.log(format!("--- {title} ---"));
        self.spawn(move |out| {
            let _awake = KeepAwake::new();
            let _running = crash::Working::new();
            let sink = out.clone();
            let report = Report::new(move |event| sink.send(Msg::Job(event)));
            let ended = run(|| work(&cancel, &report));
            out.send(Msg::JobDone(ended));
        });
    }

    pub(super) fn job_event(&mut self, event: Event) {
        match &event {
            Event::Log(line) => self.log(line.trim_end()),
            Event::Status(text, None) => self.log(format!("> {text}")),
            Event::Action(text) => {
                for line in text.lines().filter(|l| !l.is_empty()) {
                    self.log(format!("> {line}"));
                }
                self.call_user(UserAttentionType::Critical);
            }
            _ => {}
        }
        if let Some(job) = &mut self.job {
            job.show(event);
        }
    }

    pub(super) fn job_done(&mut self, ended: Ended) {
        self.leaving = None;
        let Some(job) = self.job.take() else { return };
        let title = job.title;
        let flash = job.kind == JobKind::Flash;
        match &ended {
            Ended::Done(text) => {
                self.log(format!("{title}: {text}"));
                self.inform(text.clone());
            }
            Ended::Stopped(text) => {
                self.log(format!("{title}: {text}"));
                self.warn(format!("{title}: {text}"));
            }
            Ended::Failed(text) => {
                self.log(format!("{title}: {text}"));
                self.warn(trf("{} failed", &[&title]));
                if !flash {
                    self.failure = Some((title, text.clone()));
                }
            }
        }
        if let (true, Some(view)) = (flash, &mut self.flash_view) {
            view.result = Some(ended);
        }
        if self.closing == Closing::WhenDone {
            self.out.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        self.call_user(UserAttentionType::Informational);
        // e.g. after installing the Apple drivers
        self.check_apple_service();
        self.refresh_local_files();
        // lists may have changed (installed apps, new backups)
        self.apps.clear();
        self.encryption.clear();
        self.backups = None;
        self.rescan();
    }

    /// The icon in the taskbar blinks until somebody looks at the window.
    fn call_user(&self, how: UserAttentionType) {
        let ctx = &self.out.ctx;
        if !ctx.input(|i| i.focused) {
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(how));
        }
    }

    fn stop_job(&mut self) {
        if let Some(job) = &mut self.job {
            job.cancel.store(true, Ordering::Relaxed);
            job.stopping.get_or_insert_with(Instant::now);
            job.now(tr("Stopping ...").into(), None, false);
        }
    }

    /// The user pressed "Cancel".
    pub(super) fn ask_to_stop(&mut self) {
        match self.job.as_ref().map(|j| j.kind) {
            Some(JobKind::Harmless) => self.stop_job(),
            Some(_) => self.leaving = Some(Leaving::Stop),
            None => {}
        }
    }

    pub(super) fn cancel_button(&mut self, ui: &mut egui::Ui) {
        let Some(job) = &self.job else { return };
        if job.kind == JobKind::Fixed {
            return;
        }
        let button = egui::Button::new(tr("Cancel"));
        if ui.add_enabled(job.stopping.is_none(), button).clicked() {
            self.ask_to_stop();
        }
    }

    /// Keeps the window open while something is running.
    pub(super) fn guard_window(&mut self, ctx: &egui::Context) {
        let Some(job) = &self.job else { return };
        if self.closing == Closing::Now || !ctx.input(|i| i.viewport().close_requested()) {
            return;
        }
        match job.stopping {
            Some(since) if since.elapsed() > PATIENCE => return,
            Some(_) => self.closing = Closing::WhenDone,
            None => self.leaving = Some(Leaving::CloseWindow),
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
    }

    pub(super) fn leaving_dialog(&mut self, ctx: &egui::Context) {
        let (Some(leaving), Some(job)) = (self.leaving, &self.job) else {
            return;
        };
        let (text, stop) = match (job.kind, leaving) {
            (JobKind::Flash, _) => (
                tr("If the new system is already being installed, the device can't be used until it has been flashed again."),
                true,
            ),
            (JobKind::Restore, _) => (
                tr("The device would be left with incomplete data. The backup has to be restored again then."),
                true,
            ),
            (JobKind::Harmless, _) => (
                tr("It can be started again at any time."),
                true,
            ),
            (JobKind::Fixed, _) => (
                tr("It can't be interrupted, but it goes on if you close Obsidia."),
                false,
            ),
        };
        let title = trf("{} is still running", &[&job.title]);
        let mut answer = None;
        dialog(ctx, "leaving", 440.0, |ui| {
            ui.heading(title);
            ui.add_space(8.0);
            ui.label(text);
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                if ui
                    .add(theme::accent_button(tr("Keep running"), ACCENT, true))
                    .clicked()
                {
                    answer = Some(false);
                }
                let label = match (leaving, stop) {
                    (Leaving::Stop, _) => tr("Stop"),
                    (Leaving::CloseWindow, true) => tr("Stop and close"),
                    (Leaving::CloseWindow, false) => tr("Close anyway"),
                };
                if ui.button(label).clicked() {
                    answer = Some(true);
                }
            });
        });
        match answer {
            Some(true) if !stop => {
                self.closing = Closing::Now;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Some(true) => {
                if leaving == Leaving::CloseWindow {
                    self.closing = Closing::WhenDone;
                }
                self.stop_job();
            }
            Some(false) => {}
            None => return,
        }
        self.leaving = None;
    }

    /// Shows why an operation failed until the user has read it.
    pub(super) fn failure_dialog(&mut self, ctx: &egui::Context) {
        let Some((title, text)) = &self.failure else {
            return;
        };
        let mut close = false;
        let mut show_log = false;
        dialog(ctx, "failure", 460.0, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("\u{e4e0}").color(RED).size(22.0));
                ui.heading(trf("{} failed", &[title]));
            });
            ui.add_space(8.0);
            egui::ScrollArea::vertical()
                .max_height(300.0)
                .show(ui, |ui| ui.label(text));
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                if ui
                    .add(theme::accent_button(tr("Close"), ACCENT, true))
                    .clicked()
                {
                    close = true;
                }
                if ui.button(tr("View log")).clicked() {
                    show_log = true;
                }
            });
        });
        if close || show_log {
            self.failure = None;
            self.show_log |= show_log;
        }
    }
}

/// A dialog that has to be answered before anything else.
pub(super) fn dialog(ctx: &egui::Context, id: &str, width: f32, add: impl FnOnce(&mut egui::Ui)) {
    egui::Modal::new(egui::Id::unique(id))
        .backdrop_color(Color32::from_black_alpha(140))
        .frame(theme::surface_frame(Surface::Raised).inner_margin(22))
        .show(ctx, |ui| {
            ui.set_width(width);
            add(ui);
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::download::Cancelled;

    #[test]
    fn a_crash_is_an_answer_too() {
        assert_eq!(run(|| Ok("fine".into())), Ended::Done("fine".into()));
        let failed = run(|| Err(anyhow::anyhow!("inner").context("outer")));
        assert_eq!(failed, Ended::Failed("outer: inner".into()));
        let stopped = run(|| Err(anyhow::anyhow!(Cancelled).context("Nothing was deleted.")));
        assert_eq!(stopped, Ended::Stopped("Nothing was deleted.".into()));
        let crashed = run(|| panic!("this is a test"));
        assert!(matches!(crashed, Ended::Failed(e) if e.contains("internal error")));
        let crashed: Result<(), _> = answered(|| panic!("this is a test"));
        assert!(crashed.is_err());
    }

    #[test]
    fn shows_what_is_going_on() {
        let mut job = Job {
            kind: JobKind::Flash,
            title: String::new(),
            status: String::new(),
            action: false,
            detail: String::new(),
            percent: None,
            started: Instant::now(),
            cancel: Arc::default(),
            stopping: None,
        };
        job.show(Event::Status("Transferring".into(), None));
        job.show(Event::Log(" Sending filesystem now... ".into()));
        job.show(Event::Percent(40.0));
        assert_eq!(job.detail, "40 %");
        job.show(Event::Log("Something else".into()));
        assert_eq!(job.percent, Some(40.0));
        assert_eq!(
            (&*job.status, &*job.detail),
            ("Transferring", "Something else")
        );
        job.show(Event::Percent(100.0));
        job.show(Event::Log("Done sending filesystem".into()));
        assert_eq!(job.percent, None);
        job.show(Event::Status("Checking".into(), None));
        assert_eq!(job.detail, "");
    }
}
