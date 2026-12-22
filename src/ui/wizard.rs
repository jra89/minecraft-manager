//! The "New Installation" wizard.
//!
//! A six-step flow opened from the Installations tab:
//! Name → Version → Mods → Resource Packs → Server → Review.
//!
//! The step state machine ([`Step`], [`WizardState`]) is pure — it uses no
//! egui types — so next/back/validation logic is unit-testable. Only the
//! draw functions and the background-task spawners touch the UI and the
//! tokio runtime.
//!
//! The Mods and Resource Packs steps embed the shared mod browser
//! ([`crate::ui::modbrowser`]) in wizard mode: what is ticked or pasted as a
//! link goes on its list, which also decides the mod loader. The background
//! create job installs the list right after the client files (live progress,
//! cancellable).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use eframe::egui::{self, Color32, RichText, Ui};
use futures::StreamExt;
use tokio::runtime::Handle;

use mc_manager::core::client_install::{
    new_cancel_token, ClientInstallError, ClientInstaller, InstallOptions, RuleContext,
};
use mc_manager::core::java::{self, JavaDownloadProgress, JavaManager};
use mc_manager::core::launcher;
use mc_manager::core::loader::Loader;
use mc_manager::core::mod_install::{
    add_mod_with_downloader, add_pack_with_downloader, HttpModDownloader,
};
use mc_manager::core::mojang::MojangClient;
use mc_manager::model::installation;
use mc_manager::model::settings::Settings;
use mc_manager::mods::catalog::{CatalogKind, CatalogVersionFile};

use crate::app::AppState;
use crate::theme;
use crate::ui::modbrowser::{BrowserAction, BrowserMode, ModBrowser};

/// Error color for validation / failure messages.
const ERROR_RED: Color32 = theme::ERROR;

// ---------------------------------------------------------------------------
// Steps
// ---------------------------------------------------------------------------

/// The six wizard steps, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Name,
    Version,
    Mods,
    Packs,
    Server,
    Review,
}

impl Step {
    /// All steps in order.
    pub const ALL: [Step; 6] = [
        Step::Name,
        Step::Version,
        Step::Mods,
        Step::Packs,
        Step::Server,
        Step::Review,
    ];

    /// Position of the step (0-based).
    pub const fn index(self) -> usize {
        match self {
            Step::Name => 0,
            Step::Version => 1,
            Step::Mods => 2,
            Step::Packs => 3,
            Step::Server => 4,
            Step::Review => 5,
        }
    }

    /// Short label for the step chip in the header.
    pub const fn label(self) -> &'static str {
        match self {
            Step::Name => "Name",
            Step::Version => "Version",
            Step::Mods => "Mods",
            Step::Packs => "Resource Packs",
            Step::Server => "Server",
            Step::Review => "Review",
        }
    }

    /// The step at `index`, if any.
    pub fn from_index(index: usize) -> Option<Step> {
        Self::ALL.get(index).copied()
    }

    /// The following step, if this is not the last one.
    pub fn next(self) -> Option<Step> {
        Self::from_index(self.index() + 1)
    }

    /// The previous step, if this is not the first one.
    pub fn back(self) -> Option<Step> {
        self.index().checked_sub(1).and_then(Self::from_index)
    }
}

/// Full step titles shown in the step body.
fn step_title(step: Step) -> &'static str {
    match step {
        Step::Name => "Step 1 — Name your installation",
        Step::Version => "Step 2 — Pick a Minecraft version",
        Step::Mods => "Step 3 — Mods",
        Step::Packs => "Step 4 — Resource packs",
        Step::Server => "Step 5 — Dedicated server",
        Step::Review => "Step 6 — Review & create",
    }
}

// ---------------------------------------------------------------------------
// Version step (Mojang) state
// ---------------------------------------------------------------------------

/// Loading state of the Version step list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionsStatus {
    /// The version list has not been requested yet.
    Idle,
    /// The list is being fetched from Mojang (Java info arrives per row).
    Loading,
    /// The version list is shown; Java info may still be filling in.
    Loaded,
    /// Loading failed (e.g. no network and no cache yet).
    Failed(String),
}

/// One row in the Version step list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionRow {
    /// Version id (e.g. `1.21.11`).
    pub id: String,
    /// `"release"` or `"old_release"`.
    pub kind: String,
    /// Required Java major version (once the version JSON resolved).
    pub java_required: Option<u32>,
    /// Whether a suitable Java is already available — a dry check that
    /// never triggers a download.
    pub java_available: Option<bool>,
}

/// Events the background version loader sends to the wizard.
pub enum VersionsEvent {
    /// The manifest arrived: the rows (Java info pending) plus the version
    /// to preselect (the newest release).
    Loaded {
        default_id: String,
        rows: Vec<VersionRow>,
    },
    /// Java info for one row.
    Resolved {
        index: usize,
        java_required: u32,
        java_available: bool,
    },
    /// The whole load failed (no rows).
    Failed(String),
}

// ---------------------------------------------------------------------------
// Create job state
// ---------------------------------------------------------------------------

/// Events from the background client-install job.
pub enum CreateEvent {
    /// Live progress snapshot.
    Progress {
        files_done: u64,
        files_total: u64,
        current: Option<String>,
    },
    /// The installation's Java runtime is being downloaded (shared managed
    /// runtime; only when it is not installed yet).
    Java(JavaDownloadProgress),
    /// The job finished. `cancelled` = the user cancelled.
    Finished {
        ok: bool,
        cancelled: bool,
        error: Option<String>,
    },
}

/// Outcome of the background create job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobOutcome {
    /// All client files are ready.
    Ok,
    /// The user cancelled; the fresh installation is rolled back.
    Cancelled,
    /// The install failed; the installation is kept and retryable.
    Failed,
}

/// Live state of the background create job (client file install).
pub struct Creating {
    /// Final installation name (possibly collision-suffixed).
    pub name: String,
    /// The Minecraft version being installed.
    pub version: String,
    /// Stops the installer at the next file boundary.
    pub cancel: Arc<AtomicBool>,
    /// The user pressed Cancel; the task has not reported back yet.
    pub cancel_requested: bool,
    files_done: u64,
    files_total: u64,
    current: Option<String>,
    /// Java runtime download in progress (after the client files).
    java: Option<JavaDownloadProgress>,
    /// Set once the job has failed.
    pub error: Option<String>,
    /// The job imports an existing folder (copy first, then client files).
    pub imported: bool,
    rx: mpsc::Receiver<CreateEvent>,
}

impl Creating {
    /// A fresh job state fed by `rx`.
    pub(crate) fn new(
        name: String,
        version: String,
        cancel: Arc<AtomicBool>,
        imported: bool,
        rx: mpsc::Receiver<CreateEvent>,
    ) -> Self {
        Creating {
            name,
            version,
            cancel,
            cancel_requested: false,
            files_done: 0,
            files_total: 0,
            current: None,
            java: None,
            error: None,
            imported,
            rx,
        }
    }

    /// A progress state fed by `rx` (screenshots / headless tests).
    #[cfg(test)]
    pub(crate) fn for_test(name: &str, rx: mpsc::Receiver<CreateEvent>) -> Self {
        Creating {
            name: name.to_string(),
            version: "1.21.11".to_string(),
            cancel: new_cancel_token(),
            cancel_requested: false,
            files_done: 0,
            files_total: 0,
            current: None,
            java: None,
            error: None,
            imported: false,
            rx,
        }
    }

    /// Install progress in `0.0..=1.0` (0 while the total is unknown).
    pub fn percent(&self) -> f32 {
        if let Some(java) = &self.java {
            return if java.extracting || java.total == 0 {
                1.0
            } else {
                (java.downloaded as f32 / java.total as f32).min(1.0)
            };
        }
        if self.files_total == 0 {
            0.0
        } else {
            (self.files_done as f32) / (self.files_total as f32)
        }
    }

    /// Drain job events. Returns `Some` once the job has finished.
    pub fn poll(&mut self) -> Option<JobOutcome> {
        loop {
            match self.rx.try_recv() {
                Ok(CreateEvent::Progress {
                    files_done,
                    files_total,
                    current,
                }) => {
                    self.files_done = files_done;
                    self.files_total = files_total;
                    self.current = current;
                    self.java = None;
                }
                Ok(CreateEvent::Java(progress)) => {
                    self.java = Some(progress);
                }
                Ok(CreateEvent::Finished {
                    ok,
                    cancelled,
                    error,
                }) => {
                    if ok {
                        return Some(JobOutcome::Ok);
                    }
                    if cancelled {
                        return Some(JobOutcome::Cancelled);
                    }
                    self.error = error;
                    return Some(JobOutcome::Failed);
                }
                Err(mpsc::TryRecvError::Empty) => return None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    if self.error.is_none() {
                        self.error = Some("The install task stopped unexpectedly.".to_string());
                    }
                    return Some(JobOutcome::Failed);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Wizard state machine (egui-free)
// ---------------------------------------------------------------------------

/// The "New Installation" wizard state machine.
///
/// `next`/`back`/validation are pure; background work (version list,
/// catalog search, client install) is driven through the spawner/poller
/// methods and reported back via the event channels.
pub struct WizardState {
    /// The current step.
    pub step: Step,
    /// Step 1 — the installation name.
    pub name: String,
    /// Step 2 — the chosen (or typed) version id; empty until set.
    pub version: String,
    /// Step 2 — the version list rows (filled as loading progresses).
    pub version_rows: Vec<VersionRow>,
    pub versions_status: VersionsStatus,
    /// The version-load failure was already surfaced as a toast (so the
    /// toast is not re-pushed on every frame while the error is shown).
    pub versions_failed_toasted: bool,
    versions_rx: Option<mpsc::Receiver<VersionsEvent>>,
    /// Step 3 — mod browser (the shared panel, wizard mode).
    pub mod_browser: Option<ModBrowser>,
    /// Step 4 — resource pack browser (the shared panel, wizard mode).
    pub pack_browser: Option<ModBrowser>,
    /// Step 5 — dedicated server toggle.
    pub server_enabled: bool,
    /// Step 5 — server port (only used when the server is enabled).
    pub server_port: String,
    /// Step-local validation message (cleared on every navigation).
    pub validation_error: Option<String>,
    /// Failure of the local create step; shown with Retry/Close.
    pub create_error: Option<String>,
    /// The background create job, while it runs.
    pub creating: Option<Creating>,
    /// "Import existing folder" mode (replaces the steps while open).
    pub import: Option<crate::ui::import::ImportView>,
}

impl WizardState {
    /// A background job is running (the version list load, or the create
    /// job that has not failed yet): the app must keep repainting so its
    /// progress shows — without a repaint request the window is only
    /// redrawn on input and appears frozen (black on some Windows GPUs).
    pub fn is_busy(&self) -> bool {
        self.versions_rx.is_some()
            || self.creating.as_ref().is_some_and(|c| c.error.is_none())
            || self.import.as_ref().is_some_and(|i| i.is_busy())
    }

    /// A fresh wizard: on the Name step, name `My Minecraft`, server off,
    /// port `25565`.
    pub fn new() -> Self {
        Self {
            step: Step::Name,
            name: "My Minecraft".to_string(),
            version: String::new(),
            version_rows: Vec::new(),
            versions_status: VersionsStatus::Idle,
            versions_failed_toasted: false,
            versions_rx: None,
            mod_browser: None,
            pack_browser: None,
            server_enabled: false,
            server_port: "25565".to_string(),
            validation_error: None,
            create_error: None,
            creating: None,
            import: None,
        }
    }

    /// Test hook: a wizard sitting on the given step with a pre-built
    /// mod/pack browser attached (the headless browser tests drive this).
    #[cfg(test)]
    pub fn new_with_browser(step: Step, browser: Option<ModBrowser>) -> Self {
        let mut w = Self::new();
        w.step = step;
        w.mod_browser = browser;
        w
    }

    /// Whether the user is on the last step (the footer shows Create).
    pub fn on_review(&self) -> bool {
        self.step == Step::Review
    }

    /// Validation for the current step. `Ok(())` means Next may advance.
    pub fn validate_step(&self) -> Result<(), String> {
        match self.step {
            Step::Name => {
                let name = self.name.trim();
                if name.is_empty() {
                    Err("Give the installation a name.".to_string())
                } else {
                    installation::validate_name(name).map_err(|err| err.to_string())?;
                    Ok(())
                }
            }
            Step::Version => {
                if self.version.trim().is_empty() {
                    Err("Pick a Minecraft version (or type one).".to_string())
                } else {
                    Ok(())
                }
            }
            Step::Mods => picks_ready(self.mod_browser.as_ref()),
            Step::Packs => picks_ready(self.pack_browser.as_ref()),
            Step::Server => {
                if self.server_enabled {
                    parse_port(&self.server_port).map(|_| ())
                } else {
                    Ok(())
                }
            }
            Step::Review => Ok(()), // create validates everything again
        }
    }

    /// The mods to install, with the ones they need.
    pub fn mod_files(&self) -> Vec<CatalogVersionFile> {
        files_of(self.mod_browser.as_ref())
    }

    /// The resource packs to install.
    pub fn pack_files(&self) -> Vec<CatalogVersionFile> {
        files_of(self.pack_browser.as_ref())
    }

    /// The mod loader that runs the picked mods.
    fn loader(&self) -> Option<Loader> {
        self.mod_browser.as_ref()?.picks().loader()
    }

    /// Advance one step if the current one is valid; records the error
    /// message and stays put otherwise.
    pub fn next(&mut self) -> Result<(), String> {
        if let Err(msg) = self.validate_step() {
            self.validation_error = Some(msg.clone());
            return Err(msg);
        }
        let Some(next) = self.step.next() else {
            return Err("This is the last step — use Create.".to_string());
        };
        self.validation_error = None;
        self.step = next;
        Ok(())
    }

    /// The browser of the current step.
    fn step_browser(&self) -> Option<&ModBrowser> {
        match self.step {
            Step::Mods => self.mod_browser.as_ref(),
            Step::Packs => self.pack_browser.as_ref(),
            _ => None,
        }
    }

    /// Go back one step (always allowed; a no-op on the first step).
    pub fn back(&mut self) {
        if let Some(prev) = self.step.back() {
            self.step = prev;
        }
        self.validation_error = None;
        self.create_error = None;
    }

    /// Use Minecraft `version` instead, and search both browsers for it again.
    pub fn switch_version(&mut self, version: &str, runtime: &Handle) {
        self.version = version.trim().to_string();
        self.validation_error = None;
        for browser in [self.mod_browser.as_mut(), self.pack_browser.as_mut()]
            .into_iter()
            .flatten()
        {
            browser.switch_game_version(Some(self.version.clone()), runtime);
        }
    }

    /// Kick off the background version-list load (Version step entry).
    /// No-op while already loading or loaded.
    pub fn start_version_load(&mut self, data_dir: &Path, runtime: &Handle) {
        if !matches!(
            self.versions_status,
            VersionsStatus::Idle | VersionsStatus::Failed(_)
        ) {
            return;
        }
        self.version_rows.clear();
        self.versions_status = VersionsStatus::Loading;
        self.versions_failed_toasted = false;
        let (tx, rx) = mpsc::channel();
        self.versions_rx = Some(rx);
        let data_dir = data_dir.to_path_buf();
        runtime.spawn(load_versions(data_dir, tx));
    }

    /// Apply one event from the background version loader.
    pub fn apply_versions_event(&mut self, event: VersionsEvent) {
        match event {
            VersionsEvent::Loaded { default_id, rows } => {
                // Preselect the newest release unless the user already
                // typed a version.
                if self.version.trim().is_empty() {
                    self.version = default_id;
                }
                self.version_rows = rows;
                self.versions_status = VersionsStatus::Loaded;
            }
            VersionsEvent::Resolved {
                index,
                java_required,
                java_available,
            } => {
                if let Some(row) = self.version_rows.get_mut(index) {
                    row.java_required = Some(java_required);
                    row.java_available = Some(java_available);
                }
            }
            VersionsEvent::Failed(msg) => {
                self.versions_status = VersionsStatus::Failed(msg);
                self.versions_rx = None;
            }
        }
    }

    /// Drain pending version-loader events (call once per frame).
    pub fn poll_versions(&mut self) {
        let Some(rx) = self.versions_rx.take() else {
            return;
        };
        let mut events = Vec::new();
        let mut disconnected = false;
        loop {
            match rx.try_recv() {
                Ok(event) => events.push(event),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        if !disconnected {
            self.versions_rx = Some(rx);
        }
        for event in events {
            self.apply_versions_event(event);
        }
    }
}

fn files_of(browser: Option<&ModBrowser>) -> Vec<CatalogVersionFile> {
    browser.map_or_else(Vec::new, |browser| browser.picks().files())
}

/// Whether the picks can be installed as they are.
fn picks_ready(browser: Option<&ModBrowser>) -> Result<(), String> {
    let Some(browser) = browser else {
        return Ok(());
    };
    if browser.is_resolving() {
        return Err("Wait until your list has been looked up.".to_string());
    }
    if browser.picks().problem().is_some() {
        return Err(
            "Not everything on your list can be used together. The list says what to change."
                .to_string(),
        );
    }
    Ok(())
}

/// Parse a TCP port from user input.
pub fn parse_port(text: &str) -> Result<u16, String> {
    let trimmed = text.trim();
    match trimmed.parse::<u16>() {
        Ok(0) => Err("The server port must be between 1 and 65535.".to_string()),
        Ok(port) => Ok(port),
        Err(_) => Err(format!(
            "Server port '{trimmed}' must be a number between 1 and 65535."
        )),
    }
}

// ---------------------------------------------------------------------------
// Background tasks
// ---------------------------------------------------------------------------

/// Background loader for the Version step.
///
/// 1. Fetch the version manifest (cached after the first run).
/// 2. Send the release list (newest first) for immediate display.
/// 3. Resolve each release's required Java major from its JSON and dry-check
///    local availability (`JavaManager::has_java` — never downloads),
///    memoized per major, one event per row.
async fn load_versions(data_dir: PathBuf, tx: mpsc::Sender<VersionsEvent>) {
    let mojang = MojangClient::new(&data_dir);
    let manifest = match mojang.version_manifest(false).await {
        Ok(manifest) => manifest,
        Err(err) => {
            let _ = tx.send(VersionsEvent::Failed(err.to_string()));
            return;
        }
    };

    // Releases and old releases only, newest first — snapshots, alphas and
    // betas would bury the list in noise.
    let rows: Vec<VersionRow> = manifest
        .versions
        .iter()
        .filter(|v| v.kind == "release" || v.kind == "old_release")
        .map(|v| VersionRow {
            id: v.id.clone(),
            kind: v.kind.clone(),
            java_required: None,
            java_available: None,
        })
        .collect();
    if rows.is_empty() {
        let _ = tx.send(VersionsEvent::Failed(
            "The Mojang version manifest contains no releases.".to_string(),
        ));
        return;
    }
    let default_id = manifest.latest.release.clone();
    let _ = tx.send(VersionsEvent::Loaded {
        default_id,
        rows: rows.clone(),
    });

    let manager = Arc::new(JavaManager::new(&data_dir));
    let memo: Arc<Mutex<HashMap<u32, bool>>> = Arc::new(Mutex::new(HashMap::new()));

    futures::stream::iter(rows.into_iter().enumerate())
        .map(|(index, row)| {
            let mojang = mojang.clone();
            let manager = Arc::clone(&manager);
            let memo = Arc::clone(&memo);
            let tx = tx.clone();
            async move {
                let id = row.id.clone();
                let version = match mojang.version(&id, false).await {
                    Ok(version) => version,
                    Err(err) => {
                        tracing::warn!(version = %id, error = %err, "wizard: could not load version JSON");
                        return;
                    }
                };
                let major = java::required_major_for(&version.java_version);
                let cached = memo.lock().unwrap().get(&major).copied();
                let available = match cached {
                    Some(cached) => cached,
                    None => {
                        let manager = Arc::clone(&manager);
                        let ok = tokio::task::spawn_blocking(move || manager.has_java(major))
                            .await
                            .unwrap_or(false);
                        // A concurrent row may have memoized the same major
                        // meanwhile — the check is idempotent, so first write wins.
                        memo.lock().unwrap().insert(major, ok);
                        ok
                    }
                };
                let _ = tx.send(VersionsEvent::Resolved {
                    index,
                    java_required: major,
                    java_available: available,
                });
            }
        })
        .buffer_unordered(8)
        .for_each(|_| std::future::ready(()))
        .await;
}

pub(crate) enum JobResult {
    Ok,
    Cancelled,
    Failed(String),
}

/// Install the client files for `version` into the shared data store with
/// live progress and cancellation.
pub(crate) async fn install_client_files(
    data_dir: &Path,
    version: &str,
    cancel: &Arc<AtomicBool>,
    tx: &mpsc::Sender<CreateEvent>,
) -> JobResult {
    let installer = ClientInstaller::for_data_dir(data_dir);
    let progress_tx = tx.clone();
    let mut options = InstallOptions {
        context: RuleContext::current(),
        cancel_token: Some(Arc::clone(cancel)),
        progress: Some(Box::new(move |progress| {
            let _ = progress_tx.send(CreateEvent::Progress {
                files_done: progress.files_done,
                files_total: progress.files_total,
                current: progress.current_name,
            });
        })),
    };
    match installer.install(version, &mut options).await {
        Ok(result) => {
            tracing::info!(
                version,
                java_required = result.java_required,
                "wizard: client files ready"
            );
            JobResult::Ok
        }
        Err(ClientInstallError::Cancelled) => JobResult::Cancelled,
        Err(err) => {
            tracing::warn!(version, error = %err, "wizard: client install failed");
            JobResult::Failed(err.to_string())
        }
    }
}

/// Download the managed Java runtime `version` needs, unless it is already
/// installed or auto-download is off. A failed download does not fail the
/// create job (it is retried on Play); only a cancel does.
pub(crate) async fn prefetch_java(
    data_dir: &Path,
    version: &str,
    cancel: &Arc<AtomicBool>,
    tx: &mpsc::Sender<CreateEvent>,
) -> JobResult {
    let manager = JavaManager::new(data_dir);
    if !manager.settings().auto_java_download {
        return JobResult::Ok;
    }
    let required = match MojangClient::new(data_dir).version(version, false).await {
        Ok(v) => java::required_major_for(&v.java_version),
        Err(err) => {
            tracing::warn!(version, error = %err, "wizard: no version JSON for the Java prefetch");
            return JobResult::Ok;
        }
    };
    let major = java::managed_major(required);
    if manager.managed_java(major).is_some() {
        return JobResult::Ok;
    }
    let progress_tx = tx.clone();
    let on_progress = move |p: JavaDownloadProgress| {
        let _ = progress_tx.send(CreateEvent::Java(p));
    };
    let _ = tx.send(CreateEvent::Java(JavaDownloadProgress {
        major,
        downloaded: 0,
        total: 0,
        extracting: false,
    }));
    let download = manager.ensure_runtime(major, Some(&on_progress));
    // Cancelling leaves only a staging dir, cleaned up by the next download
    // of this major.
    match until_cancelled(download, cancel).await {
        None => JobResult::Cancelled,
        Some(result) => {
            if let Err(err) = result {
                tracing::warn!(major, error = %err, "wizard: Java prefetch failed; retried on Play");
            }
            JobResult::Ok
        }
    }
}

/// Install the mod loader of installation `name`, if it has one.
pub(crate) async fn install_loader(
    data_dir: &Path,
    name: &str,
    cancel: &Arc<AtomicBool>,
    tx: &mpsc::Sender<CreateEvent>,
) -> JobResult {
    let installation = match installation::load_installation(data_dir, name) {
        Ok(installation) => installation,
        Err(err) => return JobResult::Failed(err.to_string()),
    };
    if installation.active_loader().is_none() {
        return JobResult::Ok;
    }
    let _ = tx.send(CreateEvent::Progress {
        files_done: 0,
        files_total: 1,
        current: Some("Installing the mod loader (this takes a minute)".to_string()),
    });
    // Preparing a launch installs the loader, exactly as Play would.
    let launch = launcher::build_launch_command(data_dir, &installation);
    match until_cancelled(launch, cancel).await {
        None => JobResult::Cancelled,
        Some(Ok(_)) => JobResult::Ok,
        Some(Err(err)) => {
            tracing::warn!(installation = name, error = %err, "wizard: loader install failed");
            JobResult::Failed(err.to_string())
        }
    }
}

/// Run `work` until it finishes; `None` when the user cancelled first.
async fn until_cancelled<T>(
    work: impl std::future::Future<Output = T>,
    cancel: &AtomicBool,
) -> Option<T> {
    tokio::pin!(work);
    loop {
        tokio::select! {
            result = &mut work => return Some(result),
            () = tokio::time::sleep(std::time::Duration::from_millis(200)) => {
                if cancel.load(Ordering::SeqCst) {
                    return None;
                }
            }
        }
    }
}

enum PendingOutcome {
    Ok,
    Cancelled,
    Failed(String),
}

/// Install the wizard's picked mods/packs into the fresh installation.
///
/// Runs after the client files: each file is downloaded (blocking HTTP)
/// and installed through `core::mod_install` (sha512-verified for
/// Modrinth), one progress event per file. The cancel token is checked
/// between files; any add failure fails the job (the installation is kept
/// and retryable — already-added files are simply upgraded on retry).
async fn add_pending_files(
    data_dir: &Path,
    name: &str,
    pending_mods: &[CatalogVersionFile],
    pending_packs: &[CatalogVersionFile],
    cancel: &Arc<AtomicBool>,
    tx: &mpsc::Sender<CreateEvent>,
) -> JobResult {
    let total = pending_mods.len() + pending_packs.len();
    let data_dir = data_dir.to_path_buf();
    let name = name.to_string();
    let files: Vec<(CatalogVersionFile, CatalogKind)> = pending_mods
        .iter()
        .map(|v| (v.clone(), CatalogKind::Mod))
        .chain(
            pending_packs
                .iter()
                .map(|v| (v.clone(), CatalogKind::ResourcePack)),
        )
        .collect();
    let tx = tx.clone();
    let cancel = Arc::clone(cancel);
    let job_name = name.clone();

    let outcome = tokio::task::spawn_blocking(move || {
        let mut downloader = match HttpModDownloader::new() {
            Ok(downloader) => downloader,
            Err(err) => {
                return PendingOutcome::Failed(format!(
                    "could not create the HTTP client: {err}"
                ))
            }
        };
        let mut done = 0usize;
        for (vf, kind) in &files {
            if cancel.load(Ordering::SeqCst) {
                return PendingOutcome::Cancelled;
            }
            let _ = tx.send(CreateEvent::Progress {
                files_done: done as u64,
                files_total: total as u64,
                current: Some(format!("Adding {} — {}", vf.project_name, vf.file_name)),
            });
            let result = match kind {
                CatalogKind::Mod => add_mod_with_downloader(
                    &data_dir,
                    &job_name,
                    vf.mod_entry(),
                    &vf.download_url,
                    vf.sha512,
                    &mut downloader,
                )
                .map(|_| ()),
                CatalogKind::ResourcePack => add_pack_with_downloader(
                    &data_dir,
                    &job_name,
                    vf.pack_entry(),
                    &vf.download_url,
                    vf.sha512,
                    &mut downloader,
                )
                .map(|_| ()),
            };
            match result {
                Ok(()) => done += 1,
                Err(err) => {
                    tracing::warn!(mod = %vf.project_name, error = %err, "wizard: could not add picked file");
                    return PendingOutcome::Failed(format!(
                        "could not add {}: {err}",
                        vf.project_name
                    ));
                }
            }
        }
        PendingOutcome::Ok
    })
    .await
    .unwrap_or(PendingOutcome::Failed(
        "the mod install task stopped unexpectedly".to_string(),
    ));

    match outcome {
        PendingOutcome::Ok => {
            tracing::info!(installation = %name, count = total, "wizard: picked mods/packs installed");
            JobResult::Ok
        }
        PendingOutcome::Cancelled => JobResult::Cancelled,
        PendingOutcome::Failed(msg) => JobResult::Failed(msg),
    }
}

/// Write the minimal default `server.properties` (shared with the server
/// provisioning code) into the installation's `server/` directory. Only
/// the options managed by mc-manager are listed; everything else falls
/// back to the vanilla defaults.
fn write_server_properties(installation_dir: &Path, port: u16) -> std::result::Result<(), String> {
    let server_dir = installation_dir.join(installation::SERVER_SUBDIR);
    std::fs::create_dir_all(&server_dir).map_err(|err| err.to_string())?;
    let text = mc_manager::core::server_files::default_server_properties(port);
    std::fs::write(
        server_dir.join(mc_manager::core::server_files::SERVER_PROPERTIES),
        text,
    )
    .map_err(|err| err.to_string())
}

// ---------------------------------------------------------------------------
// Create action + job spawner (mutates AppState)
// ---------------------------------------------------------------------------

/// Everything the Create button does.
///
/// The local part — registry creation, manifest port, `server.properties` —
/// runs synchronously so name validation and disk errors fail fast; the
/// slow part (downloading the client files, then the picked mods/packs)
/// runs in the background with live progress and a cancel button.
fn do_create(state: &mut AppState) -> Result<(), String> {
    let (name, version, pending_mods, pending_packs) = create_local(state)?;
    // Back the new installation up right away (fire-and-forget): with
    // backups enabled this guarantees it is "backed up at least once",
    // even if the mod downloads then fail.
    state.request_auto_backup(&name);
    spawn_install_job(state, name, version, pending_mods, pending_packs);
    Ok(())
}

/// The local (no network) part of Create: the registry entry, the port in
/// the manifest and the default `server.properties`.
///
/// Returns the final installation name (possibly collision-suffixed), the
/// version and the wizard's pending mod/pack lists (kept on the wizard so
/// a failed install can be retried with the same selection).
pub(super) fn create_local(
    state: &mut AppState,
) -> Result<
    (
        String,
        String,
        Vec<CatalogVersionFile>,
        Vec<CatalogVersionFile>,
    ),
    String,
> {
    let (name, version, loader, server_enabled, port) = {
        let w = state
            .wizard
            .as_ref()
            .ok_or_else(|| "the wizard is closed".to_string())?;
        let name = w.name.trim().to_string();
        let version = w.version.trim().to_string();
        if name.is_empty() {
            return Err("Give the installation a name.".to_string());
        }
        if version.is_empty() {
            return Err("Pick a Minecraft version (or type one).".to_string());
        }
        picks_ready(w.mod_browser.as_ref())?;
        picks_ready(w.pack_browser.as_ref())?;
        let port = if w.server_enabled {
            Some(parse_port(&w.server_port)?)
        } else {
            None
        };
        (name, version, w.loader(), w.server_enabled, port)
    };

    let data_dir = state.data_dir.clone();
    let mut inst = installation::create_installation(&data_dir, &name, &version, server_enabled)
        .map_err(|err| err.to_string())?;
    if let Some(loader) = loader {
        inst.loader = Some(loader.into());
        installation::save_installation(&data_dir, &mut inst).map_err(|err| err.to_string())?;
    }
    if let Some(port) = port {
        inst.server
            .properties
            .insert("server-port".to_string(), port.to_string());
        installation::save_installation(&data_dir, &mut inst).map_err(|err| err.to_string())?;
        write_server_properties(&inst.dir(&data_dir), port)?;
    }

    let (pending_mods, pending_packs) = {
        let w = state.wizard.as_ref().expect("wizard still open");
        (w.mod_files(), w.pack_files())
    };

    tracing::info!(
        name = %inst.name,
        version = %inst.mc_version,
        server = server_enabled,
        pending_mods = pending_mods.len(),
        pending_packs = pending_packs.len(),
        "wizard: installation created"
    );
    Ok((inst.name, version, pending_mods, pending_packs))
}

/// Spawn the background create job (client files, then the picked
/// mods/packs) and attach its progress to the wizard.
pub(crate) fn spawn_install_job(
    state: &mut AppState,
    name: String,
    version: String,
    pending_mods: Vec<CatalogVersionFile>,
    pending_packs: Vec<CatalogVersionFile>,
) {
    let data_dir = state.data_dir.clone();
    let runtime = state.runtime.clone();
    let Some(w) = state.wizard.as_mut() else {
        return;
    };
    let cancel = new_cancel_token();
    let (tx, rx) = mpsc::channel();

    let job_version = version.clone();
    let job_name = name.clone();
    let job_cancel = Arc::clone(&cancel);
    runtime.spawn(async move {
        let mut outcome = install_client_files(&data_dir, &job_version, &job_cancel, &tx).await;
        // Fetch the version's Java runtime now (shared by installations on
        // the same Java), so the first Play / server start is instant.
        if matches!(outcome, JobResult::Ok) {
            outcome = prefetch_java(&data_dir, &job_version, &job_cancel, &tx).await;
        }
        if matches!(outcome, JobResult::Ok) {
            outcome = install_loader(&data_dir, &job_name, &job_cancel, &tx).await;
        }
        // The client files are ready: install the picked mods/packs too
        // (same cancel token; the rollback on cancel removes them as well).
        if matches!(outcome, JobResult::Ok)
            && (!pending_mods.is_empty() || !pending_packs.is_empty())
        {
            outcome = add_pending_files(
                &data_dir,
                &job_name,
                &pending_mods,
                &pending_packs,
                &job_cancel,
                &tx,
            )
            .await;
        }
        let event = match outcome {
            JobResult::Ok => CreateEvent::Finished {
                ok: true,
                cancelled: false,
                error: None,
            },
            JobResult::Cancelled => CreateEvent::Finished {
                ok: false,
                cancelled: true,
                error: None,
            },
            JobResult::Failed(msg) => CreateEvent::Finished {
                ok: false,
                cancelled: false,
                error: Some(msg),
            },
        };
        let _ = tx.send(event);
    });

    w.creating = Some(Creating::new(name, version, cancel, false, rx));
}

// ---------------------------------------------------------------------------
// UI
// ---------------------------------------------------------------------------

/// Discrete actions the wizard UI can request from the app state.
/// (Kept out of the egui closures so `&mut AppState` and the borrowed
/// wizard state never alias.)
enum WizardAction {
    None,
    /// Close the wizard, keeping anything already created on disk.
    Close,
    /// Run the create action (Review step, or create retry).
    Create,
    /// Re-run only the background client install after a failure.
    RetryInstall,
    /// Ask the background install to stop at the next file boundary.
    CancelInstall,
}

/// Why the wizard closes by itself while draining background events.
enum CloseReason {
    /// The install succeeded — select the new installation in the list.
    Success(String),
    /// The user cancelled — roll the fresh installation back.
    Cancelled(String),
    /// The install failed — stay open on the progress view.
    Stay,
}

/// Draw the wizard (the Installations tab delegates here while it is open).
pub fn ui(state: &mut AppState, ui: &mut Ui) {
    // 1. Drain background events first — success/cancel close the wizard.
    let (close_reason, install_error) = {
        let Some(w) = state.wizard.as_mut() else {
            return;
        };
        w.poll_versions();
        let mut reason = None;
        let mut install_error = None;
        if let Some(creating) = w.creating.as_mut() {
            if let Some(outcome) = creating.poll() {
                reason = Some(match outcome {
                    JobOutcome::Ok => CloseReason::Success(creating.name.clone()),
                    JobOutcome::Cancelled => CloseReason::Cancelled(creating.name.clone()),
                    JobOutcome::Failed => {
                        install_error = creating.error.clone();
                        CloseReason::Stay
                    }
                });
            }
        }
        (reason, install_error)
    };
    // The version list fetch or the client-file install just failed: an
    // error toast (friendly message + full detail + Retry) complements
    // the inline error the wizard shows with its own Retry button.
    if let Some(err) = install_error {
        state.fail(
            "install client files",
            err,
            Some(crate::app::ToastRetry::InstallJob),
        );
    }
    {
        let version_failed = state
            .wizard
            .as_ref()
            .and_then(|w| match &w.versions_status {
                VersionsStatus::Failed(msg) if !w.versions_failed_toasted => Some(msg.clone()),
                _ => None,
            });
        if let Some(msg) = version_failed {
            state.fail(
                "fetch version list",
                msg,
                Some(crate::app::ToastRetry::VersionList),
            );
            if let Some(w) = state.wizard.as_mut() {
                w.versions_failed_toasted = true;
            }
        }
    }

    match close_reason {
        Some(CloseReason::Success(name)) => {
            state.refresh_installations();
            state.invalidate_outdated();
            // The install job added the picked mods/packs to the
            // manifest: follow with the (throttled) automatic backup —
            // it is a no-op when the creation backup ran less than ten
            // minutes ago.
            state.request_auto_backup(&name);
            // Select (and persist) the freshly created installation.
            state.set_selected_installation(Some(name));
            state.wizard = None;
            return;
        }
        Some(CloseReason::Cancelled(name)) => {
            // A cancelled create is rolled back: the installation is fresh,
            // so remove it entirely (shared client files are kept).
            if let Err(err) = installation::delete_installation(&state.data_dir, &name) {
                state.installation_error = Some(err.to_string());
                state.fail("delete installation", err, None);
            }
            state.refresh_installations();
            state.invalidate_outdated();
            state.wizard = None;
            return;
        }
        _ => {}
    }

    // 2. Draw the current view and collect the action + toasts.
    let (action, toasts) = {
        let in_progress = state
            .wizard
            .as_ref()
            .and_then(|w| w.creating.as_ref())
            .is_some();
        let importing = state.wizard.as_ref().is_some_and(|w| w.import.is_some());
        if in_progress {
            let creating = state.wizard.as_mut().unwrap().creating.as_mut().unwrap();
            (draw_progress_view(ui, creating), Vec::new())
        } else if importing {
            crate::ui::import::ui(state, ui);
            return;
        } else {
            draw_steps(ui, state)
        }
    };
    for request in toasts {
        state.apply_toast_requests(vec![request]);
    }

    // 3. Execute the action against the app state.
    match action {
        WizardAction::None => {}
        WizardAction::Close => {
            state.wizard = None;
        }
        WizardAction::Create => {
            if let Err(msg) = do_create(state) {
                if let Some(w) = state.wizard.as_mut() {
                    w.create_error = Some(msg.clone());
                }
                state.fail("create installation", msg, None);
            }
        }
        WizardAction::RetryInstall => {
            state.retry_wizard_install_job();
        }
        WizardAction::CancelInstall => {
            if let Some(w) = state.wizard.as_mut() {
                if let Some(creating) = w.creating.as_mut() {
                    creating.cancel_requested = true;
                    creating.cancel.store(true, Ordering::SeqCst);
                }
            }
        }
    }
}

/// Step header, body and footer. Returns the requested action plus the
/// toasts the step wants shown (per-file notices from the browser).
fn draw_steps(ui: &mut Ui, state: &mut AppState) -> (WizardAction, Vec<crate::app::ToastRequest>) {
    let w = state.wizard.as_mut().expect("wizard is open");
    let data_dir = state.data_dir.clone();
    let runtime = state.runtime.clone();
    let settings = &state.settings;
    let mut toasts: Vec<crate::app::ToastRequest> = Vec::new();

    // Header: title + step chips (click a past chip to jump back).
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(24.0, 24.0), egui::Sense::hover());
        theme::pixel_icon(&ui.painter_at(rect), rect, theme::PixelIcon::GrassBlock);
        ui.add_space(4.0);
        theme::shadow_title(ui, "NEW INSTALLATION", 20.0, theme::GOLD);
    });
    ui.add_space(8.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for s in Step::ALL {
            let current = s == w.step;
            let past = s.index() < w.step.index();
            let text = if past {
                format!("✔ {}", s.label())
            } else {
                format!("{}. {}", s.index() + 1, s.label())
            };
            let chip = if current {
                theme::BlockButton::new(text).accent().size(12.0).show(ui)
            } else if past {
                theme::BlockButton::new(text)
                    .base_color(theme::adjust_gamma(theme::GRASS, 0.45))
                    .size(12.0)
                    .show(ui)
                    .on_hover_text("Go back to this step")
            } else {
                theme::BlockButton::new(text)
                    .size(12.0)
                    .enabled(false)
                    .show(ui)
            };
            if chip.clicked() && past {
                w.step = s;
                w.validation_error = None;
                w.create_error = None;
            }
        }
    });
    ui.add_space(12.0);
    ui.label(
        RichText::new(step_title(w.step))
            .size(17.0)
            .color(egui::Color32::WHITE),
    );
    ui.add_space(8.0);

    // The buttons keep their place at the bottom; a tall step scrolls.
    let action = egui::TopBottomPanel::bottom("wizard_footer")
        .frame(egui::Frame::none())
        .show_separator_line(false)
        .show_inside(ui, |ui| draw_footer(ui, w))
        .inner;
    let scroll = egui::ScrollArea::vertical().auto_shrink(false);
    scroll.show(ui, |ui| match w.step {
        Step::Name => draw_name_step(ui, w),
        Step::Version => draw_version_step(ui, w, &data_dir, &runtime),
        Step::Mods => draw_catalog_step(
            ui,
            w,
            settings,
            &data_dir,
            &runtime,
            &mut toasts,
            CatalogKind::Mod,
        ),
        Step::Packs => draw_catalog_step(
            ui,
            w,
            settings,
            &data_dir,
            &runtime,
            &mut toasts,
            CatalogKind::ResourcePack,
        ),
        Step::Server => draw_server_step(ui, w),
        Step::Review => draw_review_step(ui, w),
    });
    (action, toasts)
}

/// The step's errors and Cancel, Back … Skip/Next/Create (or Retry/Close
/// after a create error).
fn draw_footer(ui: &mut Ui, w: &mut WizardState) -> WizardAction {
    ui.add_space(8.0);
    theme::separator(ui);
    ui.add_space(8.0);

    // Errors above the buttons.
    if let Some(err) = &w.validation_error {
        ui.label(RichText::new(err).color(ERROR_RED));
        ui.add_space(8.0);
    }
    if let Some(err) = &w.create_error {
        ui.label(RichText::new(err).color(ERROR_RED));
        ui.add_space(8.0);
    }

    let mut action = WizardAction::None;
    ui.horizontal(|ui| {
        let cancel = theme::BlockButton::new("Cancel").show(ui);
        let cancel_clicked = cancel.clicked();
        cancel.on_hover_text("Close the wizard without creating anything");
        if cancel_clicked {
            action = WizardAction::Close;
        }
        if w.step != Step::Name && theme::BlockButton::new("◀ Back").show(ui).clicked() {
            w.back();
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if w.create_error.is_some() {
                if theme::BlockButton::new("Close").show(ui).clicked() {
                    action = WizardAction::Close;
                }
                if theme::BlockButton::new("Retry").show(ui).clicked() {
                    action = WizardAction::Create;
                }
            } else if w.on_review() {
                let create = theme::GrassButton::new("CREATE").size(15.0).show(ui);
                if create.clicked() {
                    action = WizardAction::Create;
                }
            } else {
                let browser = w.step_browser();
                let resolving = browser.is_some_and(ModBrowser::is_resolving);
                let label = match browser {
                    _ if resolving => "Checking…",
                    Some(browser) if browser.picks().is_empty() => "Skip ▶",
                    _ => "Next ▶",
                };
                if theme::GrassButton::new(label)
                    .min_width(110.0)
                    .enabled(!resolving)
                    .show(ui)
                    .clicked()
                {
                    // The error is shown from `validation_error`.
                    let _ = w.next();
                    ui.ctx().request_repaint();
                }
            }
        });
    });
    action
}

fn draw_name_step(ui: &mut Ui, w: &mut WizardState) {
    ui.horizontal(|ui| {
        ui.label("Name");
        let edit = ui.add(
            egui::TextEdit::singleline(&mut w.name)
                .margin(crate::theme::INPUT_MARGIN)
                .desired_width(420.0)
                .font(egui::FontId::proportional(16.0))
                .hint_text(RichText::new("e.g. My Modded Survival").color(theme::TEXT_WEAK)),
        );
        // Ready to type straight away.
        if !edit.has_focus() && ui.memory(|m| m.focused().is_none()) {
            edit.request_focus();
        }
    });
    ui.add_space(8.0);
    ui.label(
        RichText::new("The name is used for the installation folder and may not contain / \\ or Windows reserved names.")
            .weak(),
    );
    ui.add_space(20.0);
    theme::BlockPanel::new()
        .title("ALREADY PLAY MINECRAFT?")
        .show(ui, |ui| {
            ui.label(
                "Import a .minecraft folder, a CurseForge / Prism / Modrinth / GDLauncher / \
                 ATLauncher instance or a server folder. The version, mod loader, mods, \
                 configs and worlds are detected for you.",
            );
            ui.add_space(6.0);
            if theme::BlockButton::new(crate::ui::import::OPEN_IMPORT_LABEL)
                .show(ui)
                .on_hover_text("Create this installation from a folder you already have")
                .clicked()
            {
                w.import = Some(crate::ui::import::ImportView::new());
            }
        });
}

fn draw_version_step(ui: &mut Ui, w: &mut WizardState, data_dir: &Path, runtime: &Handle) {
    // Fetch async on step entry.
    if w.versions_status == VersionsStatus::Idle {
        w.start_version_load(data_dir, runtime);
    }

    match w.versions_status.clone() {
        VersionsStatus::Idle | VersionsStatus::Loading => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading Minecraft versions from Mojang…");
            });
        }
        VersionsStatus::Failed(msg) => {
            ui.label(
                RichText::new(format!("Could not load the version list: {msg}")).color(ERROR_RED),
            );
            ui.add_space(8.0);
            let mut retry = false;
            ui.horizontal(|ui| {
                if theme::BlockButton::new("Retry").show(ui).clicked() {
                    retry = true;
                }
            });
            if retry {
                w.start_version_load(data_dir, runtime);
            }
        }
        VersionsStatus::Loaded => {
            let rows = w.version_rows.clone();
            theme::blocky_scroll(ui, egui::ScrollArea::vertical().max_height(360.0), |ui| {
                for row in &rows {
                    let selected = row.id == w.version.trim();
                    let java_text = match (row.java_required, row.java_available) {
                        (Some(req), Some(true)) => {
                            format!("Java {} · installed", java::managed_major(req))
                        }
                        (Some(req), Some(false)) => {
                            format!("Java {} · auto-download", java::managed_major(req))
                        }
                        _ => "Java …".to_string(),
                    };
                    let row_btn = if selected {
                        theme::BlockButton::new(format!("{}    [{}]", row.id, java_text))
                            .accent()
                            .size(13.0)
                            .fill_width()
                            .show(ui)
                    } else {
                        theme::BlockButton::new(format!("{}    [{}]", row.id, java_text))
                            .size(13.0)
                            .fill_width()
                            .show(ui)
                    };
                    if row_btn.clicked() {
                        w.version = row.id.clone();
                        w.validation_error = None;
                    }
                    ui.add_space(4.0);
                }
            });
        }
    }

    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.label("Version:");
        ui.add(
            egui::TextEdit::singleline(&mut w.version)
                .margin(crate::theme::INPUT_MARGIN)
                .desired_width(220.0)
                .hint_text(
                    RichText::new("version id, e.g. 1.21.11").color(crate::theme::TEXT_WEAK),
                ),
        );
    });
    ui.add_space(4.0);
    ui.label(
        RichText::new("The newest release is preselected; you can also type any version id. Missing Java is auto-downloaded (Settings › Java), and the mod loader is picked for the mods you choose next.")
            .weak(),
    );
}

/// The Mods / Resource Packs step: the shared mod browser in wizard mode.
///
/// Its list is installed by the create job, after the client files.
fn draw_catalog_step(
    ui: &mut Ui,
    w: &mut WizardState,
    settings: &Settings,
    data_dir: &Path,
    runtime: &Handle,
    toasts: &mut Vec<crate::app::ToastRequest>,
    kind: CatalogKind,
) {
    let version = w.version.trim().to_string();
    let browser_slot = match kind {
        CatalogKind::Mod => &mut w.mod_browser,
        CatalogKind::ResourcePack => &mut w.pack_browser,
    };
    // (Re)create the browser on step entry; keep its search state when the
    // user comes back, but follow the (possibly changed) version choice.
    if browser_slot.is_none() {
        *browser_slot = Some(ModBrowser::new(
            BrowserMode::Wizard,
            kind,
            non_empty_version(&version),
            settings,
        ));
    }
    let frame = {
        let browser = browser_slot.as_mut().expect("browser created above");
        browser.set_game_version(non_empty_version(&version));
        browser.sync_settings(settings, runtime);
        browser.draw(ui, data_dir, runtime)
    };
    toasts.extend(frame.toasts);
    // What is wrong with the list changes with it.
    if w.validation_error.is_some() && picks_ready(w.step_browser()).is_ok() {
        w.validation_error = None;
    }
    if let BrowserAction::SwitchVersion(version) = frame.action {
        let old = w.version.trim().to_string();
        w.switch_version(&version, runtime);
        toasts.push(crate::app::ToastRequest::new(
            crate::theme::ToastKind::Success,
            format!("Switched from Minecraft {old} to {version}"),
        ));
    }
}

fn non_empty_version(version: &str) -> Option<String> {
    (!version.is_empty()).then(|| version.to_string())
}

fn draw_server_step(ui: &mut Ui, w: &mut WizardState) {
    let changed =
        theme::BlockCheckbox::new(&mut w.server_enabled, "Also set up a dedicated server").show(ui);
    if changed.changed() {
        w.validation_error = None;
    }
    if w.server_enabled {
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label("Server port:");
            ui.add(
                egui::TextEdit::singleline(&mut w.server_port)
                    .margin(crate::theme::INPUT_MARGIN)
                    .desired_width(100.0)
                    .hint_text(RichText::new("25565").color(crate::theme::TEXT_WEAK)),
            );
        });
        ui.add_space(8.0);
        ui.label(
            RichText::new(
                "Creates a server/ folder with a default server.properties in the installation.",
            )
            .weak(),
        );
    } else {
        ui.add_space(8.0);
        ui.label(RichText::new("You can also set up a server later from the installation.").weak());
    }
}

fn draw_review_step(ui: &mut Ui, w: &mut WizardState) {
    theme::BlockPanel::new().show(ui, |ui| {
        let version = w.version.trim().to_string();
        let row = w.version_rows.iter().find(|r| r.id == version);
        let version_text = match row.and_then(|r| r.java_required) {
            Some(req) => match row.and_then(|r| r.java_available) {
                Some(true) => format!(
                    "{version} — Java {} (already installed)",
                    java::managed_major(req)
                ),
                _ => format!(
                    "{version} — Java {} (downloaded automatically, shared between installations)",
                    java::managed_major(req)
                ),
            },
            None => version,
        };
        review_row(ui, "Name", w.name.trim());
        review_row(ui, "Minecraft version", &version_text);
        review_row(
            ui,
            "Mod loader",
            &match w.loader() {
                Some(loader) => format!("{} — runs the mods you picked", loader.label()),
                None => "none — added when you add mods".to_string(),
            },
        );
        review_row(ui, "Mods", &pending_summary(&w.mod_files(), "mod"));
        review_row(
            ui,
            "Resource packs",
            &pending_summary(&w.pack_files(), "pack"),
        );
        if w.server_enabled {
            review_row(
                ui,
                "Dedicated server",
                &format!("on — port {}", w.server_port.trim()),
            );
        } else {
            review_row(ui, "Dedicated server", "off");
        }
    });
    ui.add_space(8.0);
    ui.label(
        RichText::new("Click Create to set everything up. Client files are shared between installations, so only missing files are downloaded.")
            .weak(),
    );
}

fn review_row(ui: &mut Ui, label: &str, value: &str) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(label).strong());
        ui.add_space(8.0);
        ui.label(value);
    });
}

/// "none" or "2 selected — Sodium 0.9.2, Lithium 0.11" for the review step.
fn pending_summary(versions: &[CatalogVersionFile], word: &str) -> String {
    if versions.is_empty() {
        format!("none (you can add {word}s later from the installation)")
    } else {
        let names: Vec<String> = versions
            .iter()
            .map(|v| format!("{} {}", v.project_name, v.version_number))
            .collect();
        format!("{} selected — {}", versions.len(), names.join(", "))
    }
}

/// The progress view shown while the create job runs (and after a failure).
fn draw_progress_view(ui: &mut Ui, creating: &Creating) -> WizardAction {
    ui.label(
        RichText::new(format!("Setting up “{}”", creating.name))
            .font(theme::title_bold_font(20.0))
            .color(theme::GOLD),
    );
    ui.label(if creating.imported {
        format!(
            "Minecraft {} — copying your files, then installing client files",
            creating.version
        )
    } else {
        format!("Minecraft {} — installing client files", creating.version)
    });
    ui.add_space(16.0);

    ui.add(theme::BlockProgressBar::new(creating.percent()).width(480.0));
    ui.add_space(8.0);

    if let Some(err) = &creating.error {
        // Failed: report + retry/close (the installation is kept).
        ui.label(RichText::new(format!("Failed: {err}")).color(ERROR_RED));
        ui.add_space(8.0);
        let mut action = WizardAction::None;
        ui.horizontal(|ui| {
            if theme::BlockButton::new("Close (keep installation)")
                .show(ui)
                .clicked()
            {
                action = WizardAction::Close;
            }
            if theme::BlockButton::new("Retry").show(ui).clicked() {
                action = WizardAction::RetryInstall;
            }
        });
        return action;
    }

    if let Some(java) = &creating.java {
        let text = if java.extracting {
            format!("Unpacking Java {}…", java.major)
        } else {
            format!(
                "Downloading Java {} ({}) — shared by every installation that uses Java {}",
                java.major,
                crate::ui::installations::format_download(java.downloaded, java.total),
                java.major
            )
        };
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(text);
        });
    } else if let Some(current) = &creating.current {
        ui.label(format!(
            "{}/{} · {}",
            creating.files_done,
            creating.files_total,
            truncate_display(current, 72)
        ));
    } else if creating.files_total > 0 {
        ui.label("All client files ready.");
    } else {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label("Preparing…");
        });
    }
    ui.add_space(16.0);

    let mut action = WizardAction::None;
    ui.horizontal(|ui| {
        let label = if creating.cancel_requested {
            "Cancelling…"
        } else {
            "Cancel"
        };
        let cancel = theme::BlockButton::new(label)
            .danger()
            .enabled(!creating.cancel_requested)
            .show(ui);
        if cancel.clicked() {
            action = WizardAction::CancelInstall;
        }
        ui.label(
            RichText::new("Cancelling removes the new installation (shared files are kept).")
                .weak(),
        );
    });
    action
}

/// Shorten a long file path for the progress line.
pub(crate) fn truncate_display(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars {
        return s.to_string();
    }
    let mut out: String = chars[..max_chars.saturating_sub(1)].iter().collect();
    out.push('…');
    out
}

// ---------------------------------------------------------------------------
// Tests (state machine only — no egui, no network)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn until_cancelled_returns_the_result_or_stops() {
        let cancel = AtomicBool::new(false);
        assert_eq!(until_cancelled(async { 7 }, &cancel).await, Some(7));
        cancel.store(true, Ordering::SeqCst);
        let never = std::future::pending::<()>();
        assert_eq!(until_cancelled(never, &cancel).await, None);
    }

    #[test]
    fn step_ordering_and_bounds() {
        assert_eq!(Step::ALL.len(), 6);
        for index in 0..Step::ALL.len() {
            let step = Step::from_index(index).unwrap();
            assert_eq!(step.index(), index);
            assert_eq!(Step::from_index(index + 1), step.next());
        }
        assert_eq!(Step::from_index(Step::ALL.len()), None);
        assert_eq!(Step::from_index(99), None);

        assert_eq!(Step::Name.back(), None);
        assert_eq!(Step::Version.back(), Some(Step::Name));
        assert_eq!(Step::Mods.back(), Some(Step::Version));
        assert_eq!(Step::Packs.back(), Some(Step::Mods));
        assert_eq!(Step::Server.back(), Some(Step::Packs));
        assert_eq!(Step::Review.back(), Some(Step::Server));
        assert_eq!(Step::Review.next(), None);
    }

    #[test]
    fn new_wizard_defaults() {
        let w = WizardState::new();
        assert_eq!(w.step, Step::Name);
        assert_eq!(w.name, "My Minecraft");
        assert!(w.version.is_empty());
        assert!(w.version_rows.is_empty());
        assert_eq!(w.versions_status, VersionsStatus::Idle);
        assert!(!w.server_enabled);
        assert_eq!(w.server_port, "25565");
        assert!(w.creating.is_none());
        assert!(w.validation_error.is_none());
        assert!(w.create_error.is_none());
        assert!(!w.on_review());
        assert!(w.mod_browser.is_none());
        assert!(w.pack_browser.is_none());
        assert!(w.mod_files().is_empty());
        assert!(w.pack_files().is_empty());
    }

    #[test]
    fn name_step_requires_a_valid_name() {
        let mut w = WizardState::new();
        w.name.clear();
        let err = w.next().unwrap_err();
        assert!(err.to_lowercase().contains("name"), "{err}");
        assert_eq!(w.step, Step::Name, "stays on the step");
        assert!(w.validation_error.is_some());

        // Windows-reserved names are rejected by the registry validation.
        w.name = "CON".to_string();
        assert!(w.next().is_err());
        assert_eq!(w.step, Step::Name);

        w.name = "My Server".to_string();
        assert!(w.next().is_ok());
        assert_eq!(w.step, Step::Version);
        assert!(w.validation_error.is_none());
    }

    #[test]
    fn version_step_requires_a_version() {
        let mut w = WizardState::new();
        w.next().unwrap(); // Name -> Version
        assert!(w.next().is_err(), "no version chosen yet");
        assert_eq!(w.step, Step::Version);
        w.version = "1.21.11".to_string();
        assert!(w.next().is_ok());
        assert_eq!(w.step, Step::Mods);
    }

    #[test]
    fn mods_and_packs_are_skippable() {
        let mut w = WizardState::new();
        w.step = Step::Mods;
        assert!(w.next().is_ok());
        assert_eq!(w.step, Step::Packs);
        assert!(w.next().is_ok());
        assert_eq!(w.step, Step::Server);
    }

    #[test]
    fn server_step_validates_port_only_when_enabled() {
        let mut w = WizardState::new();
        w.step = Step::Server;
        // Disabled: the port field is ignored, even when empty/bad.
        w.server_port.clear();
        assert!(w.next().is_ok());
        assert_eq!(w.step, Step::Review);

        w.step = Step::Server;
        w.server_enabled = true;
        for bad in ["", "0", "70000", "abc", "-1"] {
            w.server_port = bad.to_string();
            assert!(w.next().is_err(), "port '{bad}' should be rejected");
            assert_eq!(w.step, Step::Server, "stays on the step");
        }
        w.server_port = "25565".to_string();
        assert!(w.next().is_ok());
        assert_eq!(w.step, Step::Review);
    }

    #[test]
    fn back_navigates_and_clears_errors() {
        let mut w = WizardState::new();
        w.name.clear();
        assert!(w.next().is_err());
        w.back(); // no-op on the first step
        assert_eq!(w.step, Step::Name);

        w.name = "x".to_string();
        w.next().unwrap();
        assert!(w.next().is_err()); // Version, no version yet
        w.back();
        assert_eq!(w.step, Step::Name);
        assert!(w.validation_error.is_none());

        // A create error is also cleared on back.
        w.create_error = Some("boom".to_string());
        w.next().unwrap();
        w.back();
        assert!(w.create_error.is_none());
    }

    #[test]
    fn review_is_the_last_step() {
        let mut w = WizardState::new();
        w.step = Step::Review;
        assert!(w.on_review());
        assert!(w.next().is_err(), "no step after review");
        w.back();
        assert_eq!(w.step, Step::Server);
    }

    #[test]
    fn parse_port_boundaries() {
        assert_eq!(parse_port("25565").unwrap(), 25565);
        assert_eq!(parse_port(" 1 ").unwrap(), 1);
        assert_eq!(parse_port("65535").unwrap(), 65535);
        assert!(parse_port("0").is_err());
        assert!(parse_port("65536").is_err());
        assert!(parse_port("").is_err());
        assert!(parse_port("x").is_err());
    }

    #[test]
    fn versions_events_fill_rows_and_default_selection() {
        let rows = vec![
            VersionRow {
                id: "26.3".to_string(),
                kind: "release".to_string(),
                java_required: None,
                java_available: None,
            },
            VersionRow {
                id: "1.21.11".to_string(),
                kind: "release".to_string(),
                java_required: None,
                java_available: None,
            },
        ];
        let mut w = WizardState::new();
        w.apply_versions_event(VersionsEvent::Loaded {
            default_id: "26.3".to_string(),
            rows,
        });
        assert_eq!(w.versions_status, VersionsStatus::Loaded);
        assert_eq!(w.version, "26.3", "latest release preselected");
        assert_eq!(w.version_rows.len(), 2);

        w.apply_versions_event(VersionsEvent::Resolved {
            index: 1,
            java_required: 21,
            java_available: true,
        });
        assert_eq!(w.version_rows[1].java_required, Some(21));
        assert_eq!(w.version_rows[1].java_available, Some(true));
        // Out-of-range rows are ignored quietly.
        w.apply_versions_event(VersionsEvent::Resolved {
            index: 99,
            java_required: 8,
            java_available: true,
        });

        // A user-typed version is not clobbered by a late Loaded event.
        let mut w2 = WizardState::new();
        w2.version = "1.12.2".to_string();
        w2.apply_versions_event(VersionsEvent::Loaded {
            default_id: "26.3".to_string(),
            rows: Vec::new(),
        });
        assert_eq!(w2.version, "1.12.2");

        // Failure sets the status and drops the channel.
        w2.apply_versions_event(VersionsEvent::Failed("no network".to_string()));
        assert_eq!(
            w2.versions_status,
            VersionsStatus::Failed("no network".to_string())
        );
    }

    #[test]
    fn catalog_steps_default_to_empty_pending_lists_and_no_browser() {
        let w = WizardState::new();
        assert!(w.mod_browser.is_none());
        assert!(w.pack_browser.is_none());
        assert!(w.mod_files().is_empty());
        assert!(w.pack_files().is_empty());
    }

    fn test_creating(rx: mpsc::Receiver<CreateEvent>) -> Creating {
        Creating::new(
            "Test".to_string(),
            "1.21.11".to_string(),
            new_cancel_token(),
            false,
            rx,
        )
    }

    #[test]
    fn creating_poll_tracks_progress_and_outcomes() {
        let (tx, rx) = mpsc::channel::<CreateEvent>();
        let mut c = test_creating(rx);
        assert_eq!(c.percent(), 0.0, "no total yet");
        assert!(c.poll().is_none(), "nothing happened yet");

        tx.send(CreateEvent::Progress {
            files_done: 1,
            files_total: 4,
            current: Some("minecraft-1.21.11-client.jar".to_string()),
        })
        .unwrap();
        assert!(c.poll().is_none());
        assert_eq!(c.percent(), 0.25);
        assert_eq!(c.files_done, 1);
        assert_eq!(c.files_total, 4);

        tx.send(CreateEvent::Finished {
            ok: true,
            cancelled: false,
            error: None,
        })
        .unwrap();
        assert_eq!(c.poll(), Some(JobOutcome::Ok));
        assert!(c.error.is_none());
    }

    #[test]
    fn creating_poll_reports_cancellation_and_failure() {
        let (tx, rx) = mpsc::channel::<CreateEvent>();
        let mut c = test_creating(rx);
        tx.send(CreateEvent::Finished {
            ok: false,
            cancelled: true,
            error: None,
        })
        .unwrap();
        assert_eq!(c.poll(), Some(JobOutcome::Cancelled));
        assert!(c.error.is_none(), "cancellation is not an error");

        let (tx, rx) = mpsc::channel::<CreateEvent>();
        let mut c = test_creating(rx);
        tx.send(CreateEvent::Finished {
            ok: false,
            cancelled: false,
            error: Some("download failed".to_string()),
        })
        .unwrap();
        assert_eq!(c.poll(), Some(JobOutcome::Failed));
        assert_eq!(c.error.as_deref(), Some("download failed"));
    }

    #[test]
    fn creating_poll_survives_dropped_sender() {
        let (tx, rx) = mpsc::channel::<CreateEvent>();
        drop(tx); // task died without reporting
        let mut c = test_creating(rx);
        assert_eq!(c.poll(), Some(JobOutcome::Failed));
        assert!(c.error.is_some());
    }

    #[test]
    fn truncate_display_keeps_short_strings_intact() {
        assert_eq!(truncate_display("short", 10), "short");
        let long = "a".repeat(100);
        let t = truncate_display(&long, 10);
        assert_eq!(t.chars().count(), 10);
        assert!(t.ends_with('…'));
    }

    /// The local create (no network, no GUI): invalid input fails fast;
    /// a valid create writes the registry entry and (with a server) a
    /// default server.properties; same-name creates get a suffix.
    #[test]
    fn create_local_writes_registry_and_server_properties() {
        use crate::app::AppState;

        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("mc-manager-wizard-test-{n}-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("installations")).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut state = AppState::from_data_dir(dir.clone(), runtime.handle().clone());

        // No wizard open: fails without side effects.
        assert!(do_create(&mut state).is_err());
        assert!(state.wizard.is_none());

        // Empty name: fails fast, nothing on disk.
        state.wizard = Some(WizardState::new());
        state.wizard.as_mut().unwrap().name.clear();
        let err = create_local(&mut state).unwrap_err();
        assert!(err.to_lowercase().contains("name"), "{err}");
        assert!(state.wizard.as_ref().unwrap().creating.is_none());
        assert!(dir
            .join("installations")
            .read_dir()
            .unwrap()
            .next()
            .is_none());

        // Valid create WITH a server: registry + server.properties + port in the manifest.
        let w = state.wizard.as_mut().unwrap();
        w.name = "Wizard Test".to_string();
        w.version = "1.21.11".to_string();
        w.server_enabled = true;
        w.server_port = "25565".to_string();
        let (name, version, pending_mods, pending_packs) = create_local(&mut state).unwrap();
        assert_eq!(name, "Wizard Test");
        assert_eq!(version, "1.21.11");
        assert!(pending_mods.is_empty());
        assert!(pending_packs.is_empty());

        let inst_dir = dir.join("installations").join("Wizard Test");
        assert!(inst_dir.join("mc-manager.json").exists());
        assert!(inst_dir.join("mods").is_dir());
        assert!(inst_dir.join("resourcepacks").is_dir());
        assert!(inst_dir.join("config").is_dir());
        assert!(inst_dir.join("logs").is_dir());
        let props =
            std::fs::read_to_string(inst_dir.join("server").join("server.properties")).unwrap();
        assert!(props.contains("server-port=25565"), "{props}");
        assert!(props.contains("level-name=world"), "{props}");
        assert!(props.contains("max-players=10"), "{props}");
        assert!(props.contains("motd=Minecraft Manager Server"), "{props}");
        let manifest = std::fs::read_to_string(inst_dir.join("mc-manager.json")).unwrap();
        let value: serde_json::Value = serde_json::from_str(&manifest).unwrap();
        assert_eq!(value["server"]["enabled"], true);
        assert_eq!(value["server"]["properties"]["server-port"], "25565");

        // Without a server: no server/ dir, no server.properties.
        state.wizard = Some(WizardState::new());
        let w = state.wizard.as_mut().unwrap();
        w.name = "No Server".to_string();
        w.version = "1.21.11".to_string();
        create_local(&mut state).unwrap();
        let plain = dir.join("installations").join("No Server");
        assert!(!plain.join("server").exists());

        // A second create with the same name gets a collision suffix.
        state.wizard = Some(WizardState::new());
        let w = state.wizard.as_mut().unwrap();
        w.name = "Wizard Test".to_string();
        w.version = "1.21.11".to_string();
        let (name, _, _, _) = create_local(&mut state).unwrap();
        assert_eq!(name, "Wizard Test-2", "collision suffix");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Full wizard pipeline against the REAL data dir (network + cached
    /// Mojang manifest required): the version list loads and resolves Java
    /// requirements, the create flow writes the registry entry and the
    /// background job installs/verifies the client files end-to-end.
    ///
    /// Run explicitly: `cargo test --release -- --ignored wizard_full_pipeline`
    #[tokio::test]
    #[ignore]
    async fn wizard_full_pipeline_real_data_dir() {
        use crate::app::AppState;

        let Some(data_dir) = dirs::data_local_dir().map(|p| p.join("MCManager")) else {
            panic!("no local data directory");
        };
        assert!(
            data_dir
                .join("mojang-cache")
                .join("version_manifest_v2.json")
                .exists(),
            "need a real data dir with a cached Mojang manifest"
        );

        // Use the #[tokio::test] runtime for spawned jobs (no second runtime
        // — dropping one from an async context is not allowed).
        let handle = tokio::runtime::Handle::current();
        let mut state = AppState::from_data_dir(data_dir.clone(), handle.clone());
        state.wizard = Some(WizardState::new());

        // 1. Version step: start the load, poll until the list arrived and
        //    at least one row has its Java info resolved.
        state
            .wizard
            .as_mut()
            .unwrap()
            .start_version_load(&data_dir, &handle);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        loop {
            let (loaded, resolved_any, status) = {
                let w = state.wizard.as_mut().unwrap();
                w.poll_versions();
                (
                    w.versions_status == VersionsStatus::Loaded,
                    w.version_rows.iter().any(|r| r.java_required.is_some()),
                    w.versions_status.clone(),
                )
            };
            if matches!(status, VersionsStatus::Failed(_)) {
                panic!("version load failed: {status:?}");
            }
            if loaded && resolved_any {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for the version list"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let preselected = state.wizard.as_ref().unwrap().version.clone();
        assert!(
            !preselected.is_empty(),
            "newest release must be preselected"
        );

        // 2. Create (no server) and wait for the background job with live
        //    progress. 1.21.11 is already fully installed in the shared
        //    store, so this mainly verifies the pipeline (idempotent).
        {
            let w = state.wizard.as_mut().unwrap();
            w.name = "Wizard E2E".to_string();
            w.version = "1.21.11".to_string();
        }
        let create_result = do_create(&mut state);
        assert!(create_result.is_ok(), "create failed: {create_result:?}");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
        let mut saw_progress = false;
        while std::time::Instant::now() < deadline {
            let finished = {
                let w = state.wizard.as_mut().unwrap();
                let Some(c) = w.creating.as_mut() else {
                    panic!("no create job running");
                };
                let finished = c.poll().map(|outcome| (outcome, c.error.clone()));
                // Checked after the drain: a fast (idempotent) job may
                // deliver every event, Finished included, in one poll.
                if c.files_total > 0 {
                    saw_progress = true;
                }
                finished
            };
            if let Some((outcome, error)) = finished {
                assert!(
                    matches!(outcome, JobOutcome::Ok),
                    "job not ok: {outcome:?} {error:?}"
                );
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(saw_progress, "no progress events were observed");

        // 3. On-disk results: registry entry + shared client files.
        let inst_dir = data_dir.join("installations").join("Wizard E2E");
        assert!(inst_dir.join("mc-manager.json").exists());
        assert!(inst_dir.join("mods").is_dir());
        assert!(inst_dir.join("resourcepacks").is_dir());
        assert!(!inst_dir.join("server").exists(), "no server was requested");
        let jar = data_dir
            .join("libraries")
            .join("net/minecraft/minecraft/1.21.11")
            .join("minecraft-1.21.11-client.jar");
        assert!(jar.exists(), "client jar missing: {}", jar.display());

        // 4. Cleanup the test installation (shared files stay).
        installation::delete_installation(&data_dir, "Wizard E2E").unwrap();
    }
}
