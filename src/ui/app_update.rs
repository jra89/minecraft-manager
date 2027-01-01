//! Updating MC Manager itself: the check at startup and every hour, the
//! banner that announces a new version, the Settings section and the dialog
//! that downloads and installs it.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, RichText, Ui};
use mc_manager::core::app_update::{
    self, AppUpdateError, Package, Release, Updater, CURRENT_VERSION,
};
use mc_manager::core::import::format_bytes;

use crate::app::{AppState, ToastRetry};
use crate::theme;

/// How often a new version is looked for while the app is open.
const CHECK_EVERY: Duration = Duration::from_secs(60 * 60);

type Outcome<T> = Receiver<Result<T, AppUpdateError>>;

/// How far the update has come.
#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    Checking {
        /// Whether the user asked, and so wants to hear about "no update"
        /// and failures too.
        manual: bool,
        found: Outcome<Option<Release>>,
    },
    UpToDate,
    Available(Release),
    Downloading {
        release: Release,
        received: Arc<AtomicU64>,
        file: Outcome<PathBuf>,
        task: tokio::task::AbortHandle,
    },
    /// Downloaded, but something was running that must end first.
    Ready {
        release: Release,
        file: PathBuf,
    },
    Applying {
        release: Release,
        restart: Outcome<Command>,
    },
    /// The new version is starting; this window closes.
    Closing,
}

impl Phase {
    fn release(&self) -> Option<&Release> {
        match self {
            Self::Available(release)
            | Self::Downloading { release, .. }
            | Self::Ready { release, .. }
            | Self::Applying { release, .. } => Some(release),
            Self::Idle | Self::Checking { .. } | Self::UpToDate | Self::Closing => None,
        }
    }

    fn is_working(&self) -> bool {
        matches!(
            self,
            Self::Checking { .. } | Self::Downloading { .. } | Self::Applying { .. }
        )
    }
}

/// State of the app's own update.
#[derive(Default)]
pub struct AppUpdate {
    phase: Phase,
    dialog_open: bool,
    /// The user does not want to see the banner until the next start.
    banner_hidden: bool,
    /// When a new version was last looked for without being asked; `None`
    /// before the start and in development builds, which never do.
    checked: Option<Instant>,
    /// The running executable, looked up at startup: on Linux its path can
    /// no longer be told once the file was replaced.
    exe: Option<PathBuf>,
}

impl AppUpdate {
    /// Whether to look for a new version again. Not while one is on offer.
    fn check_due(&self) -> bool {
        self.next_check() == Some(Duration::ZERO)
    }

    /// The time until [`Self::check_due`]; `None` while it never will be.
    fn next_check(&self) -> Option<Duration> {
        matches!(self.phase, Phase::Idle | Phase::UpToDate).then_some(())?;
        Some(CHECK_EVERY.saturating_sub(self.checked?.elapsed()))
    }

    fn banner(&self) -> Option<String> {
        let release = self.phase.release()?;
        if self.banner_hidden || self.dialog_open {
            return None;
        }
        let version = release.version;
        Some(match self.phase {
            Phase::Available(_) => format!("MC Manager {version} is available."),
            Phase::Ready { .. } => format!("MC Manager {version} is ready to be installed."),
            _ => format!("MC Manager {version} is being installed…"),
        })
    }

    fn package(&self) -> Option<Package> {
        Package::for_exe(self.exe.as_deref()?)
    }
}

/// What the user clicked in the dialog.
enum Click {
    Install,
    Restart,
    Cancel,
}

/// The result of a background job, or `None` while it runs.
fn poll<T>(outcome: &Outcome<T>) -> Option<Result<T, AppUpdateError>> {
    match outcome.try_recv() {
        Ok(result) => Some(result),
        Err(TryRecvError::Empty) => None,
        Err(TryRecvError::Disconnected) => Some(Err(AppUpdateError::Stopped)),
    }
}

impl AppState {
    /// Tidy up after an earlier update and look for a new version. Called
    /// once at startup.
    pub fn start_app_updates(&mut self) {
        let exe = std::env::current_exe()
            .inspect_err(|err| tracing::warn!(error = %err, "own executable unknown"))
            .ok();
        if let Some(exe) = exe.clone() {
            let data_dir = self.data_dir.clone();
            self.runtime
                .spawn_blocking(move || app_update::clean_up(&data_dir, &exe));
        }
        self.app_update.exe = exe;
        // A development build is not something to replace unasked.
        if !cfg!(debug_assertions) {
            self.app_update.checked = Some(Instant::now());
            self.check_for_app_update(false);
        }
    }

    /// Look for a new version when the last look was an hour ago.
    fn check_for_app_update_hourly(&mut self, ctx: &egui::Context) {
        if self.app_update.check_due() {
            self.app_update.checked = Some(Instant::now());
            self.check_for_app_update(false);
        }
        if let Some(wait) = self.app_update.next_check() {
            // An idle window draws no frames by itself.
            ctx.request_repaint_after(wait);
        }
    }

    /// Announce a new version at the top of every tab.
    pub fn draw_app_update_banner(&mut self, ctx: &egui::Context) {
        let Some(text) = self.app_update.banner() else {
            return;
        };
        let available = matches!(self.app_update.phase, Phase::Available(_));
        let (mut update, mut show, mut hide) = (false, false, false);
        egui::TopBottomPanel::top("app_update_banner")
            .frame(
                egui::Frame::none()
                    .fill(theme::adjust_gamma(theme::GRASS, 0.42))
                    .inner_margin(egui::Margin::symmetric(16.0, 8.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(text).strong().color(egui::Color32::WHITE));
                    let button = |label: &str| theme::BlockButton::new(label).size(12.0);
                    if available {
                        update = button("Update Now").accent().show(ui).clicked();
                        show = button("What's New").show(ui).clicked();
                        hide = button("Later").show(ui).clicked();
                    } else {
                        show = button("Show").show(ui).clicked();
                    }
                });
            });
        self.app_update.banner_hidden |= hide;
        // The dialog shows the progress, or what must be closed first.
        self.app_update.dialog_open |= update || show;
        if update && self.app_update_blocker().is_none() {
            self.handle_app_update_click(Click::Install);
        }
    }

    /// Look for a new version in the background.
    pub fn check_for_app_update(&mut self, manual: bool) {
        let update = &mut self.app_update;
        if update.phase.is_working() || matches!(update.phase, Phase::Ready { .. }) {
            return;
        }
        let (tx, found) = std::sync::mpsc::channel();
        self.runtime.spawn(async move {
            // The receiver only goes away together with the window.
            let _ = tx.send(Updater::new().check().await);
        });
        update.phase = Phase::Checking { manual, found };
    }

    /// What must end before the app may close for its update.
    fn app_update_blocker(&self) -> Option<&'static str> {
        let working = self.changes.is_running()
            || self.mod_op_active
            || self.ui_jobs_busy()
            || self.backups_in_flight > 0
            || self.server_provisioning.is_some()
            || self.chat_waiting;
        if self.client.as_ref().is_some_and(|c| c.is_active()) {
            Some("Close Minecraft first.")
        } else if self.server_start_in_flight || self.server_status().0.is_active() {
            Some("Stop the server first.")
        } else if working {
            Some("Wait until the current task has finished.")
        } else {
            None
        }
    }

    fn download_app_update(&mut self, release: Release) {
        let Some(package) = self.app_update.package() else {
            self.app_update.phase = Phase::Available(release);
            self.show_error("MC Manager cannot update itself on this system");
            return;
        };
        let received = Arc::new(AtomicU64::new(0));
        let (tx, file) = std::sync::mpsc::channel();
        let (wanted, counter) = (release.clone(), Arc::clone(&received));
        let data_dir = self.data_dir.clone();
        let task = self.runtime.spawn(async move {
            let progress = |bytes| counter.store(bytes, Ordering::Relaxed);
            let file = Updater::new()
                .download(&wanted, package, &data_dir, progress)
                .await;
            // The receiver only goes away together with the window.
            let _ = tx.send(file);
        });
        self.app_update.phase = Phase::Downloading {
            release,
            received,
            file,
            task: task.abort_handle(),
        };
    }

    /// Install the downloaded `file`, unless something is still running.
    fn apply_app_update(&mut self, release: Release, file: PathBuf) {
        let update = &self.app_update;
        let (Some(package), Some(exe)) = (update.package(), update.exe.clone()) else {
            self.fail_app_update(release, AppUpdateError::Stopped);
            return;
        };
        if self.app_update_blocker().is_some() {
            self.app_update.phase = Phase::Ready { release, file };
            self.app_update.dialog_open = true;
            return;
        }
        let (tx, restart) = std::sync::mpsc::channel();
        self.runtime.spawn_blocking(move || {
            let _ = tx.send(app_update::apply(package, &file, &exe));
        });
        self.app_update.phase = Phase::Applying { release, restart };
    }

    /// Offer `release` again after its installation failed.
    fn fail_app_update(&mut self, release: Release, err: AppUpdateError) {
        self.app_update.phase = Phase::Available(release);
        self.fail("update MC Manager", err, None);
    }

    /// Start the new version and close this one.
    fn restart_into_update(&mut self, ctx: &egui::Context, release: Release, mut command: Command) {
        if self.server_settings_dirty {
            self.commit_server_settings();
        }
        match command.spawn() {
            Ok(_) => {
                tracing::info!(version = %release.version, "closing for the update");
                self.app_update.phase = Phase::Closing;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Err(source) => {
                let path = Path::new(command.get_program()).to_path_buf();
                self.fail_app_update(release, AppUpdateError::Io { path, source });
            }
        }
    }

    /// Move on when the background job has finished.
    fn poll_app_update(&mut self, ctx: &egui::Context) {
        match std::mem::take(&mut self.app_update.phase) {
            Phase::Checking { manual, found } => match poll(&found) {
                None => self.app_update.phase = Phase::Checking { manual, found },
                Some(result) => self.finish_app_update_check(manual, result),
            },
            Phase::Downloading {
                release,
                received,
                file,
                task,
            } => match poll(&file) {
                None => {
                    self.app_update.phase = Phase::Downloading {
                        release,
                        received,
                        file,
                        task,
                    }
                }
                Some(Ok(file)) => self.apply_app_update(release, file),
                Some(Err(err)) => self.fail_app_update(release, err),
            },
            Phase::Applying { release, restart } => match poll(&restart) {
                None => self.app_update.phase = Phase::Applying { release, restart },
                Some(Ok(command)) => self.restart_into_update(ctx, release, command),
                Some(Err(err)) => self.fail_app_update(release, err),
            },
            phase => self.app_update.phase = phase,
        }
    }

    fn finish_app_update_check(
        &mut self,
        manual: bool,
        result: Result<Option<Release>, AppUpdateError>,
    ) {
        match result {
            Ok(Some(release)) => {
                tracing::info!(version = %release.version, "new version available");
                self.app_update.phase = Phase::Available(release);
                // Nobody asked: the banner is enough.
                self.app_update.dialog_open |= manual;
            }
            Ok(None) => {
                self.app_update.phase = Phase::UpToDate;
                if manual {
                    self.show_success(format!("MC Manager {CURRENT_VERSION} is up to date"));
                }
            }
            // Being offline is nothing to bother the user with.
            Err(err) if !manual => {
                tracing::warn!(error = %err, "automatic update check failed");
            }
            Err(err) => self.fail("check for updates", err, Some(ToastRetry::AppUpdateCheck)),
        }
    }

    /// Collect finished jobs and draw the dialog while it is open.
    pub fn draw_app_update(&mut self, ctx: &egui::Context) {
        self.poll_app_update(ctx);
        self.check_for_app_update_hourly(ctx);
        if self.app_update.phase.is_working() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        if !self.app_update.dialog_open || self.app_update.phase.release().is_none() {
            return;
        }
        let blocker = self.app_update_blocker();
        if blocker.is_some() {
            // The button comes back by itself once nothing is in the way.
            ctx.request_repaint_after(Duration::from_millis(500));
        }
        let (mut open, mut click) = (true, None);
        egui::Window::new(RichText::new("Update MC Manager").font(theme::title_bold_font(14.0)))
            .id(egui::Id::new("app_update"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .min_size([460.0, 0.0])
            .default_pos(ctx.screen_rect().center() - egui::vec2(230.0, 130.0))
            .show(ctx, |ui| {
                click = draw_dialog(&self.app_update, blocker, ui);
            });
        if !open {
            // Closing the window only hides it: a download goes on.
            self.app_update.dialog_open = false;
        }
        if let Some(click) = click {
            self.handle_app_update_click(click);
        }
    }

    fn handle_app_update_click(&mut self, click: Click) {
        let phase = std::mem::take(&mut self.app_update.phase);
        if let (Click::Cancel, Phase::Downloading { task, .. }) = (&click, &phase) {
            // A second download would write to the same file.
            task.abort();
        }
        match (click, phase) {
            (Click::Install, Phase::Available(release)) => self.download_app_update(release),
            (Click::Restart, Phase::Ready { release, file }) => {
                self.apply_app_update(release, file);
            }
            (
                Click::Cancel,
                Phase::Available(release)
                | Phase::Downloading { release, .. }
                | Phase::Ready { release, .. },
            ) => {
                self.app_update.banner_hidden = true;
                self.app_update.phase = Phase::Available(release);
                self.app_update.dialog_open = false;
            }
            (_, phase) => self.app_update.phase = phase,
        }
    }
}

fn draw_dialog(update: &AppUpdate, blocker: Option<&str>, ui: &mut Ui) -> Option<Click> {
    let release = update.phase.release()?;
    let size = update.package().and_then(|package| release.size(package));
    let title = format!("MC Manager {} is available", release.version);
    ui.label(RichText::new(title).strong().size(15.0));
    ui.label(RichText::new(format!("You have version {CURRENT_VERSION}.")).weak());
    if !release.notes.trim().is_empty() {
        ui.add_space(4.0);
        egui::ScrollArea::vertical()
            .max_height(180.0)
            .show(ui, |ui| ui.label(release.notes.trim()));
    }
    ui.add_space(8.0);
    let buttons = |ui: &mut Ui, main: Option<(&str, bool, Click)>, cancel: &str| {
        let mut click = None;
        ui.horizontal(|ui| {
            if let Some((label, enabled, action)) = main {
                let button = theme::BlockButton::new(label).accent().enabled(enabled);
                if button.show(ui).clicked() {
                    click = Some(action);
                }
            }
            if theme::BlockButton::new(cancel).show(ui).clicked() {
                click = Some(Click::Cancel);
            }
        });
        click
    };
    match &update.phase {
        Phase::Available(_) => {
            let size = size.map(|size| format!(" ({})", format_bytes(size)));
            ui.label(
                RichText::new(format!(
                    "MC Manager downloads the update{}, installs it and starts again. Your \
                     installations, worlds and settings stay as they are.",
                    size.unwrap_or_default()
                ))
                .weak(),
            );
            if let Some(blocker) = blocker {
                ui.label(RichText::new(blocker).color(theme::ORANGE));
            }
            let update = ("Update & Restart", blocker.is_none(), Click::Install);
            buttons(ui, Some(update), "Later")
        }
        Phase::Downloading { received, .. } => {
            let received = received.load(Ordering::Relaxed);
            let total = size.unwrap_or(0).max(1);
            ui.label(format!(
                "Downloading… {} of {}",
                format_bytes(received),
                format_bytes(total)
            ));
            ui.add(theme::BlockProgressBar::new(received as f32 / total as f32));
            ui.add_space(8.0);
            buttons(ui, None, "Cancel")
        }
        Phase::Ready { .. } => {
            let text = blocker.unwrap_or("The update is ready to be installed.");
            ui.label(RichText::new(text).color(theme::ORANGE));
            let restart = ("Install & Restart", blocker.is_none(), Click::Restart);
            buttons(ui, Some(restart), "Later")
        }
        _ => {
            ui.label("Installing…");
            None
        }
    }
}

/// The "Updates" section of the Settings tab.
pub fn settings_section(state: &mut AppState, ui: &mut Ui) {
    let (mut check, mut show) = (false, false);
    let update = &state.app_update;
    theme::BlockPanel::new().title("Updates").show(ui, |ui| {
        let status = match &update.phase {
            Phase::Idle => String::new(),
            Phase::Checking { .. } => "Checking…".to_string(),
            Phase::UpToDate => "This is the newest version.".to_string(),
            phase => phase.release().map_or_else(
                || "Restarting…".to_string(),
                |release| format!("Version {} is available.", release.version),
            ),
        };
        ui.label(format!("MC Manager {CURRENT_VERSION}"));
        ui.label(
            RichText::new("New versions are looked for when the app starts and every hour.").weak(),
        );
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if update.phase.release().is_some() {
                show = theme::BlockButton::new("Show update")
                    .accent()
                    .show(ui)
                    .clicked();
            } else {
                check = theme::BlockButton::new("Check for update")
                    .enabled(!update.phase.is_working())
                    .show(ui)
                    .clicked();
            }
            ui.label(status);
        });
    });
    if check {
        state.check_for_app_update(true);
    }
    if show {
        state.app_update.dialog_open = true;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use mc_manager::core::app_update::Version;

    /// A state offering version 9.0.0, for tests and screenshots.
    pub fn offer(state: &mut AppState) {
        let release = Release {
            version: Version::parse("9.0.0").unwrap(),
            notes: "- Faster mod search\n- Fixes the server console".into(),
            assets: Vec::new(),
        };
        state.app_update.exe = Some(PathBuf::from("mc-manager"));
        state.finish_app_update_check(false, Ok(Some(release)));
    }

    pub fn open_dialog(state: &mut AppState) {
        state.app_update.dialog_open = true;
    }

    fn state(tag: &str) -> (PathBuf, tokio::runtime::Runtime, AppState) {
        let dir =
            std::env::temp_dir().join(format!("mc-manager-self-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let state = AppState::from_data_dir(dir.clone(), runtime.handle().clone());
        (dir, runtime, state)
    }

    fn release(state: &AppState) -> Release {
        state.app_update.phase.release().unwrap().clone()
    }

    #[test]
    fn only_a_manual_check_reports_failures_and_no_update() {
        let (dir, _runtime, mut state) = state("quiet");
        state.finish_app_update_check(false, Ok(None));
        state.finish_app_update_check(false, Err(AppUpdateError::RateLimited));
        assert!(state.toasts.is_empty());
        assert!(!state.app_update.dialog_open);

        state.finish_app_update_check(true, Ok(None));
        assert!(matches!(state.app_update.phase, Phase::UpToDate));
        assert!(state.toasts[0].message.contains("is up to date"));
        state.finish_app_update_check(true, Err(AppUpdateError::Stopped));
        assert_eq!(state.toasts[1].retry, Some(ToastRetry::AppUpdateCheck));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn later_hides_the_offer_but_keeps_it_for_settings() {
        let (dir, _runtime, mut state) = state("later");
        offer(&mut state);
        assert!(!state.app_update.dialog_open, "the banner is enough");
        let banner = state.app_update.banner().unwrap();
        assert_eq!(banner, "MC Manager 9.0.0 is available.");
        state.app_update.dialog_open = true;
        assert_eq!(state.app_update.banner(), None, "not both");
        state.handle_app_update_click(Click::Cancel);
        assert!(!state.app_update.dialog_open);
        assert_eq!(state.app_update.banner(), None);
        assert_eq!(release(&state).version.to_string(), "9.0.0");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_new_version_is_looked_for_every_hour_until_one_is_found() {
        let (dir, _runtime, mut state) = state("hourly");
        assert!(!state.app_update.check_due(), "never in development");
        state.app_update.checked = Some(Instant::now());
        assert!(!state.app_update.check_due());
        let Some(hour_ago) = Instant::now().checked_sub(CHECK_EVERY) else {
            return; // The computer was started less than an hour ago.
        };
        state.app_update.checked = Some(hour_ago);
        assert!(state.app_update.check_due());
        state.finish_app_update_check(false, Ok(None));
        assert!(state.app_update.check_due());
        offer(&mut state);
        assert!(!state.app_update.check_due(), "one is on offer");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_running_task_holds_the_restart_back() {
        let (dir, _runtime, mut state) = state("blocked");
        offer(&mut state);
        assert_eq!(state.app_update_blocker(), None);
        state.backups_in_flight = 1;
        assert!(state.app_update_blocker().is_some());
        let found = release(&state);
        state.apply_app_update(found, dir.join("package"));
        assert!(matches!(state.app_update.phase, Phase::Ready { .. }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_broken_download_is_reported_and_offered_again() {
        let (dir, _runtime, mut state) = state("broken");
        offer(&mut state);
        let exe = dir.join("mc-manager");
        std::fs::write(&exe, "old").unwrap();
        state.app_update.exe = Some(exe.clone());
        let found = release(&state);
        state.apply_app_update(found, dir.join("missing.tar.gz"));
        let ctx = egui::Context::default();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while state.app_update.phase.is_working() {
            assert!(std::time::Instant::now() < deadline, "the job hangs");
            std::thread::sleep(Duration::from_millis(2));
            state.poll_app_update(&ctx);
        }
        assert!(matches!(state.app_update.phase, Phase::Available(_)));
        assert_eq!(state.toasts.len(), 1);
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
