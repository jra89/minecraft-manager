//! Changes to an existing installation that save a restore point: the
//! confirmation dialog, the background job and the list of restore points.

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};

use eframe::egui::{self, RichText, Ui};
use mc_manager::core::disk_space;
use mc_manager::core::import::format_bytes;
use mc_manager::core::loader::{self, Loader, Loaders};
use mc_manager::core::mod_install::{
    add_mod_with_downloader, HttpModDownloader, ModDownloader, RealLatestVersionSource,
};
use mc_manager::core::mod_update::{self, ModUpdate, UpdatePlan};
use mc_manager::core::restore_point::{self, RestorePoint};
use mc_manager::core::server_files::{self, ServerStatus};
use mc_manager::model::installation::Installation;
use mc_manager::mods::catalog::{Catalog, CatalogVersionFile};

use super::installations::{format_unix_seconds, section_heading};
use crate::app::AppState;
use crate::theme;
use crate::ui::modbrowser::BrowserMode;

/// A change the dialog asks about.
#[derive(Debug, Clone)]
pub enum Change {
    AddLoader(Loader),
    Update(UpdatePlan),
    GoBack { point: RestorePoint, worlds: bool },
    DeletePoint(RestorePoint),
}

impl Change {
    fn title(&self) -> &'static str {
        match self {
            Self::AddLoader(_) => "Add Mod Loader",
            Self::Update(_) => "Update mods",
            Self::GoBack { .. } => "Go back",
            Self::DeletePoint(_) => "Delete restore point",
        }
    }

    /// Completes "Close Minecraft before …".
    fn gerund(&self) -> &'static str {
        match self {
            Self::AddLoader(_) => "adding a mod loader",
            Self::Update(_) => "updating mods",
            Self::GoBack { .. } => "going back",
            Self::DeletePoint(_) => "deleting a restore point",
        }
    }

    fn button(&self) -> theme::BlockButton {
        match self {
            Self::AddLoader(_) => theme::BlockButton::new("Back Up & Add").accent(),
            Self::Update(_) => theme::BlockButton::new("Back Up & Update").accent(),
            Self::GoBack { .. } => theme::BlockButton::new("Go Back").accent(),
            Self::DeletePoint(_) => theme::BlockButton::new("Delete").danger(),
        }
    }

    fn draw(&mut self, ui: &mut Ui, name: &str) {
        let strong = |text: String| RichText::new(text).strong().size(15.0);
        let weak = |text: &str| RichText::new(text).weak();
        match self {
            Self::AddLoader(loader) => {
                let loader = loader.label();
                ui.label(strong(format!("Add {loader} to \"{name}\"?")));
                ui.label(weak(&format!(
                    "{loader} lets this installation run mods. Worlds opened with mods don't \
                     work in vanilla Minecraft afterwards, so a restore point with all worlds is \
                     saved first."
                )));
            }
            Self::Update(plan) => {
                ui.label(strong(format!("Update mods in \"{name}\"?")));
                egui::ScrollArea::vertical()
                    .max_height(220.0)
                    .show(ui, |ui| {
                        for line in plan.lines() {
                            ui.label(line);
                        }
                    });
                let warnings = plan.warnings();
                if !warnings.is_empty() {
                    ui.label(RichText::new(warnings).color(theme::ORANGE));
                }
                ui.label(weak(
                    "A restore point with the current mods, their settings and all worlds is \
                     saved first, so you can go back.",
                ));
            }
            Self::GoBack { point, worlds } => {
                ui.label(strong(format!("Bring \"{name}\" back to this point?")));
                ui.label(describe(point));
                ui.label(weak(
                    "Its mods, their settings, the Minecraft version and the mod loader return \
                     to how they were. The current state becomes a restore point, so you can \
                     undo this.",
                ));
                if point.worlds > 0 {
                    ui.add_space(4.0);
                    let label = format!("Also bring back {} world(s)", point.worlds);
                    theme::BlockCheckbox::new(worlds, label).show(ui);
                    ui.label(weak(if *worlds {
                        "What you built in them since then is only kept in the new restore point."
                    } else {
                        "Worlds already opened with newer mods may not work with the older ones."
                    }));
                }
            }
            Self::DeletePoint(point) => {
                ui.label(strong("Delete this restore point?".to_string()));
                ui.label(describe(point));
                ui.label(weak("Its worlds and mods are deleted for good."));
            }
        }
    }
}

/// Disk space a change takes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Space {
    pub needed: u64,
    /// `None` when unknown.
    pub free: Option<u64>,
}

impl Space {
    fn measure(data_dir: &Path, name: &str, change: &Change) -> io::Result<Self> {
        let needed = match change {
            Change::AddLoader(_) => {
                restore_point::next_size(data_dir, name)? + loader::INSTALL_SIZE
            }
            Change::Update(plan) => mod_update::space_needed(data_dir, name, plan)?,
            Change::GoBack { point, .. } => point.size,
            Change::DeletePoint(_) => 0,
        };
        let free = disk_space::free(data_dir);
        Ok(Self { needed, free })
    }

    fn fits(self) -> bool {
        self.free
            .is_none_or(|free| disk_space::fits(self.needed, free))
    }

    fn draw(self, ui: &mut Ui) {
        let Some(free) = self.free.filter(|_| self.needed > 0) else {
            return;
        };
        let needed = format_bytes(self.needed);
        let left = free.saturating_sub(self.needed);
        let (text, color) = if !self.fits() {
            let text = format!(
                "Not enough disk space: this needs about {needed}, and {} is free.",
                format_bytes(free)
            );
            (text, theme::ERROR)
        } else if disk_space::is_low(left) {
            let text = format!(
                "This needs about {needed}. Only {} of disk space would be left.",
                format_bytes(left)
            );
            (text, theme::ORANGE)
        } else {
            let text = format!("Needs about {needed} of {} free.", format_bytes(free));
            (text, theme::TEXT_WEAK)
        };
        ui.label(RichText::new(text).color(color));
    }
}

/// What the open dialog asks.
#[derive(Debug, Clone)]
pub struct Question {
    /// The installation to change.
    pub name: String,
    pub change: Change,
    pub space: Space,
}

impl Question {
    /// Going back without the worlds needs less than measured, so only the
    /// job itself can tell.
    fn can_confirm(&self) -> bool {
        self.space.fits() || matches!(self.change, Change::GoBack { .. })
    }
}

/// What a finished job reports.
enum Finished {
    /// The installation changed.
    Changed(String),
    /// Nothing changed yet; the user decides.
    Ask(Change, Space),
}

type Outcome = Result<Finished, String>;

struct Running {
    name: String,
    what: &'static str,
    outcome: Receiver<Outcome>,
}

/// Dialog, job and list state.
#[derive(Default)]
pub struct InstallationChanges {
    pub confirm: Option<Question>,
    running: Option<Running>,
    /// The restore points last listed, and for which installation.
    points: Option<(String, Vec<RestorePoint>)>,
}

impl InstallationChanges {
    /// The change installation `name` is going through.
    pub fn running(&self, name: &str) -> Option<&'static str> {
        let running = self.running.as_ref().filter(|r| r.name == name)?;
        Some(running.what)
    }

    /// Whether any installation is being changed.
    pub fn is_running(&self) -> bool {
        self.running.is_some()
    }

    /// List the restore points again when they are next shown.
    pub fn forget_points(&mut self) {
        self.points = None;
    }
}

/// Add every file that can be added; the error names the others.
fn add_mods(data_dir: &Path, name: &str, files: Vec<CatalogVersionFile>) -> Result<(), String> {
    let mut downloader = HttpModDownloader::new().map_err(|err| err.to_string())?;
    let mut failed = Vec::new();
    for file in files {
        let (entry, url) = (file.mod_entry(), &file.download_url);
        let added =
            add_mod_with_downloader(data_dir, name, entry, url, file.sha512, &mut downloader);
        if let Err(err) = added {
            failed.push(format!("{} ({err})", file.project_name));
        }
    }
    if failed.is_empty() {
        return Ok(());
    }
    let failed = failed.join(", ");
    Err(format!(
        "the mod loader was added, but these mods were not, so add them again: {failed}"
    ))
}

fn describe(point: &RestorePoint) -> String {
    let worlds = match point.worlds {
        0 => "no worlds".to_string(),
        n => format!("{n} world(s)"),
    };
    format!(
        "{} · {} · {worlds}, {}",
        format_unix_seconds(point.created_at),
        point.reason,
        format_bytes(point.size)
    )
}

impl AppState {
    /// Draw the dialog when it is open, and collect a finished job.
    pub fn draw_installation_change(&mut self, ctx: &egui::Context) {
        self.poll_installation_change();
        if self.changes.running.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(150));
        }
        let Some(mut question) = self.changes.confirm.take() else {
            return;
        };
        let (mut open, mut cancelled, mut confirmed) = (true, false, false);
        egui::Window::new(
            RichText::new(question.change.title()).font(theme::title_bold_font(14.0)),
        )
        .id(egui::Id::new("installation_change"))
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .min_size([460.0, 0.0])
        .default_pos(ctx.screen_rect().center() - egui::vec2(230.0, 110.0))
        .show(ctx, |ui| {
            question.change.draw(ui, &question.name);
            question.space.draw(ui);
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let button = question.change.button().enabled(question.can_confirm());
                confirmed = button.show(ui).clicked();
                cancelled = theme::BlockButton::new("Cancel").show(ui).clicked();
            });
        });
        if confirmed {
            self.start_installation_change(question.name, question.change);
        } else if open && !cancelled {
            self.changes.confirm = Some(question);
        }
    }

    fn start_installation_change(&mut self, name: String, change: Change) {
        let (data_dir, target) = (self.data_dir.clone(), name.clone());
        let unchanged = |what: &str, err: String| format!("{what}, and nothing was changed: {err}");
        match &change {
            Change::AddLoader(loader) => {
                let (loaders, loader) = (Loaders::new(&data_dir), *loader);
                self.run_installation_change(
                    name,
                    change.gerund(),
                    "saving a restore point…",
                    async move {
                        let added = loaders.add_to(&target, loader).await;
                        added
                            .map(|added| Finished::Changed(added.summary()))
                            .map_err(|err| {
                                let what = format!("{} was not added", loader.label());
                                unchanged(&what, err.to_string())
                            })
                    },
                );
            }
            Change::Update(plan) => {
                let plan = plan.clone();
                self.run_installation_change(name, change.gerund(), "updating mods…", async move {
                    blocking(move || {
                        let mut http = HttpModDownloader::new().map_err(|err| err.to_string())?;
                        let fetch = |url: &str, to: &Path| http.download(url, to);
                        mod_update::apply_updates(&data_dir, &target, plan, fetch)
                            .map(|applied| Finished::Changed(applied.summary()))
                            .map_err(|err| err.explain())
                    })
                    .await
                });
            }
            Change::GoBack { point, worlds } => {
                let (id, worlds, reason) = (point.id.clone(), *worlds, point.reason.clone());
                self.run_installation_change(name, change.gerund(), "going back…", async move {
                    blocking(move || {
                        restore_point::restore(&data_dir, &target, &id, worlds)
                            .map(|_| format!("\"{target}\" is back to \"{reason}\""))
                            .map(Finished::Changed)
                            .map_err(|err| err.to_string())
                    })
                    .await
                });
            }
            Change::DeletePoint(point) => {
                let id = point.id.clone();
                self.run_installation_change(name, change.gerund(), "deleting…", async move {
                    blocking(move || {
                        restore_point::delete(&data_dir, &target, &id)
                            .map(|()| Finished::Changed("Restore point deleted".to_string()))
                            .map_err(|err| err.to_string())
                    })
                    .await
                });
            }
        }
    }

    /// Measure the disk space `change` takes, then ask the user.
    pub fn ask_installation_change(&mut self, name: &str, change: Change) {
        let question = ask(self.data_dir.clone(), name.to_string(), change.clone());
        self.run_installation_change(name.to_string(), change.gerund(), "checking…", question);
    }

    /// Find the loader for the installed mods, then ask the user.
    pub fn ask_add_loader(&mut self, inst: &Installation) {
        let (data_dir, inst) = (self.data_dir.clone(), inst.clone());
        let name = inst.name.clone();
        self.run_installation_change(name, "adding a mod loader", "checking mods…", async move {
            let (dir, installation) = (data_dir.clone(), inst.clone());
            let best = tokio::task::spawn_blocking(move || {
                loader::best_for_installed(&dir, &installation)
            });
            let loader = best.await.map_err(|err| err.to_string())?;
            let loader = loader
                .ok_or_else(|| format!("no mod loader runs on Minecraft {}", inst.mc_version))?;
            ask(data_dir, inst.name, Change::AddLoader(loader)).await
        });
    }

    /// Find out what updating `requested` takes, then ask the user.
    pub fn plan_mod_updates(&mut self, inst: &Installation, requested: Vec<ModUpdate>) {
        if requested.is_empty() {
            return;
        }
        let inst = inst.clone();
        let catalog = Catalog::from_settings(&self.settings).with_loader(inst.active_loader());
        let source = RealLatestVersionSource::from_settings(&self.settings);
        let (data_dir, name) = (self.data_dir.clone(), inst.name.clone());
        self.run_installation_change(name, "updating mods", "checking needed mods…", async move {
            let plan = mod_update::plan_updates(&inst, requested, &catalog, &source).await;
            ask(data_dir, inst.name, Change::Update(plan)).await
        });
    }

    /// Add `loader` to installation `name`, which has none, then `files`.
    pub fn add_mods_with_loader(
        &mut self,
        name: &str,
        loader: Loader,
        files: Vec<CatalogVersionFile>,
    ) {
        let (data_dir, target) = (self.data_dir.clone(), name.to_string());
        let job = async move {
            let added = Loaders::new(&data_dir).add_to(&target, loader).await;
            let added = added.map_err(|err| {
                let label = loader.label();
                format!("{label} was not added, and nothing was changed: {err}")
            })?;
            let summary = format!("{} Then added {} mod(s).", added.summary(), files.len());
            blocking(move || {
                add_mods(&data_dir, &target, files).map(|()| Finished::Changed(summary))
            })
            .await
        };
        let what = "adding the mod loader and mods…";
        if !self.run_installation_change(name.to_string(), "adding mods", what, job) {
            return;
        }
        let mode = BrowserMode::Installation(name.to_string());
        let browsers = [self.mod_browser.as_mut(), self.library.browser.as_mut()];
        for browser in browsers.into_iter().flatten().filter(|b| b.mode == mode) {
            browser.clear_picks();
        }
    }

    /// Run `job` in the background unless something is in the way. `before`
    /// completes "Close Minecraft before …". Returns whether it started.
    fn run_installation_change(
        &mut self,
        name: String,
        before: &str,
        what: &'static str,
        job: impl Future<Output = Outcome> + Send + 'static,
    ) -> bool {
        if self.changes.running.is_some() || self.mod_op_active {
            self.show_toast("Wait for the current change to finish, then try again");
            return false;
        }
        if let Some(reason) = self.change_blocker(&name, before) {
            self.show_error(reason);
            return false;
        }
        let (tx, outcome) = std::sync::mpsc::channel();
        self.runtime.spawn(async move {
            let _ = tx.send(job.await);
        });
        self.changes.running = Some(Running {
            name,
            what,
            outcome,
        });
        true
    }

    fn poll_installation_change(&mut self) {
        let Some(running) = self.changes.running.take() else {
            return;
        };
        let outcome = match running.outcome.try_recv() {
            Ok(outcome) => outcome,
            Err(TryRecvError::Empty) => {
                self.changes.running = Some(running);
                return;
            }
            Err(TryRecvError::Disconnected) => Err("the task stopped unexpectedly".into()),
        };
        self.finish_installation_change(&running.name, outcome);
    }

    fn finish_installation_change(&mut self, name: &str, outcome: Outcome) {
        let summary = match outcome {
            Ok(Finished::Ask(change, space)) => {
                let name = name.to_string();
                self.changes.confirm = Some(Question {
                    name,
                    change,
                    space,
                });
                return;
            }
            Ok(Finished::Changed(summary)) => Ok(summary),
            Err(err) => Err(err),
        };
        self.refresh_installations();
        self.invalidate_outdated();
        self.low_disk.checked = None;
        match summary {
            Ok(summary) => self.show_success(summary),
            Err(err) => {
                self.installation_error = Some(format!("\"{name}\": {err}"));
                self.fail("change installation", err, None);
                return;
            }
        }
        self.sync_browsers();
        self.request_auto_backup(name);
        let needs_server_files = self.installations.iter().any(|inst| {
            inst.name == name
                && inst.server.enabled
                && !matches!(
                    server_files::server_status(&self.data_dir, inst),
                    ServerStatus::Ready { .. }
                )
        });
        if needs_server_files {
            self.start_server_provisioning(name);
        }
    }

    /// The restore points of installation `name`, newest first.
    pub fn restore_points(&mut self, name: &str) -> Vec<RestorePoint> {
        if let Some((listed_for, points)) = &self.changes.points {
            if listed_for == name {
                return points.clone();
            }
        }
        let points = restore_point::list(&self.data_dir, name).unwrap_or_else(|err| {
            self.installation_error = Some(format!("Could not list the restore points: {err}"));
            Vec::new()
        });
        self.changes.points = Some((name.to_string(), points.clone()));
        points
    }
}

async fn ask(data_dir: PathBuf, name: String, change: Change) -> Outcome {
    blocking(move || {
        let space = Space::measure(&data_dir, &name, &change);
        space
            .map(|space| Finished::Ask(change, space))
            .map_err(|err| err.to_string())
    })
    .await
}

async fn blocking(job: impl FnOnce() -> Outcome + Send + 'static) -> Outcome {
    let done = tokio::task::spawn_blocking(job).await;
    done.unwrap_or_else(|err| Err(format!("the task stopped unexpectedly: {err}")))
}

/// The installation page's list of restore points. Hidden while empty.
pub fn draw_restore_points(state: &mut AppState, ui: &mut Ui, inst: &Installation) {
    let points = state.restore_points(&inst.name);
    if points.is_empty() {
        return;
    }
    let idle = state.changes.running.is_none();
    section_heading(ui, &format!("Restore points ({})", points.len()));
    for point in points {
        ui.horizontal(|ui| {
            ui.add_space(8.0);
            ui.label(describe(&point));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let button = |label| theme::BlockButton::new(label).size(12.0).enabled(idle);
                let delete = button("Delete").danger().show(ui).clicked();
                let back = button("Go back…").show(ui).clicked();
                let change = if back {
                    let worlds = point.worlds > 0;
                    Change::GoBack { point, worlds }
                } else if delete {
                    Change::DeletePoint(point)
                } else {
                    return;
                };
                state.ask_installation_change(&inst.name, change);
            });
        });
    }
    ui.add_space(4.0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use mc_manager::model::installation::{create_installation, load_installation};

    fn state_with_hub(tag: &str) -> (std::path::PathBuf, tokio::runtime::Runtime, AppState) {
        let dir =
            std::env::temp_dir().join(format!("mc-manager-change-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let inst = create_installation(&dir, "Hub", "1.21.1", false).unwrap();
        std::fs::write(inst.dir(&dir).join("mods/a.jar"), "working").unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let mut state = AppState::from_data_dir(dir.clone(), runtime.handle().clone());
        state.refresh_installations();
        (dir, runtime, state)
    }

    fn finish(state: &mut AppState) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while state.changes.running.is_some() {
            assert!(std::time::Instant::now() < deadline, "the job hangs");
            std::thread::sleep(std::time::Duration::from_millis(5));
            state.poll_installation_change();
        }
    }

    #[test]
    fn a_restore_point_can_be_gone_back_to_and_deleted() {
        let (dir, _runtime, mut state) = state_with_hub("back");
        assert!(state.restore_points("Hub").is_empty());
        let point = restore_point::create(&dir, "Hub", "Before updating A").unwrap();
        state.refresh_installations();
        assert_eq!(state.restore_points("Hub"), std::slice::from_ref(&point));
        let jar = state.installations[0].dir(&dir).join("mods/a.jar");
        std::fs::write(&jar, "broken").unwrap();

        let worlds = false;
        let back = Change::GoBack {
            point: point.clone(),
            worlds,
        };
        state.start_installation_change("Hub".into(), back);
        assert!(state.changes.running("Hub").is_some());
        finish(&mut state);
        assert_eq!(std::fs::read(&jar).unwrap(), b"working");
        assert_eq!(state.restore_points("Hub").len(), 2);

        state.start_installation_change("Hub".into(), Change::DeletePoint(point.clone()));
        finish(&mut state);
        assert!(!point.dir.exists());
        assert_eq!(state.restore_points("Hub").len(), 1);
        assert_eq!(state.installation_error, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Clicking Update only asks; files change after the confirmation.
    #[test]
    fn a_planned_update_waits_for_the_user() {
        let (dir, _runtime, mut state) = state_with_hub("plan");
        let plan = UpdatePlan {
            missing: vec!["ghost".into()],
            ..Default::default()
        };
        state.ask_installation_change("Hub", Change::Update(plan.clone()));
        finish(&mut state);
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        for _ in 0..3 {
            let _ = ctx.run(Default::default(), |ctx| {
                state.draw_installation_change(ctx)
            });
        }
        let mut question = state.changes.confirm.clone().unwrap();
        assert_eq!(question.name, "Hub");
        assert!(matches!(&question.change, Change::Update(asked) if *asked == plan));
        // Saved once, with room to put it back.
        assert_eq!(question.space.needed, 2 * "working".len() as u64);
        assert!(question.can_confirm());
        question.space.needed = 1 << 60;
        assert!(!question.can_confirm(), "it would fill the disk");
        assert!(state.changes.running.is_none());
        assert!(state.restore_points("Hub").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failure_is_shown_and_a_locked_installation_is_left_alone() {
        let (dir, _runtime, mut state) = state_with_hub("fail");
        let mut point = restore_point::create(&dir, "Hub", "x").unwrap();
        let lock = restore_point::InstallationLock::acquire(&dir, "Hub").unwrap();
        state.start_installation_change("Hub".into(), Change::DeletePoint(point.clone()));
        assert!(state.changes.running.is_none());
        assert!(point.dir.exists());
        drop(lock);

        point.id = "gone".into();
        let worlds = false;
        state.start_installation_change("Hub".into(), Change::GoBack { point, worlds });
        finish(&mut state);
        let shown = state.installation_error.clone().unwrap();
        assert!(shown.contains("no restore point"), "{shown}");
        assert!(load_installation(&dir, "Hub").is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
