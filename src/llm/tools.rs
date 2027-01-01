//! LLM action registry and dispatcher: every operation the chat tab's LLM
//! can perform, as typed [`AppAction`]s with OpenAI-style JSON schemas,
//! plus [`execute`], the dispatcher that runs them through the same core
//! services the UI uses (the installations registry, the unified mod
//! catalog, `core::mod_install`, the launcher, the server manager, the
//! backup service and the settings store).
//!
//! # Design
//!
//! - [`AppAction`] is serde-(de)serializable (adjacently tagged:
//!   `{"name": ..., "args": {...}}`). The LLM's `tool_call` (name + JSON
//!   argument string) is parsed with [`AppAction::from_tool_call`], and
//!   every variant describes itself as a tool schema
//!   ([`AppAction::to_tool_schema`], gathered by [`all_tools`]) — the same
//!   enum drives both directions.
//! - [`execute`] is `async` (the catalog, the server manager and the
//!   launcher are async services) and returns an [`ActionResult`] whose
//!   `summary` is a concise, human- and LLM-readable sentence.
//! - Fast operations (list/select/remove/settings/backup) complete inside
//!   `execute`. File downloads run on the blocking pool (`spawn_blocking`)
//!   and *also* complete before the action returns — the LLM expects the
//!   outcome (e.g. "Created installation 'Test' (1.21.4) with 2 mods:
//!   Sodium 0.5.9, Lithium 0.12.2"). Long-running *processes* (Play,
//!   StartServer, server-file provisioning) are spawned in the background:
//!   `execute` returns "started" immediately and their output streams over
//!   the channels held in [`ActionState`] (`client_rx`, `server_start_rx`,
//!   `server_provision_rx`, ...), which the chat wiring attaches to the UI.
//!
//! # Testing
//!
//! [`ActionState`] takes its file fetcher ([`FileFetcher`], production:
//! [`HttpFileFetcher`]) and its catalog ([`Catalog`] with injectable
//! sources) as fields, so the dispatcher is unit-testable end-to-end with
//! a temp data dir, a fake catalog and a fake fetcher — zero network.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;

use crate::core::backup;
use crate::core::disk_space;
use crate::core::import;
use crate::core::java;
use crate::core::launcher::{self, ClientEvent};
use crate::core::loader::{self, Loader, Loaders};
use crate::core::mod_install::{
    self, find_required_mods, installed_copy, missing_required_note, AddModResult, AddPackResult,
    LatestVersionSource, ModInstallError, RealLatestVersionSource, UpdateStatus,
};
use crate::core::mod_update::{self, ModUpdate};
use crate::core::mojang::MojangClient;
use crate::core::repair::{self, Problem};
use crate::core::restore_point::{self, RestorePoint};
use crate::core::server_files::{self, ServerStatus};
use crate::core::server_process::{ServerEvent, ServerManager};
use crate::core::short_lived;
use crate::llm::client::Tool;
use crate::model::installation::{self, Installation, ModEntry, PackEntry};
use crate::model::settings::Settings;
use crate::mods::catalog::{
    loader_label, normalized_title, pick_version, release_version_key, Catalog, CatalogHit,
    CatalogKind, CatalogVersionFile,
};
use crate::mods::compat::{self, Fit, Pick};

// ---------------------------------------------------------------------------
// File fetching (injectable; production = HTTP)
// ---------------------------------------------------------------------------

/// Fetches a file from `url` into `dest` (the destination's parent
/// directory is created). The dispatcher downloads every mod/pack file
/// through a fetcher; `core::mod_install` verifies the sha512 digest
/// afterwards. Production uses [`HttpFileFetcher`]; tests use fakes.
pub trait FileFetcher: Send + Sync {
    /// Fetch `url` and write its contents to `dest`.
    fn fetch(&self, url: &str, dest: &Path) -> Result<(), String>;
}

/// The production [`FileFetcher`] fetcher: a blocking HTTP(S) client.
#[derive(Clone)]
pub struct HttpFileFetcher {
    client: reqwest::blocking::Client,
}

impl HttpFileFetcher {
    /// Build the fetcher (mirrors `core::mod_install::HttpModDownloader`).
    ///
    /// Must not be called from an async context: the reqwest blocking
    /// client spins up its own runtime while building, which panics inside
    /// a tokio worker. The production fetcher therefore builds lazily on
    /// first use ([`LazyHttpFileFetcher`]), where every fetch runs on the
    /// blocking pool.
    pub fn new() -> Self {
        let client = reqwest::blocking::Client::builder()
            .build()
            .expect("reqwest client builder should succeed with default configuration");
        Self { client }
    }
}

impl Default for HttpFileFetcher {
    fn default() -> Self {
        Self::new()
    }
}

/// A production fetcher that builds its HTTP client on first use.
struct LazyHttpFileFetcher {
    client: std::sync::OnceLock<HttpFileFetcher>,
}

impl LazyHttpFileFetcher {
    fn new() -> Self {
        Self {
            client: std::sync::OnceLock::new(),
        }
    }
}

impl FileFetcher for LazyHttpFileFetcher {
    fn fetch(&self, url: &str, dest: &Path) -> Result<(), String> {
        self.client
            .get_or_init(HttpFileFetcher::new)
            .fetch(url, dest)
    }
}

impl FileFetcher for HttpFileFetcher {
    fn fetch(&self, url: &str, dest: &Path) -> Result<(), String> {
        tracing::debug!(url, path = %dest.display(), "GET {url}");
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let response = match self.client.get(url).send() {
            Ok(response) => {
                tracing::debug!(url, status = %response.status(), "file fetch response");
                response
            }
            Err(e) => {
                tracing::error!(url, error = %e, "file fetch failed");
                return Err(e.to_string());
            }
        };
        if !response.status().is_success() {
            tracing::error!(url, status = %response.status(), "file fetch returned an error status");
            return Err(format!("HTTP status {}", response.status()));
        }
        disk_space::ensure_file(dest, response.content_length()).map_err(|e| e.to_string())?;
        let bytes = response.bytes().map_err(|e| e.to_string())?;
        std::fs::write(dest, bytes).map_err(|e| e.to_string())
    }
}

// ---------------------------------------------------------------------------
// Action state
// ---------------------------------------------------------------------------

/// Result of the in-flight StartServer task: (installation, console
/// receiver) or (installation name, error message). Mutex-wrapped (the
/// UI/chat adoption hands it across threads) so [`ActionState`] stays
/// `Sync` for the async dispatcher.
pub type ServerStartResultRx = std::sync::Mutex<
    std::sync::mpsc::Receiver<
        Result<(String, tokio::sync::broadcast::Receiver<ServerEvent>), (String, String)>,
    >,
>;

/// Everything an action needs: the data directory, the settings, the
/// selected installation, the catalog, the file fetcher and the shared
/// server manager. Built once for the chat tab; [`execute`] only mutates
/// the in-memory state and the result channels (see the field docs).
pub struct ActionState {
    /// Root data directory (`data/`).
    pub data_dir: PathBuf,
    /// Application settings (kept in sync with `settings.json` —
    /// `set_setting` updates and persists it).
    pub settings: Settings,
    /// Currently selected installation; the installation-less actions
    /// (Play, StartServer, BackupInstallation, ...) default to it.
    pub selected_installation: Option<String>,
    /// The unified mod catalog (sources built from the settings).
    pub catalog: Catalog,
    /// Where mod/pack files are downloaded from.
    pub fetcher: Arc<dyn FileFetcher>,
    /// Source of "newest compatible version" reports for `update_mod`
    /// (production: [`RealLatestVersionSource`] from the settings).
    pub latest_version_source: Arc<dyn LatestVersionSource>,
    /// The app's single dedicated-server manager.
    pub server_manager: Arc<tokio::sync::Mutex<ServerManager>>,
    /// The shared tokio runtime (background tasks: Play, server start,
    /// server-file provisioning).
    pub runtime: tokio::runtime::Handle,
    /// The background Play launch in flight, by installation name
    /// (cleared by the chat wiring once the launch exits).
    pub play_active: Option<String>,
    /// Events of the background Play launch (attach to the UI for output).
    pub client_rx: Option<tokio::sync::mpsc::UnboundedReceiver<ClientEvent>>,
    /// Result of the in-flight StartServer task (see [`ServerStartResultRx`]).
    pub server_start_rx: Option<ServerStartResultRx>,
    /// Console receiver of the last successfully started server session
    /// (attach to the UI's console pane).
    pub server_rx: Option<tokio::sync::broadcast::Receiver<ServerEvent>>,
    /// The installation whose server files are being provisioned.
    pub server_provisioning: Option<String>,
    /// Result of the in-flight server-file provisioning task.
    pub server_provision_rx:
        Option<std::sync::Mutex<std::sync::mpsc::Receiver<Result<(), String>>>>,
    /// Reports the fire-and-forget automatic backup tasks back to the UI
    /// (the app's toast channel; `None` in tests / standalone use).
    pub backup_events: Option<std::sync::mpsc::Sender<crate::core::backup::BackupEvent>>,
    /// Shows a folder in the platform file manager (`open_installation_folder`;
    /// tests swap in a recorder).
    pub folder_opener: crate::core::file_manager::FolderOpener,
    /// Installations given a short-lived backup during the current chat
    /// turn: one copy each per turn, before the first change.
    pub backed_up: std::collections::HashSet<String>,
}

impl ActionState {
    /// Build a state for a data directory: the catalog and the
    /// latest-version source come from the settings, the fetcher is the
    /// production HTTP client.
    pub fn new(
        data_dir: PathBuf,
        settings: Settings,
        runtime: tokio::runtime::Handle,
        server_manager: Arc<tokio::sync::Mutex<ServerManager>>,
    ) -> Self {
        Self {
            data_dir,
            selected_installation: None,
            catalog: Catalog::from_settings(&settings),
            fetcher: Arc::new(LazyHttpFileFetcher::new()),
            latest_version_source: Arc::new(RealLatestVersionSource::from_settings(&settings)),
            server_manager,
            runtime,
            settings,
            play_active: None,
            client_rx: None,
            server_start_rx: None,
            server_rx: None,
            server_provisioning: None,
            server_provision_rx: None,
            backup_events: None,
            folder_opener: crate::core::file_manager::system_folder_opener(),
            backed_up: std::collections::HashSet::new(),
        }
    }

    /// Override how folders are shown (tests record instead of opening).
    pub fn with_folder_opener(mut self, opener: crate::core::file_manager::FolderOpener) -> Self {
        self.folder_opener = opener;
        self
    }

    /// Override the file fetcher (tests use fakes).
    pub fn with_fetcher(mut self, fetcher: Arc<dyn FileFetcher>) -> Self {
        self.fetcher = fetcher;
        self
    }

    /// Override the catalog (tests use canned sources).
    pub fn with_catalog(mut self, catalog: Catalog) -> Self {
        self.catalog = catalog;
        self
    }

    /// Override the latest-version source (tests use fakes).
    pub fn with_latest_version_source(mut self, source: Arc<dyn LatestVersionSource>) -> Self {
        self.latest_version_source = source;
        self
    }

    /// Attach the app's backup event channel (so automatic backups
    /// triggered by this state's actions surface as UI toasts).
    pub fn with_backup_events(
        mut self,
        tx: std::sync::mpsc::Sender<crate::core::backup::BackupEvent>,
    ) -> Self {
        self.backup_events = Some(tx);
        self
    }

    /// Request a fire-and-forget automatic backup of `name`: the task is
    /// throttled to at most one per ten minutes per installation and is
    /// skipped entirely when backups are disabled in the settings.
    pub fn request_auto_backup(&self, name: &str) {
        crate::core::backup::spawn_auto_backup(
            &self.runtime,
            self.data_dir.clone(),
            name.to_string(),
            self.settings.backups.enabled,
            self.backup_events.clone(),
        );
    }
}

// ---------------------------------------------------------------------------
// Results and errors
// ---------------------------------------------------------------------------

/// The outcome of a dispatched action: a concise human- and LLM-readable
/// summary plus optional structured data.
#[derive(Debug, Clone, PartialEq)]
pub struct ActionResult {
    /// One or two sentences describing what happened — fed back to the
    /// LLM as the tool result and shown in the chat.
    pub summary: String,
    /// Structured details (JSON), when useful for the LLM or the UI.
    pub data: Option<serde_json::Value>,
}

/// Errors produced by the dispatcher. Every message is user-facing: it
/// tells the LLM (and the chat) what went wrong and, where possible, what
/// to do about it.
#[derive(Debug, Error)]
pub enum ActionError {
    /// The tool name is not one of the registered actions.
    #[error("unknown action {0:?} — the available actions are: {}", action_names().join(", "))]
    UnknownAction(String),

    /// The arguments could not be parsed into the action's parameters.
    #[error("invalid arguments for {action}: {reason}")]
    InvalidArguments { action: String, reason: String },

    /// `set_setting` with a key outside the restricted set.
    #[error("unknown setting key {key:?} — allowed keys: {allowed}")]
    UnknownSettingKey { key: String, allowed: String },

    /// A setting value that does not fit its key (e.g. not "true"/"false").
    #[error("invalid value for {key}: {reason}")]
    InvalidSettingValue { key: String, reason: String },

    /// A free-form, already-worded error (missing selection, guard
    /// refusals, ...).
    #[error("{0}")]
    Message(String),

    /// `create_installation`: nothing was installed because one or more
    /// mods could not be resolved (the new installation was rolled back).
    #[error("could not create installation {name:?}: {details}")]
    CreateFailed { name: String, details: String },

    /// The latest-release lookup failed (needed when no version is given).
    #[error("cannot determine the latest Minecraft version: {0}")]
    LatestVersion(String),

    #[error(transparent)]
    Installation(#[from] crate::model::installation::InstallationError),

    #[error(transparent)]
    ModInstall(#[from] ModInstallError),

    #[error(transparent)]
    Launcher(#[from] crate::core::launcher::LauncherError),

    #[error(transparent)]
    Server(#[from] crate::core::server_process::ServerProcessError),

    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error(transparent)]
    Backup(#[from] crate::core::backup::BackupError),

    #[error("failed to save settings: {0}")]
    SettingsSave(anyhow::Error),
}

/// The names of all registered actions (error messages, tests).
pub fn action_names() -> Vec<&'static str> {
    all_actions().iter().map(AppAction::name).collect()
}

// ---------------------------------------------------------------------------
// Action parameters
// ---------------------------------------------------------------------------

/// The mod loader of an installation created from the chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LoaderChoice {
    NeoForge,
    Forge,
    Fabric,
    Vanilla,
}

impl LoaderChoice {
    fn loader(self) -> Option<Loader> {
        match self {
            LoaderChoice::NeoForge => Some(Loader::NeoForge),
            LoaderChoice::Forge => Some(Loader::Forge),
            LoaderChoice::Fabric => Some(Loader::Fabric),
            LoaderChoice::Vanilla => None,
        }
    }
}

/// Warns that mods do nothing in an installation that starts as vanilla.
fn vanilla_mods_note(installation: &Installation, needed: Option<Loader>) -> String {
    if installation.active_loader().is_some() {
        return String::new();
    }
    let hint = needed.map(|loader| format!(" Add {} with add_loader.", loader.label()));
    format!(
        " Mods don't run in this installation, because it starts without a mod loader.{}",
        hint.unwrap_or_default()
    )
}

/// One mod requested by [`AppAction::CreateInstallation`] (and the shape
/// of the mod actions' parameters): a free-text catalog query plus an
/// optional exact version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModSpec {
    /// Free-text query (a mod name, e.g. "Sodium").
    pub query: String,
    /// Optional exact version number (e.g. "0.5.9"); without it the
    /// newest version compatible with the installation's Minecraft version
    /// is picked (the newest overall when compatibility is unknown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// What [`AppAction::SearchMods`] looks for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchKind {
    /// Mods (the default).
    #[default]
    Mod,
    /// Resource packs.
    ResourcePack,
}

/// The settings the LLM may change — a restricted set; anything else is
/// rejected with the full list of allowed keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingKey {
    /// `llm.base_url` — the local LLM server's base URL.
    LlmBaseUrl,
    /// `llm.model` — the model name.
    LlmModel,
    /// `llm.api_key` — the LLM API key (an empty value clears it).
    LlmApiKey,
    /// `curseforge_api_key` — the CurseForge API key (empty clears it).
    CurseforgeApiKey,
    /// `auto_java_download` — download Temurin when no Java is found.
    AutoJavaDownload,
    /// `backups.enabled` — back up installation configurations.
    BackupsEnabled,
    /// `holiday_theme` — the Christmas theme: `auto`, `on` or `off`.
    HolidayTheme,
}

impl SettingKey {
    /// The wire names (the JSON keys the LLM uses).
    const WIRE: [&'static str; 7] = [
        "llm.base_url",
        "llm.model",
        "llm.api_key",
        "curseforge_api_key",
        "auto_java_download",
        "backups.enabled",
        "holiday_theme",
    ];

    /// The wire name of this key.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LlmBaseUrl => "llm.base_url",
            Self::LlmModel => "llm.model",
            Self::LlmApiKey => "llm.api_key",
            Self::CurseforgeApiKey => "curseforge_api_key",
            Self::AutoJavaDownload => "auto_java_download",
            Self::BackupsEnabled => "backups.enabled",
            Self::HolidayTheme => "holiday_theme",
        }
    }

    fn from_wire(s: &str) -> Option<Self> {
        match s {
            "llm.base_url" => Some(Self::LlmBaseUrl),
            "llm.model" => Some(Self::LlmModel),
            "llm.api_key" => Some(Self::LlmApiKey),
            "curseforge_api_key" => Some(Self::CurseforgeApiKey),
            "auto_java_download" => Some(Self::AutoJavaDownload),
            "backups.enabled" => Some(Self::BackupsEnabled),
            "holiday_theme" => Some(Self::HolidayTheme),
            _ => None,
        }
    }

    /// The allowed keys as a comma-separated list (errors, schemas).
    pub fn allowed_list() -> String {
        Self::WIRE.join(", ")
    }
}

impl Serialize for SettingKey {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for SettingKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::from_wire(&s).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "unknown setting key '{s}'; allowed keys: {}",
                Self::allowed_list()
            ))
        })
    }
}

// ---------------------------------------------------------------------------
// The action enum
// ---------------------------------------------------------------------------

/// Every operation the LLM can perform.
///
/// Serde-serializable (adjacently tagged: `{"name": ..., "args": {...}}`);
/// the LLM-facing JSON schema of each variant comes from
/// [`Self::to_tool_schema`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "name", content = "args", rename_all = "snake_case")]
pub enum AppAction {
    /// Create a new installation, resolving and installing each requested
    /// mod (catalog best match, newest compatible version). Completes —
    /// including the mod downloads — before returning; fails with a
    /// listing if any mod cannot be found (nothing is kept then).
    CreateInstallation {
        name: String,
        /// Minecraft version (e.g. "1.21.4"); optional — defaults to the
        /// newest one all the mods run on (the latest release without mods).
        #[serde(default)]
        mc_version: Option<String>,
        /// Mod loader; by default one that runs all requested mods.
        #[serde(default)]
        loader: Option<LoaderChoice>,
        /// Also set up a dedicated server (default false; its files
        /// download in the background).
        #[serde(default)]
        server_enabled: bool,
        /// Mods to install (catalog query + optional exact version).
        #[serde(default)]
        mods: Vec<ModSpec>,
    },
    /// List all installations (version, mod/pack counts, server flag,
    /// selection).
    ListInstallations,
    /// Select the installation the installation-less actions operate on.
    SelectInstallation { name: String },
    /// Search the mod catalog (read-only).
    SearchMods {
        query: String,
        /// `mod` (the default) or `resourcepack`.
        #[serde(default)]
        kind: SearchKind,
    },
    /// Add a mod to an installation by search query.
    AddMod {
        installation: String,
        query: String,
        /// Optional exact version; newest compatible when omitted.
        #[serde(default)]
        version: Option<String>,
    },
    /// Remove the mod(s) with `mod_name` (the project name, e.g. "Sodium").
    RemoveMod {
        installation: String,
        mod_name: String,
    },
    /// Update an installed mod: to the newest compatible version, or to an
    /// exact `version` when given.
    UpdateMod {
        installation: String,
        mod_name: String,
        #[serde(default)]
        version: Option<String>,
    },
    /// Add a resource pack to an installation by search query.
    AddResourcePack {
        installation: String,
        query: String,
        #[serde(default)]
        version: Option<String>,
    },
    /// Play (launch the Minecraft client of) an installation; defaults to
    /// the selected one. Runs in the background.
    Play {
        #[serde(default)]
        installation: Option<String>,
    },
    /// Start the installation's dedicated server (must be enabled);
    /// defaults to the selected one. Runs in the background.
    StartServer {
        #[serde(default)]
        installation: Option<String>,
    },
    /// Stop the running dedicated server (graceful, then kill); defaults
    /// to the active one.
    StopServer {
        #[serde(default)]
        installation: Option<String>,
    },
    /// Back up an installation's configuration; defaults to the selected
    /// one.
    BackupInstallation {
        #[serde(default)]
        installation: Option<String>,
    },
    /// Back up every installation's configuration.
    BackupAll,
    /// Show the current application settings (API keys are masked).
    GetSettings,
    /// Change one setting (restricted key set; value is a string, parsed
    /// per key — booleans are "true"/"false", an empty value clears a key).
    SetSetting { key: SettingKey, value: String },
    /// **DESTRUCTIVE**: permanently delete an installation and all its
    /// files. Refuses while its server or game is running.
    DeleteInstallation { name: String },
    /// Add a mod loader to an existing installation, after saving a restore
    /// point. Refuses while its server or game is running.
    AddLoader {
        installation: String,
        /// By default the one that runs the installed mods.
        #[serde(default)]
        loader: Option<Loader>,
    },
    /// Bring an installation back to a restore point (the newest one when
    /// none is named). Refuses while its server or game is running.
    GoBack {
        installation: String,
        #[serde(default)]
        restore_point: Option<String>,
        #[serde(default)]
        worlds: Option<bool>,
    },
    /// Look for problems in an installation's mods (read-only).
    ScanInstallation {
        #[serde(default)]
        installation: Option<String>,
    },
    /// Repair what [`Self::ScanInstallation`] finds, after saving a restore
    /// point. Refuses while its server or game is running.
    RepairInstallation { installation: String },
    /// Switch an installation to another Minecraft version (mods and
    /// packs stay; the new client files download on the next Play).
    /// Refuses while its server or game is running.
    SetMinecraftVersion {
        installation: String,
        mc_version: String,
    },
    /// List the Java runtimes managed by the app and the installations
    /// using each.
    ListJavaRuntimes,
    /// Delete a managed Java runtime (re-downloaded when needed again).
    RemoveJavaRuntime { major: u32 },
    /// Show an installation's folder in the file manager; defaults to the
    /// selected one.
    OpenInstallationFolder {
        #[serde(default)]
        installation: Option<String>,
    },
    /// Inspect an existing Minecraft folder (read-only): client/server,
    /// launcher, loader, version, mods, packs, configs, worlds. Without a
    /// path, lists the launcher folders found on this computer.
    ScanMinecraftFolder {
        #[serde(default)]
        path: Option<String>,
    },
    /// Create an installation from an existing Minecraft folder (copies
    /// its mods, packs, configs, worlds / server files).
    ImportInstallation {
        path: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        mc_version: Option<String>,
        /// Categories to leave out (e.g. "worlds", "screenshots").
        #[serde(default)]
        exclude: Vec<String>,
    },
}

impl AppAction {
    /// The tool name the LLM sees (the `name` field of the schema and of
    /// tool calls).
    pub fn name(&self) -> &'static str {
        match self {
            Self::CreateInstallation { .. } => "create_installation",
            Self::ListInstallations => "list_installations",
            Self::SelectInstallation { .. } => "select_installation",
            Self::SearchMods { .. } => "search_mods",
            Self::AddMod { .. } => "add_mod",
            Self::RemoveMod { .. } => "remove_mod",
            Self::UpdateMod { .. } => "update_mod",
            Self::AddResourcePack { .. } => "add_resource_pack",
            Self::Play { .. } => "play",
            Self::StartServer { .. } => "start_server",
            Self::StopServer { .. } => "stop_server",
            Self::BackupInstallation { .. } => "backup_installation",
            Self::BackupAll => "backup_all",
            Self::GetSettings => "get_settings",
            Self::SetSetting { .. } => "set_setting",
            Self::DeleteInstallation { .. } => "delete_installation",
            Self::AddLoader { .. } => "add_loader",
            Self::GoBack { .. } => "go_back",
            Self::ScanInstallation { .. } => "scan_installation",
            Self::RepairInstallation { .. } => "repair_installation",
            Self::SetMinecraftVersion { .. } => "set_minecraft_version",
            Self::ListJavaRuntimes => "list_java_runtimes",
            Self::RemoveJavaRuntime { .. } => "remove_java_runtime",
            Self::OpenInstallationFolder { .. } => "open_installation_folder",
            Self::ScanMinecraftFolder { .. } => "scan_minecraft_folder",
            Self::ImportInstallation { .. } => "import_installation",
        }
    }

    /// The installation this action edits, with the reason recorded on the
    /// short-lived backup saved before it runs. Deleting is not listed:
    /// [`delete_installation`] moves the whole folder into such a backup. Nor
    /// is repairing: often there is nothing to do, and otherwise it saves a
    /// restore point.
    fn edit(&self) -> Option<(String, String)> {
        let (name, what) = match self {
            Self::AddMod {
                installation,
                query,
                ..
            } => (installation, format!("added {}", query.trim())),
            Self::RemoveMod {
                installation,
                mod_name,
            } => (installation, format!("removed {}", mod_name.trim())),
            Self::UpdateMod {
                installation,
                mod_name,
                ..
            } => (installation, format!("updated {}", mod_name.trim())),
            Self::AddResourcePack {
                installation,
                query,
                ..
            } => (
                installation,
                format!("added the resource pack {}", query.trim()),
            ),
            Self::AddLoader {
                installation,
                loader,
            } => (
                installation,
                format!("added {}", loader.map_or("a mod loader", Loader::label)),
            ),
            Self::GoBack { installation, .. } => {
                (installation, "went back to a restore point".to_string())
            }
            Self::SetMinecraftVersion {
                installation,
                mc_version,
            } => (
                installation,
                format!("switched to Minecraft {}", mc_version.trim()),
            ),
            _ => return None,
        };
        Some((
            name.trim().to_string(),
            format!("Before the assistant {what}"),
        ))
    }

    /// Actions with consequences for the user's files: the chat wiring
    /// confirms with the user before executing them.
    pub fn needs_confirmation(&self) -> bool {
        matches!(
            self,
            Self::DeleteInstallation { .. }
                | Self::AddLoader { .. }
                | Self::GoBack { .. }
                | Self::UpdateMod { .. }
                | Self::RepairInstallation { .. }
        )
    }

    /// The OpenAI-style tool schema for this action:
    /// `{"name", "description", "parameters"}` — the `function` object the
    /// wire format wraps in `{"type": "function", function: ...}`.
    pub fn to_tool_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "name": self.name(),
            "description": self.description(),
            "parameters": self.parameters(),
        })
    }

    /// The one-paragraph description the LLM sees.
    fn description(&self) -> &'static str {
        match self {
            Self::CreateInstallation { .. } => {
                "Create a new Minecraft installation (directory + manifest) and install the requested mods into it. Each mod is resolved by its search query in the mod catalog (best match, newest version compatible with the installation) and downloaded; the action completes before returning. If any mod cannot be found, the action fails with a list of what was missing and nothing is kept. The mod loader (NeoForge, Forge or Fabric) that runs all requested mods is picked automatically; if none does, the action fails and says why and whether another Minecraft version works."
            }
            Self::ListInstallations => {
                "List all Minecraft installations with their version, mod and resource-pack counts, dedicated-server flag and whether one is selected."
            }
            Self::SelectInstallation { .. } => {
                "Select an installation. Actions without an explicit installation (play, start_server, stop_server, backup_installation) operate on the selected one."
            }
            Self::SearchMods { .. } => {
                "Search the mod catalog (Modrinth, and CurseForge when a key is configured) for mods or resource packs. Read-only — use the results to decide what to install."
            }
            Self::AddMod { .. } => {
                "Add a mod to an installation by search query (best catalog match, newest compatible version, or an exact version when given). Downloads the mod file and adds the mods it requires; the result lists them, and any that could not be found — tell the user about those."
            }
            Self::RemoveMod { .. } => {
                "Remove an installed mod by its project name (e.g. \"Sodium\") from an installation: its file and manifest entry are deleted."
            }
            Self::UpdateMod { .. } => {
                "Update an installed mod together with the mods it needs. Only when the user asks for it: never update on your own. A restore point is saved first (see go_back). Without a version: to the newest compatible version on its source. With a version: to that exact version. Refuses while the installation's game or server is running. Fails when the mod's source cannot be queried (e.g. a local mod)."
            }
            Self::AddResourcePack { .. } => {
                "Add a resource pack to an installation by search query (best catalog match, newest compatible version, or an exact version when given). The pack is enabled at launch."
            }
            Self::Play { .. } => {
                "Play (launch the Minecraft client of) an installation; defaults to the selected installation. Runs in the background — returns as soon as the launch has been started."
            }
            Self::StartServer { .. } => {
                "Start the dedicated server of an installation (its server must be enabled); defaults to the selected installation. Runs in the background — returns as soon as the start has been begun. Only one server can run at a time."
            }
            Self::StopServer { .. } => {
                "Stop the running dedicated server (graceful \"stop\" to its console, kill after a timeout). Defaults to the active server; fails when nothing is running."
            }
            Self::BackupInstallation { .. } => {
                "Back up an installation's configuration (manifest, config files, server.properties — not the re-downloadable jars) to data/backups/. Defaults to the selected installation."
            }
            Self::BackupAll => {
                "Back up the configuration of every installation to data/backups/."
            }
            Self::GetSettings => {
                "Show the current application settings (LLM server URL and model, whether API keys are set, auto Java download, backups). API key values are masked."
            }
            Self::SetSetting { .. } => {
                "Change one application setting. The key is restricted (see the enum); the value is a string — booleans as \"true\"/\"false\", an empty value clears an API key, and holiday_theme (the Christmas theme with snow) is \"auto\" (on Nov 12 – Jan 1), \"on\" or \"off\"."
            }
            Self::DeleteInstallation { .. } => {
                "DESTRUCTIVE: permanently delete an installation and all its files (mods, packs, server files, logs). Refuses while the installation's dedicated server or game is running."
            }
            Self::AddLoader { .. } => {
                "Add a mod loader to an existing installation so it can run mods. Leave the loader out to use the one that runs the installed mods. A restore point with all worlds is saved first (see go_back), because worlds opened with mods do not work in vanilla Minecraft afterwards. The result also lists installed mods that are not made for that loader — tell the user. Refuses while the installation's game or server is running."
            }
            Self::GoBack { .. } => {
                "Bring an installation back to a restore point: its mods, their settings, Minecraft version, mod loader and worlds. Restore points are saved before changes that can break it, such as update_mod and add_loader. Use it when the game or server stops working after such a change. The current state becomes a restore point itself, so going back again undoes it."
            }
            Self::ScanInstallation { .. } => {
                "Look for problems in an installation's mods without changing anything: the same mod installed twice, damaged files, listed mods whose file is gone, and files that are not listed. Use it when the game crashes or does not start, or when the user suspects duplicate mods. Defaults to the selected installation."
            }
            Self::RepairInstallation { .. } => {
                "Repair everything scan_installation finds: of a mod installed twice, the file for the installation's mod loader with the newest version is kept and the others are removed. Call scan_installation first and tell the user what would change. A restore point is saved first (see go_back). Refuses while the installation's game or server is running."
            }
            Self::SetMinecraftVersion { .. } => {
                "Switch an existing installation to another Minecraft version, e.g. when a wanted mod has no files for its current version (search_mods / add_mod tell which versions a mod supports). Mods and resource packs already in it stay but were picked for the old version — update_mod them afterwards. The new version's files download on the next play; an enabled dedicated server gets the new server jar in the background. Going back to an older version can damage worlds played on the newer one — warn the user. Refuses while the installation's game or server is running."
            }
            Self::ListJavaRuntimes => {
                "List the Java runtimes MC Manager has downloaded (one per Java major version, shared by all installations needing it), with version, size and which installations use each. Java is downloaded automatically when an installation first needs it."
            }
            Self::RemoveJavaRuntime { .. } => {
                "Delete a downloaded Java runtime by major version (e.g. 17) to free disk space. It is downloaded again automatically the next time an installation needs it."
            }
            Self::ScanMinecraftFolder { .. } => {
                "Inspect an existing Minecraft folder on this computer without changing anything: a .minecraft folder, a launcher instance (CurseForge, Prism/MultiMC, Modrinth App, GDLauncher, ATLauncher) or a dedicated server folder. Reports whether it is a game or server folder, the launcher, mod loader (Forge/NeoForge/Fabric/Quilt/Paper…) and version, the Minecraft version, its mods, resource packs, configs and worlds, and what an import would copy. Call it WITHOUT a path to list the launcher folders/instances found in their usual places. Use before import_installation to show the user what was found."
            }
            Self::ImportInstallation { .. } => {
                "Create a new installation from an existing Minecraft folder (game folder, launcher instance or server folder): detects version, loader, mods, resource packs, configs and worlds and COPIES them in (the original folder is never changed); server folders get the dedicated server enabled with their server.properties, worlds and player lists. Client files download on the first play. Note: only NeoForge (Minecraft 1.20.2 and newer) starts with its mods; with any other mod loader the mods are kept but only vanilla Minecraft starts — tell the user. Fails if the Minecraft version cannot be detected and mc_version is not given."
            }
            Self::OpenInstallationFolder { .. } => {
                "Open an installation's folder (mods/, resourcepacks/, config/, saves/, server files) in the computer's file manager (Explorer on Windows) so the user can look at or copy files. Defaults to the selected installation. Returns the folder path."
            }
        }
    }

    /// The JSON Schema of this action's parameters.
    fn parameters(&self) -> serde_json::Value {
        match self {
            Self::CreateInstallation { .. } => {
                let mut properties = serde_json::Map::new();
                properties.insert(
                    "name".into(),
                    serde_json::json!({"type": "string", "description": "Name for the new installation (becomes its directory name)."}),
                );
                properties.insert(
                    "mc_version".into(),
                    serde_json::json!({"type": "string", "description": "Minecraft version, e.g. \"1.21.4\". Leave it out unless the user asks for one: the newest version all the given mods run on is picked (the latest release without mods)."}),
                );
                properties.insert(
                    "loader".into(),
                    serde_json::json!({"type": "string", "enum": ["neoforge", "forge", "fabric", "vanilla"], "description": "Mod loader. Leave it out unless the user asks for one: the right one is picked for the given mods, and without mods the game starts as vanilla."}),
                );
                properties.insert(
                    "server_enabled".into(),
                    serde_json::json!({"type": "boolean", "description": "Also set up a dedicated server for this installation. Defaults to false."}),
                );
                properties.insert(
                    "mods".into(),
                    serde_json::json!({
                        "type": "array",
                        "description": "Mods to install into the new installation. Each is resolved by its search query in the mod catalog (best match, newest compatible version). Mods they require are added automatically.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "query": {"type": "string", "description": "Mod to find: a name (e.g. \"Sodium\") or a Modrinth / CurseForge project page link."},
                                "version": {"type": "string", "description": "Exact version number, e.g. \"0.5.9\". Optional — newest compatible version when omitted."}
                            },
                            "required": ["query"],
                            "additionalProperties": false
                        }
                    }),
                );
                object_schema(properties, &["name"])
            }
            Self::ListInstallations => object_schema(serde_json::Map::new(), &[]),
            Self::SelectInstallation { .. } => {
                let mut properties = serde_json::Map::new();
                properties.insert(
                    "name".into(),
                    serde_json::json!({"type": "string", "description": "Name of the installation to select."}),
                );
                object_schema(properties, &["name"])
            }
            Self::SearchMods { .. } => {
                let mut properties = serde_json::Map::new();
                properties.insert(
                    "query".into(),
                    serde_json::json!({"type": "string", "description": "Text to search for (e.g. \"sodium\"), or a Modrinth / CurseForge project page link to look that project up."}),
                );
                properties.insert(
                    "kind".into(),
                    serde_json::json!({"type": "string", "enum": ["mod", "resourcepack"], "description": "What to search for. Defaults to \"mod\"."}),
                );
                object_schema(properties, &["query"])
            }
            Self::AddMod { .. } => {
                let mut properties = serde_json::Map::new();
                properties.insert(
                    "installation".into(),
                    serde_json::json!({"type": "string", "description": "Name of the installation to add the mod to."}),
                );
                properties.insert(
                    "query".into(),
                    serde_json::json!({"type": "string", "description": "Mod to find: a name (e.g. \"Sodium\") or a Modrinth / CurseForge project page link."}),
                );
                properties.insert(
                    "version".into(),
                    serde_json::json!({"type": "string", "description": "Exact version number, e.g. \"0.5.9\". Optional — newest compatible version when omitted."}),
                );
                object_schema(properties, &["installation", "query"])
            }
            Self::RemoveMod { .. } => {
                let mut properties = serde_json::Map::new();
                properties.insert(
                    "installation".into(),
                    serde_json::json!({"type": "string", "description": "Name of the installation."}),
                );
                properties.insert(
                    "mod_name".into(),
                    serde_json::json!({"type": "string", "description": "Project name of the installed mod to remove, e.g. \"Sodium\"."}),
                );
                object_schema(properties, &["installation", "mod_name"])
            }
            Self::UpdateMod { .. } => {
                let mut properties = serde_json::Map::new();
                properties.insert(
                    "installation".into(),
                    serde_json::json!({"type": "string", "description": "Name of the installation."}),
                );
                properties.insert(
                    "mod_name".into(),
                    serde_json::json!({"type": "string", "description": "Project name of the installed mod to update, e.g. \"Sodium\"."}),
                );
                properties.insert(
                    "version".into(),
                    serde_json::json!({"type": "string", "description": "Exact version to update to. Optional — the newest compatible version when omitted."}),
                );
                object_schema(properties, &["installation", "mod_name"])
            }
            Self::AddResourcePack { .. } => {
                let mut properties = serde_json::Map::new();
                properties.insert(
                    "installation".into(),
                    serde_json::json!({"type": "string", "description": "Name of the installation to add the pack to."}),
                );
                properties.insert(
                    "query".into(),
                    serde_json::json!({"type": "string", "description": "Resource pack to find: a name (e.g. \"Fafula\") or a Modrinth / CurseForge project page link."}),
                );
                properties.insert(
                    "version".into(),
                    serde_json::json!({"type": "string", "description": "Exact version number. Optional — newest compatible version when omitted."}),
                );
                object_schema(properties, &["installation", "query"])
            }
            Self::Play { .. } => optional_installation_schema(),
            Self::StartServer { .. } => optional_installation_schema(),
            Self::StopServer { .. } => optional_installation_schema(),
            Self::BackupInstallation { .. } => optional_installation_schema(),
            Self::BackupAll => object_schema(serde_json::Map::new(), &[]),
            Self::GetSettings => object_schema(serde_json::Map::new(), &[]),
            Self::SetSetting { .. } => {
                let mut properties = serde_json::Map::new();
                properties.insert(
                    "key".into(),
                    serde_json::json!({"type": "string", "enum": SettingKey::WIRE, "description": "The setting to change."}),
                );
                properties.insert(
                    "value".into(),
                    serde_json::json!({"type": "string", "description": "The new value as a string. Booleans are \"true\"/\"false\"; an empty value clears an API key; holiday_theme is \"auto\" (Christmas theme Nov 12 – Jan 1), \"on\" or \"off\"."}),
                );
                object_schema(properties, &["key", "value"])
            }
            Self::DeleteInstallation { .. } => {
                let mut properties = serde_json::Map::new();
                properties.insert(
                    "name".into(),
                    serde_json::json!({"type": "string", "description": "Name of the installation to permanently delete."}),
                );
                object_schema(properties, &["name"])
            }
            Self::AddLoader { .. } => {
                let mut properties = serde_json::Map::new();
                properties.insert(
                    "installation".into(),
                    serde_json::json!({"type": "string", "description": "Name of the installation to add a mod loader to."}),
                );
                properties.insert(
                    "loader".into(),
                    serde_json::json!({"type": "string", "enum": ["neoforge", "forge", "fabric"], "description": "Mod loader. Optional — defaults to the one that runs the installed mods."}),
                );
                object_schema(properties, &["installation"])
            }
            Self::GoBack { .. } => {
                let mut properties = serde_json::Map::new();
                properties.insert(
                    "installation".into(),
                    serde_json::json!({"type": "string", "description": "Name of the installation."}),
                );
                properties.insert(
                    "restore_point".into(),
                    serde_json::json!({"type": "string", "description": "Id of the restore point. Optional — the newest when omitted; an unknown id lists what there is."}),
                );
                properties.insert(
                    "worlds".into(),
                    serde_json::json!({"type": "boolean", "description": "Whether the worlds go back too (default true). Set false to keep what was built since."}),
                );
                object_schema(properties, &["installation"])
            }
            Self::ScanInstallation { .. } => optional_installation_schema(),
            Self::RepairInstallation { .. } => {
                let mut properties = serde_json::Map::new();
                properties.insert(
                    "installation".into(),
                    serde_json::json!({"type": "string", "description": "Name of the installation to repair."}),
                );
                object_schema(properties, &["installation"])
            }
            Self::SetMinecraftVersion { .. } => {
                let mut properties = serde_json::Map::new();
                properties.insert(
                    "installation".into(),
                    serde_json::json!({"type": "string", "description": "Name of the installation to switch."}),
                );
                properties.insert(
                    "mc_version".into(),
                    serde_json::json!({"type": "string", "description": "The Minecraft version to switch to, e.g. \"1.21.1\"."}),
                );
                object_schema(properties, &["installation", "mc_version"])
            }
            Self::ListJavaRuntimes => object_schema(serde_json::Map::new(), &[]),
            Self::RemoveJavaRuntime { .. } => {
                let mut properties = serde_json::Map::new();
                properties.insert(
                    "major".into(),
                    serde_json::json!({"type": "integer", "description": "Java major version of the runtime to delete, e.g. 8, 17 or 21."}),
                );
                object_schema(properties, &["major"])
            }
            Self::OpenInstallationFolder { .. } => optional_installation_schema(),
            Self::ScanMinecraftFolder { .. } => {
                let mut properties = serde_json::Map::new();
                properties.insert(
                    "path".into(),
                    serde_json::json!({"type": "string", "description": "Folder to inspect, e.g. \"C:\\Users\\me\\AppData\\Roaming\\.minecraft\". Optional — omit to list the Minecraft folders found on this computer."}),
                );
                object_schema(properties, &[])
            }
            Self::ImportInstallation { .. } => {
                let mut properties = serde_json::Map::new();
                properties.insert(
                    "path".into(),
                    serde_json::json!({"type": "string", "description": "The Minecraft folder to import (from scan_minecraft_folder)."}),
                );
                properties.insert(
                    "name".into(),
                    serde_json::json!({"type": "string", "description": "Name for the new installation. Optional — defaults to the instance/folder name."}),
                );
                properties.insert(
                    "mc_version".into(),
                    serde_json::json!({"type": "string", "description": "Minecraft version. Optional — defaults to the detected version; required when it cannot be detected."}),
                );
                properties.insert(
                    "exclude".into(),
                    serde_json::json!({"type": "array", "items": {"type": "string", "enum": ["mods", "resource_packs", "shader_packs", "config", "worlds", "server_files", "plugins", "screenshots"]}, "description": "Groups NOT to copy. Optional — by default everything except screenshots is copied."}),
                );
                object_schema(properties, &["path"])
            }
        }
    }

    /// Parse an LLM tool call (the function name + its JSON argument
    /// string) into an action.
    pub fn from_tool_call(name: &str, arguments: &str) -> Result<Self, ActionError> {
        if !action_names().contains(&name) {
            return Err(ActionError::UnknownAction(name.to_string()));
        }
        let args: serde_json::Value = if arguments.trim().is_empty() {
            serde_json::json!({})
        } else {
            serde_json::from_str(arguments).map_err(|e| ActionError::InvalidArguments {
                action: name.to_string(),
                reason: format!("arguments are not valid JSON: {e}"),
            })?
        };
        let args = match args {
            serde_json::Value::Object(map) => map,
            other => {
                let ty = match &other {
                    serde_json::Value::Null => "null",
                    serde_json::Value::Bool(_) => "a boolean",
                    serde_json::Value::Number(_) => "a number",
                    serde_json::Value::String(_) => "a string",
                    serde_json::Value::Array(_) => "an array",
                    _ => "something else",
                };
                return Err(ActionError::InvalidArguments {
                    action: name.to_string(),
                    reason: format!("arguments must be a JSON object, got {ty}"),
                });
            }
        };

        // Remember a set_setting key (for a nicer unknown-key error) before
        // `args` moves into the wire value.
        let setting_key = args
            .get("key")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);

        let mut wire = serde_json::Map::new();
        wire.insert("name".into(), serde_json::Value::String(name.to_string()));
        // Unit variants take no content; struct variants need the (possibly
        // empty) object.
        let unit = matches!(name, "list_installations" | "backup_all" | "get_settings");
        if !unit {
            wire.insert("args".into(), serde_json::Value::Object(args));
        }
        let value = serde_json::Value::Object(wire);
        match serde_json::from_value::<Self>(value) {
            Ok(action) => Ok(action),
            Err(err) => {
                // A nicer error for an unknown set_setting key than the raw
                // serde message.
                if name == "set_setting" {
                    if let Some(key) = setting_key {
                        if SettingKey::from_wire(&key).is_none() {
                            return Err(ActionError::UnknownSettingKey {
                                key: key.clone(),
                                allowed: SettingKey::allowed_list(),
                            });
                        }
                    }
                }
                Err(ActionError::InvalidArguments {
                    action: name.to_string(),
                    reason: err.to_string(),
                })
            }
        }
    }
}

/// `{"type": "object", "properties": {...}, "required": [...]}`.
fn object_schema(
    properties: serde_json::Map<String, serde_json::Value>,
    required: &[&str],
) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    obj.insert("type".into(), "object".into());
    obj.insert("properties".into(), serde_json::Value::Object(properties));
    if !required.is_empty() {
        obj.insert("required".into(), serde_json::json!(required));
    }
    obj.insert("additionalProperties".into(), false.into());
    serde_json::Value::Object(obj)
}

/// The `{installation?: string}` parameter schema shared by the
/// installation-optional actions (the action descriptions carry the
/// per-action semantics).
fn optional_installation_schema() -> serde_json::Value {
    let mut properties = serde_json::Map::new();
    properties.insert(
        "installation".into(),
        serde_json::json!({"type": "string", "description": "Name of the installation. Optional — the selected installation when omitted."}),
    );
    object_schema(properties, &[])
}

/// One instance of every action variant (parameters at their defaults) —
/// the complete registry.
pub fn all_actions() -> Vec<AppAction> {
    vec![
        AppAction::CreateInstallation {
            name: String::new(),
            mc_version: None,
            loader: None,
            server_enabled: false,
            mods: vec![],
        },
        AppAction::ListInstallations,
        AppAction::SelectInstallation {
            name: String::new(),
        },
        AppAction::SearchMods {
            query: String::new(),
            kind: SearchKind::default(),
        },
        AppAction::AddMod {
            installation: String::new(),
            query: String::new(),
            version: None,
        },
        AppAction::RemoveMod {
            installation: String::new(),
            mod_name: String::new(),
        },
        AppAction::UpdateMod {
            installation: String::new(),
            mod_name: String::new(),
            version: None,
        },
        AppAction::AddResourcePack {
            installation: String::new(),
            query: String::new(),
            version: None,
        },
        AppAction::Play { installation: None },
        AppAction::StartServer { installation: None },
        AppAction::StopServer { installation: None },
        AppAction::BackupInstallation { installation: None },
        AppAction::BackupAll,
        AppAction::GetSettings,
        AppAction::SetSetting {
            key: SettingKey::LlmModel,
            value: String::new(),
        },
        AppAction::DeleteInstallation {
            name: String::new(),
        },
        AppAction::AddLoader {
            installation: String::new(),
            loader: None,
        },
        AppAction::GoBack {
            installation: String::new(),
            restore_point: None,
            worlds: None,
        },
        AppAction::ScanInstallation { installation: None },
        AppAction::RepairInstallation {
            installation: String::new(),
        },
        AppAction::SetMinecraftVersion {
            installation: String::new(),
            mc_version: String::new(),
        },
        AppAction::ListJavaRuntimes,
        AppAction::RemoveJavaRuntime { major: 0 },
        AppAction::OpenInstallationFolder { installation: None },
        AppAction::ScanMinecraftFolder { path: None },
        AppAction::ImportInstallation {
            path: String::new(),
            name: None,
            mc_version: None,
            exclude: vec![],
        },
    ]
}

/// The tool schemas of all actions, ready for `LlmClient::chat` (it wraps
/// each in `{"type": "function", function: ...}` on the wire).
pub fn all_tools() -> Vec<Tool> {
    all_actions()
        .into_iter()
        .map(|action| {
            let schema = action.to_tool_schema();
            Tool {
                name: schema["name"].as_str().unwrap_or_default().to_string(),
                description: schema["description"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                parameters: schema["parameters"].clone(),
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// The dispatcher
// ---------------------------------------------------------------------------

/// Run one action against the app state.
///
/// Fast actions complete before returning; file downloads run on the
/// blocking pool and also complete before returning (the LLM expects the
/// outcome). Long-running processes (Play, StartServer, server-file
/// provisioning) are spawned in the background — the result is
/// "started" and their output streams over the channels in `state`.
///
/// An action that edits an installation first saves a short-lived backup of
/// it (see [`back_up_first`]); when that fails, nothing is changed.
pub async fn execute(
    state: &mut ActionState,
    action: AppAction,
) -> Result<ActionResult, ActionError> {
    let backed_up = match action.edit() {
        Some((name, reason)) => back_up_first(state, name, reason).await?,
        None => None,
    };
    let mut result = dispatch(state, action).await?;
    if let Some(name) = backed_up {
        result.summary.push_str(&format!(
            " A short-lived backup of '{name}' from before the change is kept for {} days.",
            short_lived::LIFETIME.as_secs() / 86_400
        ));
    }
    Ok(result)
}

/// Save a short-lived backup of installation `name` before the turn's first
/// change to it. Returns the name when a backup was saved. An unknown name is
/// left to the action to report.
async fn back_up_first(
    state: &mut ActionState,
    name: String,
    reason: String,
) -> Result<Option<String>, ActionError> {
    let exists = installation::validate_name(&name).is_ok()
        && installation::installation_dir(&state.data_dir, &name).is_dir();
    if !exists || state.backed_up.contains(&name) {
        return Ok(None);
    }
    let (data_dir, target) = (state.data_dir.clone(), name.clone());
    tokio::task::spawn_blocking(move || short_lived::save(&data_dir, &target, &reason))
        .await
        .map_err(|err| ActionError::Message(format!("the backup stopped unexpectedly: {err}")))?
        .map_err(|err| {
            ActionError::Message(format!(
                "Nothing was changed: a short-lived backup of '{name}' could not be saved first ({err})."
            ))
        })?;
    state.backed_up.insert(name.clone());
    Ok(Some(name))
}

async fn dispatch(state: &mut ActionState, action: AppAction) -> Result<ActionResult, ActionError> {
    match action {
        AppAction::CreateInstallation {
            name,
            mc_version,
            loader,
            server_enabled,
            mods,
        } => create_installation(state, name, mc_version, loader, server_enabled, mods).await,
        AppAction::ListInstallations => list_installations(state),
        AppAction::SelectInstallation { name } => select_installation(state, name),
        AppAction::SearchMods { query, kind } => search_mods(state, query, kind).await,
        AppAction::AddMod {
            installation,
            query,
            version,
        } => add_mod(state, installation, query, version).await,
        AppAction::RemoveMod {
            installation,
            mod_name,
        } => remove_mod(state, installation, mod_name),
        AppAction::UpdateMod {
            installation,
            mod_name,
            version,
        } => update_mod(state, installation, mod_name, version).await,
        AppAction::AddResourcePack {
            installation,
            query,
            version,
        } => add_resource_pack(state, installation, query, version).await,
        AppAction::Play { installation } => play(state, installation),
        AppAction::StartServer { installation } => start_server(state, installation),
        AppAction::StopServer { installation } => stop_server(state, installation),
        AppAction::BackupInstallation { installation } => backup_installation(state, installation),
        AppAction::BackupAll => backup_all(state),
        AppAction::GetSettings => get_settings(state),
        AppAction::SetSetting { key, value } => set_setting(state, key, value),
        AppAction::DeleteInstallation { name } => delete_installation(state, name),
        AppAction::AddLoader {
            installation,
            loader,
        } => add_loader(state, installation, loader).await,
        AppAction::GoBack {
            installation,
            restore_point,
            worlds,
        } => go_back(state, installation, restore_point, worlds.unwrap_or(true)).await,
        AppAction::ScanInstallation { installation } => {
            scan_installation(state, installation).await
        }
        AppAction::RepairInstallation { installation } => {
            repair_installation(state, installation).await
        }
        AppAction::SetMinecraftVersion {
            installation,
            mc_version,
        } => set_minecraft_version(state, installation, mc_version),
        AppAction::ListJavaRuntimes => list_java_runtimes(state),
        AppAction::RemoveJavaRuntime { major } => remove_java_runtime(state, major),
        AppAction::OpenInstallationFolder { installation } => {
            open_installation_folder(state, installation)
        }
        AppAction::ScanMinecraftFolder { path } => scan_minecraft_folder(path).await,
        AppAction::ImportInstallation {
            path,
            name,
            mc_version,
            exclude,
        } => import_installation(state, path, name, mc_version, exclude).await,
    }
}

// ---------------------------------------------------------------------------
// Action implementations
// ---------------------------------------------------------------------------

/// The explicit/selected installation name (the installation-optional
/// actions' defaulting rule).
fn resolve_installation(
    state: &ActionState,
    explicit: Option<String>,
) -> Result<String, ActionError> {
    if let Some(name) = explicit
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty())
    {
        return Ok(name);
    }
    state.selected_installation.clone().ok_or_else(|| {
        ActionError::Message(
            "no installation specified and none is selected — name the installation or select one first"
                .to_string(),
        )
    })
}

/// Download `file` into `installation_name`'s `mods/` via the state's
/// fetcher (blocking pool) and update the manifest (sha512-verified when
/// the source provides a hash).
async fn install_mod_file(
    state: &ActionState,
    installation_name: &str,
    entry: ModEntry,
    file: &CatalogVersionFile,
) -> Result<AddModResult, ActionError> {
    let fetcher = Arc::clone(&state.fetcher);
    let data_dir = state.data_dir.clone();
    let name = installation_name.to_string();
    let url = file.download_url.clone();
    let hash = file.sha512;
    let result = tokio::task::spawn_blocking(move || {
        mod_install::add_mod(&data_dir, &name, entry, &url, hash, |u, dest| {
            fetch_file(&*fetcher, u, dest)
        })
    })
    .await;
    match result {
        Ok(Ok(result)) => Ok(result),
        Ok(Err(err)) => Err(err.into()),
        Err(join) => Err(ActionError::Message(format!(
            "the download task stopped unexpectedly: {join}"
        ))),
    }
}

/// [`FileFetcher::fetch`] with the installer's error type.
fn fetch_file(fetcher: &dyn FileFetcher, url: &str, dest: &Path) -> Result<(), ModInstallError> {
    let fetched = fetcher.fetch(url, dest);
    fetched.map_err(|message| ModInstallError::DownloadFailed {
        url: url.to_string(),
        message,
    })
}

/// The outcome of [`install_with_required`].
struct InstalledMod {
    result: AddModResult,
    /// The mods that were added because it needs them.
    required: Vec<ModEntry>,
    /// Text about the required mods for the summary (may be empty).
    note: String,
}

impl InstalledMod {
    fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "entry": mod_entry_json(&self.result.entry),
            "requiredMods": self.required.iter().map(mod_entry_json).collect::<Vec<_>>(),
            "warnings": self.result.warnings,
        })
    }
}

/// Install `file` as `entry` together with the mods it needs. Those come
/// first: when one fails, the game still starts without the new mod.
async fn install_with_required(
    state: &mut ActionState,
    installation: &Installation,
    loader: Option<Loader>,
    entry: ModEntry,
    file: &CatalogVersionFile,
) -> Result<InstalledMod, ActionError> {
    let needed = find_required_mods(
        &state.catalog.clone().with_loader(loader.map(Loader::id)),
        Some(&installation.mc_version),
        std::slice::from_ref(file),
        &installation.mods,
    )
    .await;
    let mut required = Vec::new();
    for dependency in &needed.files {
        let added = install_mod_file(
            state,
            &installation.name,
            dependency.mod_entry(),
            dependency,
        )
        .await;
        // Each success changed the manifest: the (throttled) automatic
        // backup follows, also when a later download fails.
        state.request_auto_backup(&installation.name);
        match added {
            Ok(added) => required.push(added.entry),
            Err(err) => {
                return Err(ActionError::Message(format!(
                    "{} was not installed in '{}', because {}, which it needs, failed: {err}",
                    file.project_name, installation.name, dependency.project_name
                )))
            }
        }
    }
    let result = install_mod_file(state, &installation.name, entry, file).await?;
    state.request_auto_backup(&installation.name);

    let mut note = String::new();
    if !required.is_empty() {
        note = format!(" Also added the mods it needs: {}.", mod_list(&required));
    }
    note.push_str(&missing_required_note(&needed.unresolvable));
    Ok(InstalledMod {
        result,
        required,
        note,
    })
}

/// `"Sodium 0.5.9, Lithium 0.12.2"`.
fn mod_list(entries: &[ModEntry]) -> String {
    entries
        .iter()
        .map(|entry| format!("{} {}", entry.project_name, entry.version_number))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The resource-pack twin of [`install_mod_file`] (`resourcepacks/`).
async fn install_pack_file(
    state: &ActionState,
    installation_name: &str,
    entry: PackEntry,
    file: &CatalogVersionFile,
) -> Result<AddPackResult, ActionError> {
    let fetcher = Arc::clone(&state.fetcher);
    let data_dir = state.data_dir.clone();
    let name = installation_name.to_string();
    let url = file.download_url.clone();
    let hash = file.sha512;
    let result = tokio::task::spawn_blocking(move || {
        mod_install::add_pack(&data_dir, &name, entry, &url, hash, |u, dest| {
            fetch_file(&*fetcher, u, dest)
        })
    })
    .await;
    match result {
        Ok(Ok(result)) => Ok(result),
        Ok(Err(err)) => Err(err.into()),
        Err(join) => Err(ActionError::Message(format!(
            "the download task stopped unexpectedly: {join}"
        ))),
    }
}

/// The best catalog match for `query` with its files (only those numbered
/// `version`, when given).
async fn find_pick(
    state: &ActionState,
    query: &str,
    game_version: Option<&str>,
    loader: Option<&str>,
    kind: CatalogKind,
    version: Option<&str>,
) -> Result<Pick, String> {
    let catalog = state.catalog.clone().with_loader(loader);
    let search = catalog.search(query, game_version, kind).await;
    let hits = &search.hits;
    let Some(hit) = best_match(hits, query) else {
        if let (Some(other), Some(gv)) = (search.other_versions.first(), game_version) {
            return Err(format!(
                "'{}' ({}) is not available for Minecraft {gv}: {}",
                other.title,
                other.source,
                other.support_line()
            ));
        }
        if let Some(notice) = &search.notice {
            return Err(format!("nothing to add from {query:?}: {notice}"));
        }
        if let Some(failure) = search.failures.first() {
            return Err(format!(
                "no {} matching {query:?} was found — {}; try again shortly",
                kind.label(),
                failure.summary()
            ));
        }
        let for_loader = loader
            .map(|loader| format!(" for {}", loader_label(loader)))
            .unwrap_or_default();
        return Err(format!(
            "no {}{for_loader} matching {query:?} was found in the mod catalog",
            kind.label()
        ));
    };
    let mut files = match game_version {
        Some(game_version) => catalog.get_all_versions(hit, game_version).await,
        None => catalog.get_versions(hit).await,
    };
    if files.is_empty() {
        return Err(format!(
            "'{}' ({}) has no downloadable versions",
            hit.title, hit.source
        ));
    }
    if let Some(want) = version.map(str::trim).filter(|v| !v.is_empty()) {
        let newest: Vec<String> = files
            .iter()
            .take(5)
            .map(|file| file.version_number.clone())
            .collect();
        files.retain(|file| file.version_number.eq_ignore_ascii_case(want));
        if files.is_empty() {
            return Err(format!(
                "version {want:?} of '{}' was not found (newest available: {})",
                hit.title,
                newest.join(", ")
            ));
        }
    }
    Ok(Pick {
        hit: hit.clone(),
        files,
    })
}

/// Resolve a free-text query to one installable version file via the
/// catalog: search (best match) → the project's version list → the
/// requested exact version, or the newest compatible one.
async fn resolve_catalog_file(
    state: &ActionState,
    query: &str,
    game_version: Option<&str>,
    loader: Option<&str>,
    kind: CatalogKind,
    version: Option<&str>,
) -> Result<CatalogVersionFile, String> {
    let pick = find_pick(state, query, game_version, loader, kind, version).await?;
    let exact = version.is_some_and(|version| !version.trim().is_empty());
    let file = match exact {
        true => pick.files.first(),
        false => pick_version(&pick.files, game_version),
    };
    file.cloned()
        .ok_or_else(|| format!("no installable version found for '{query}'"))
}

/// The files of the requested mods, and the loader that runs them all
/// unless the user chose one.
async fn resolve_mods(
    state: &ActionState,
    mods: &[ModSpec],
    mc_version: &str,
    choice: Option<LoaderChoice>,
) -> Result<(Option<Loader>, Vec<CatalogVersionFile>), String> {
    let chosen = choice.and_then(LoaderChoice::loader);
    if mods.is_empty() {
        return Ok((chosen, Vec::new()));
    }
    let mut picks = Vec::new();
    let mut missing = Vec::new();
    for spec in mods {
        let query = spec.query.trim();
        if query.is_empty() {
            missing.push("(an empty mod query)".to_string());
            continue;
        }
        let pick = find_pick(
            state,
            query,
            Some(mc_version),
            chosen.map(Loader::id),
            CatalogKind::Mod,
            spec.version.as_deref(),
        );
        match pick.await {
            Ok(pick) => picks.push(pick),
            Err(reason) => missing.push(format!("'{query}': {reason}")),
        }
    }
    if !missing.is_empty() {
        return Err(format!(
            "the following mods could not be found, so nothing was installed: {}",
            missing.join("; ")
        ));
    }
    let loader = match choice {
        Some(_) => chosen,
        None => match compat::fit(&picks, mc_version, None) {
            Fit::Runs(loader) | Fit::Switch { to: loader, .. } => Some(loader),
            Fit::Conflict { message, other } => {
                let hint = other.map(|(version, loader)| {
                    format!(
                        " All of them run on Minecraft {version} with {}.",
                        loader.label()
                    )
                });
                return Err(message + &hint.unwrap_or_default());
            }
        },
    };
    let files = picks.iter().map(|pick| {
        let file = pick.file_for(mc_version, loader);
        file.or(pick.files.first()).cloned()
    });
    Ok((loader, files.flatten().collect()))
}

/// How many older Minecraft versions [`resolve_mods_on_newest`] tries.
const OLDER_VERSION_TRIES: usize = 3;

/// `Err` when the asked-for loader does not exist for `version`.
fn loader_runs_on(choice: Option<LoaderChoice>, version: &str) -> Result<(), ActionError> {
    match choice.and_then(LoaderChoice::loader) {
        Some(loader) if !loader.runs_on(version) => Err(ActionError::InvalidArguments {
            action: "create_installation".to_string(),
            reason: format!(
                "{} is not available for Minecraft {version}",
                loader.label()
            ),
        }),
        _ => Ok(()),
    }
}

/// [`resolve_mods`] on the newest Minecraft version the mods run on: the
/// `latest` release, else the newest of the versions their catalog entries
/// list. `Err` says what each mod supports, so the user can choose.
async fn resolve_mods_on_newest(
    state: &ActionState,
    mods: &[ModSpec],
    latest: &str,
    choice: Option<LoaderChoice>,
) -> Result<(String, Option<Loader>, Vec<CatalogVersionFile>), String> {
    let chosen = choice.and_then(LoaderChoice::loader);
    let runs = |version: &str| chosen.is_none_or(|loader| loader.runs_on(version));
    let mut reason = None;
    if runs(latest) {
        match resolve_mods(state, mods, latest, choice).await {
            Ok((loader, files)) => return Ok((latest.to_string(), loader, files)),
            Err(err) => reason = Some(err),
        }
    }
    let candidates = shared_versions(state, mods, latest, chosen).await;
    for version in candidates
        .iter()
        .filter(|version| runs(version))
        .take(OLDER_VERSION_TRIES)
    {
        if let Ok((loader, files)) = resolve_mods(state, mods, version, choice).await {
            return Ok((version.clone(), loader, files));
        }
    }
    let reason = reason.unwrap_or_else(|| {
        format!(
            "{} is not available for Minecraft {latest}",
            chosen.map_or("the mod loader", Loader::label)
        )
    });
    Err(format!(
        "{reason}. No Minecraft version was found that runs all of them together; ask the user \
         which Minecraft version to use or which mods to leave out"
    ))
}

/// The Minecraft releases older than `latest` that every mod's catalog
/// entry lists, newest first. A mod without a listing does not narrow them.
async fn shared_versions(
    state: &ActionState,
    mods: &[ModSpec],
    latest: &str,
    loader: Option<Loader>,
) -> Vec<String> {
    let catalog = state.catalog.clone().with_loader(loader.map(Loader::id));
    let mut shared: Option<Vec<String>> = None;
    for spec in mods {
        let query = spec.query.trim();
        let search = catalog.search(query, Some(latest), CatalogKind::Mod).await;
        let hit =
            best_match(&search.hits, query).or_else(|| best_match(&search.other_versions, query));
        let Some(hit) = hit.filter(|hit| !hit.game_versions.is_empty()) else {
            continue;
        };
        let listed = &hit.game_versions;
        shared = Some(match shared {
            None => listed.clone(),
            Some(versions) => versions
                .into_iter()
                .filter(|v| listed.contains(v))
                .collect(),
        });
    }
    let mut versions: Vec<(Vec<u32>, String)> = shared
        .unwrap_or_default()
        .into_iter()
        .filter(|version| version != latest)
        .filter_map(|version| Some((release_version_key(&version)?, version)))
        .collect();
    versions.sort();
    versions.dedup();
    versions
        .into_iter()
        .rev()
        .map(|(_, version)| version)
        .collect()
}

/// The best catalog hit for a query: an exact (normalized-title) match
/// when there is one, otherwise the top hit (the merged list is sorted by
/// downloads, descending — the most popular match wins).
fn best_match<'a>(hits: &'a [CatalogHit], query: &str) -> Option<&'a CatalogHit> {
    let wanted = normalized_title(query);
    hits.iter()
        .find(|h| h.key == wanted)
        .or_else(|| hits.first())
}

/// `create_installation`: resolve the version, create the installation,
/// resolve + download every requested mod (failing the whole action with
/// a listing if any is missing), and — when requested — start the server
/// file provisioning in the background.
async fn create_installation(
    state: &mut ActionState,
    name: String,
    mc_version: Option<String>,
    loader: Option<LoaderChoice>,
    server_enabled: bool,
    mods: Vec<ModSpec>,
) -> Result<ActionResult, ActionError> {
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err(ActionError::InvalidArguments {
            action: "create_installation".to_string(),
            reason: "name must not be empty".to_string(),
        });
    }

    installation::validate_name(&name)?;

    // 1. The Minecraft version and every requested mod, resolved BEFORE
    //    creating or downloading anything, so a missing mod fails the whole
    //    action with a complete listing. Without a version: the latest
    //    release, else the newest one all the mods run on.
    let failed = |details| ActionError::CreateFailed {
        name: name.clone(),
        details,
    };
    let explicit = mc_version
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string);
    let (version, loader, resolved) = match explicit {
        Some(version) => {
            loader_runs_on(loader, &version)?;
            let (loader, resolved) = resolve_mods(state, &mods, &version, loader)
                .await
                .map_err(failed)?;
            (version, loader, resolved)
        }
        None => {
            let latest = MojangClient::new(&state.data_dir)
                .latest_release()
                .await
                .map_err(|e| ActionError::LatestVersion(e.to_string()))?;
            if mods.is_empty() {
                loader_runs_on(loader, &latest)?;
            }
            resolve_mods_on_newest(state, &mods, &latest, loader)
                .await
                .map_err(failed)?
        }
    };

    // 3. The registry entry (name collisions get a -2, -3, ... suffix).
    let mut created: Installation =
        installation::create_installation(&state.data_dir, &name, &version, server_enabled)?;
    if let Some(loader) = loader {
        created.loader = Some(loader.into());
        installation::save_installation(&state.data_dir, &mut created)?;
    }
    let final_name = created.name.clone();

    // 3a. Back the fresh installation up right away (fire-and-forget): with
    //     backups enabled this is the "backed up at least once" guarantee,
    //     independent of how long the mod downloads take.
    state.request_auto_backup(&final_name);

    // 3b. Everything those mods need, installed before them.
    let required = find_required_mods(
        &state.catalog.clone().with_loader(created.active_loader()),
        Some(&version),
        &resolved,
        &[],
    )
    .await;

    // 4. Download + install the mods (blocking pool; completes before the
    //    action returns — the LLM expects the outcome).
    let fetcher = Arc::clone(&state.fetcher);
    let data_dir = state.data_dir.clone();
    let install_name = final_name.clone();
    let files = [required.files, resolved].concat();
    let install_outcome = tokio::task::spawn_blocking(move || {
        let mut installed: Vec<ModEntry> = Vec::new();
        for file in &files {
            let result = mod_install::add_mod(
                &data_dir,
                &install_name,
                file.mod_entry(),
                &file.download_url,
                file.sha512,
                |u, dest| fetch_file(&*fetcher, u, dest),
            );
            match result {
                Ok(result) => installed.push(result.entry),
                Err(err) => {
                    return Err((
                        installed,
                        file.project_name.clone(),
                        file.file_name.clone(),
                        err.to_string(),
                    ))
                }
            }
        }
        Ok(installed)
    })
    .await
    .map_err(|e| {
        ActionError::Message(format!("the mod download task stopped unexpectedly: {e}"))
    })?;
    let installed: Vec<ModEntry> = match install_outcome {
        Ok(installed) => installed,
        Err((installed, project, file, reason)) => {
            // The installation (with the mods that made it) is kept and
            // retryable, like the wizard's create job — back it up so the
            // partial state is not lost either.
            state.request_auto_backup(&final_name);
            let done = mod_list(&installed);
            let details = if done.is_empty() {
                format!("adding {project} ({file}) failed: {reason}")
            } else {
                format!(
                    "adding {project} ({file}) failed after installing {done} — the installation is kept, fix the problem and add the mod again: {reason}"
                )
            };
            return Err(ActionError::CreateFailed {
                name: final_name,
                details,
            });
        }
    };

    // 5. Server files: provisioned in the background (the jar download is
    //    long; the LLM only needs the installation to exist). Skipped when
    //    the same installation is already being provisioned (a chat turn
    //    starts with a fresh ActionState, so the guard seeds from the UI).
    let mut server_note = String::new();
    if server_enabled {
        if state.server_provisioning.as_deref() == Some(final_name.as_str()) {
            server_note = " The dedicated server is enabled; its files are already downloading in the background."
                .to_string();
        } else {
            provision_in_background(state, &created);
            server_note = " The dedicated server is enabled; its files download in the background."
                .to_string();
        }
    }

    // 6. Automatic backup of the finished installation (fire-and-forget;
    //    normally throttled by the step-3a backup, but it covers installs
    //    whose mod downloads outlast the ten-minute window).
    state.request_auto_backup(&final_name);

    // 7. The summary.
    let mods_summary = mod_list(&installed);
    let missing_note = missing_required_note(&required.unresolvable);
    let described = match created.active_loader() {
        Some(loader) => format!("{version}, {}", loader_label(loader)),
        None => version.clone(),
    };
    let summary = if installed.is_empty() {
        format!("Created installation '{final_name}' ({described}).{server_note}")
    } else {
        format!(
            "Created installation '{final_name}' ({described}) with {} mods: {mods_summary}.{missing_note}{}{server_note}",
            installed.len(),
            vanilla_mods_note(&created, None)
        )
    };
    Ok(ActionResult {
        summary,
        data: Some(serde_json::json!({
            "name": final_name,
            "mcVersion": version,
            "loader": created.active_loader(),
            "serverEnabled": server_enabled,
            "mods": installed.iter().map(|e| serde_json::json!({
                "projectName": e.project_name,
                "versionNumber": e.version_number,
                "file": e.file,
            })).collect::<Vec<_>>(),
        })),
    })
}

fn list_installations(state: &ActionState) -> Result<ActionResult, ActionError> {
    let list = installation::list_installations(&state.data_dir)?;
    let data: Vec<serde_json::Value> = list
        .iter()
        .map(|i| {
            serde_json::json!({
                "name": i.name,
                "mcVersion": i.mc_version,
                "loader": i.active_loader(),
                "serverEnabled": i.server.enabled,
                "mods": i.mods.len(),
                "resourcepacks": i.resourcepacks.len(),
                "selected": state.selected_installation.as_deref() == Some(i.name.as_str()),
            })
        })
        .collect();
    let summary = if list.is_empty() {
        "No installations yet — use create_installation to make one.".to_string()
    } else {
        let names = list
            .iter()
            .map(|i| format!("'{}' ({})", i.name, i.mc_version))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "Found {} installation{}: {}.",
            list.len(),
            if list.len() == 1 { "" } else { "s" },
            names
        )
    };
    Ok(ActionResult {
        summary,
        data: Some(serde_json::json!(data)),
    })
}

fn select_installation(state: &mut ActionState, name: String) -> Result<ActionResult, ActionError> {
    let name = name.trim().to_string();
    let installation = installation::load_installation(&state.data_dir, &name)?;
    state.selected_installation = Some(installation.name.clone());
    persist_selection(&state.data_dir, Some(installation.name.as_str()));
    Ok(ActionResult {
        summary: format!(
            "Selected installation '{}' ({}).",
            installation.name, installation.mc_version
        ),
        data: Some(serde_json::json!({
            "name": installation.name,
            "mcVersion": installation.mc_version,
        })),
    })
}

/// Best-effort persistence to `data/ui-state.json` — the same file (and
/// shape) the UI writes; a failed write never fails the action.
fn persist_selection(data_dir: &Path, selected: Option<&str>) {
    let file = serde_json::json!({ "selected_installation": selected });
    let dest = data_dir.join("ui-state.json");
    let tmp = dest.with_file_name(format!("ui-state.json.tmp.{}", std::process::id()));
    if let Err(err) = (|| {
        let json = serde_json::to_string_pretty(&file)? + "\n";
        std::fs::write(&tmp, json)?;
        std::fs::rename(&tmp, &dest)
    })() {
        tracing::warn!(error = %err, "failed to persist the selected installation");
    }
}

async fn search_mods(
    state: &ActionState,
    query: String,
    kind: SearchKind,
) -> Result<ActionResult, ActionError> {
    let catalog_kind = match kind {
        SearchKind::Mod => CatalogKind::Mod,
        SearchKind::ResourcePack => CatalogKind::ResourcePack,
    };
    let query = query.trim().to_string();
    if query.is_empty() {
        return Err(ActionError::InvalidArguments {
            action: "search_mods".to_string(),
            reason: "query must not be empty".to_string(),
        });
    }
    let search = state.catalog.search(&query, None, catalog_kind).await;
    let hits = search.hits;
    let data: Vec<serde_json::Value> = hits
        .iter()
        .map(|h| {
            serde_json::json!({
                "title": h.title,
                "source": h.source,
                "downloads": h.downloads,
                "versionKey": h.version_key,
                "description": h.description,
                "gameVersions": h.game_versions.iter().take(8).collect::<Vec<_>>(),
                "loaders": h.loaders,
            })
        })
        .collect();
    let notice = search.notice.clone();
    let summary = if hits.is_empty() {
        match search.failures.first() {
            Some(failure) => format!(
                "No {} matching '{}' found — {}. Try again shortly.",
                catalog_kind.label(),
                query,
                failure.summary()
            ),
            None => format!("No {} matching '{}' found.", catalog_kind.label(), query),
        }
    } else {
        let label = if hits.len() == 1 {
            catalog_kind
                .label()
                .strip_suffix('s')
                .unwrap_or(catalog_kind.label())
        } else {
            catalog_kind.label()
        };
        let top: Vec<String> = hits.iter().take(5).map(|h| h.title.clone()).collect();
        let more = if hits.len() > 5 {
            format!(" (and {} more)", hits.len() - 5)
        } else {
            String::new()
        };
        format!(
            "Found {} {label} for '{query}': {}{more}.",
            hits.len(),
            top.join(", ")
        )
    };
    let summary = match notice {
        Some(notice) => format!("{summary} Note: {notice}"),
        None => summary,
    };
    Ok(ActionResult {
        summary,
        data: Some(serde_json::json!(data)),
    })
}

async fn add_mod(
    state: &mut ActionState,
    installation: String,
    query: String,
    version: Option<String>,
) -> Result<ActionResult, ActionError> {
    let installation = installation.trim().to_string();
    let query = query.trim().to_string();
    if query.is_empty() {
        return Err(ActionError::InvalidArguments {
            action: "add_mod".to_string(),
            reason: "query must not be empty".to_string(),
        });
    }
    let inst = installation::load_installation(&state.data_dir, &installation)?;

    // Idempotency: already installed at that exact version?
    if let Some(want) = version.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
        if let Some(existing) = inst.mods.iter().find(|m| {
            m.project_name.eq_ignore_ascii_case(&query)
                && m.version_number.eq_ignore_ascii_case(want)
        }) {
            return Ok(ActionResult {
                summary: format!(
                    "{} is already at {want} in '{}'.",
                    existing.project_name, inst.name
                ),
                data: Some(serde_json::json!({ "entry": mod_entry_json(existing) })),
            });
        }
    }

    // Without a loader, take the file for the one the mod would run on.
    let loader = match inst.active_loader() {
        Some(active) => Loader::from_id(active),
        None => {
            let (game, want) = (Some(inst.mc_version.as_str()), version.as_deref());
            let pick = find_pick(state, &query, game, None, CatalogKind::Mod, want).await;
            pick.ok()
                .and_then(|pick| match compat::fit(&[pick], &inst.mc_version, None) {
                    Fit::Runs(loader) => Some(loader),
                    _ => None,
                })
        }
    };
    let file = resolve_catalog_file(
        state,
        &query,
        Some(inst.mc_version.as_str()),
        loader.map(Loader::id),
        CatalogKind::Mod,
        version.as_deref(),
    )
    .await
    .map_err(|reason| {
        ActionError::Message(format!(
            "could not add mod {query:?} to '{}': {reason}",
            inst.name
        ))
    })?;
    if let Some(existing) = installed_copy(&state.data_dir, &inst, &file.mod_entry()) {
        let (name, version) = (&existing.project_name, &existing.version_number);
        if *version != file.version_number {
            return Err(ActionError::Message(format!(
                "{name} {version} is installed in '{}' already; update_mod can change its version",
                inst.name
            )));
        }
        return Ok(ActionResult {
            summary: format!("{name} is already at {version} in '{}'.", inst.name),
            data: Some(serde_json::json!({ "entry": mod_entry_json(existing) })),
        });
    }
    let installed = install_with_required(state, &inst, loader, file.mod_entry(), &file).await?;
    let result = &installed.result;
    let summary = if result.upgraded {
        format!(
            "Upgraded {} in '{}' to {}.",
            result.entry.project_name, inst.name, result.entry.version_number
        )
    } else {
        format!(
            "Added {} {} to '{}'.",
            result.entry.project_name, result.entry.version_number, inst.name
        )
    };
    Ok(ActionResult {
        summary: summary + &installed.note + &vanilla_mods_note(&inst, loader),
        data: Some(installed.json()),
    })
}

fn remove_mod(
    state: &ActionState,
    installation: String,
    mod_name: String,
) -> Result<ActionResult, ActionError> {
    let installation = installation.trim().to_string();
    let mod_name = mod_name.trim().to_string();
    let removed = mod_install::remove_mod(&state.data_dir, &installation, &mod_name)?;
    // The removal changed the manifest: the (throttled) automatic backup
    // follows.
    state.request_auto_backup(&installation);
    let summary = if removed.len() == 1 {
        format!(
            "Removed {} {} from '{}'.",
            removed[0].project_name, removed[0].version_number, installation
        )
    } else {
        let list = mod_list(&removed);
        format!(
            "Removed {list} from '{installation}' ({} entries).",
            removed.len()
        )
    };
    Ok(ActionResult {
        summary,
        data: Some(serde_json::json!({
            "removed": removed.iter().map(mod_entry_json).collect::<Vec<_>>(),
        })),
    })
}

async fn update_mod(
    state: &mut ActionState,
    installation: String,
    mod_name: String,
    version: Option<String>,
) -> Result<ActionResult, ActionError> {
    let installation = installation.trim().to_string();
    let mod_name = mod_name.trim().to_string();
    let want = version.as_deref().map(str::trim).filter(|v| !v.is_empty());

    ensure_idle(state, &installation)?;
    let inst = installation::load_installation(&state.data_dir, &installation)?;
    let Some(pos) = inst
        .mods
        .iter()
        .position(|m| m.project_name.eq_ignore_ascii_case(&mod_name))
    else {
        return Err(ModInstallError::ModNotFound {
            installation: inst.name.clone(),
            project_name: mod_name,
        }
        .into());
    };
    let from_version = inst.mods[pos].version_number.clone();
    let project = inst.mods[pos].project_name.clone();

    if let Some(target) = want {
        if inst.mods[pos].version_number.eq_ignore_ascii_case(target) {
            return Ok(ActionResult {
                summary: format!("{project} is already at {target} in '{}'.", inst.name),
                data: Some(serde_json::json!({ "entry": mod_entry_json(&inst.mods[pos]) })),
            });
        }
        // An exact version: resolve it from the catalog.
        let file = resolve_catalog_file(
            state,
            &project,
            Some(inst.mc_version.as_str()),
            inst.active_loader(),
            CatalogKind::Mod,
            Some(target),
        )
        .await
        .map_err(|reason| {
            ActionError::Message(format!(
                "could not update {project} in '{}': {reason}",
                inst.name
            ))
        })?;
        let installed = inst.mods[pos].clone();
        return update_with_required(state, &inst, ModUpdate { installed, file }).await;
    }

    // No version: the UI's update flow — ask the mod's source for the
    // newest compatible version.
    let reports = mod_install::check_outdated_with(&inst, &*state.latest_version_source).await;
    let Some(report) = reports
        .iter()
        .find(|r| r.entry.project_name.eq_ignore_ascii_case(&mod_name))
    else {
        return Err(ActionError::Message(format!(
            "internal error: no update report for {project} in '{}'",
            inst.name
        )));
    };
    match report.status {
        UpdateStatus::UpToDate => Ok(ActionResult {
            summary: format!(
                "{} in '{}' is already up to date ({from_version}).",
                project, inst.name
            ),
            data: None,
        }),
        UpdateStatus::Unknown => Err(ActionError::Message(format!(
            "cannot determine updates for {project} in '{}': its source cannot be queried (a local mod, or a missing CurseForge API key).",
            inst.name
        ))),
        UpdateStatus::Outdated => {
            let update = ModUpdate::from_report(report).ok_or_else(|| {
                ActionError::Message(format!(
                    "cannot update {project} in '{}': no downloadable latest version",
                    inst.name
                ))
            })?;
            update_with_required(state, &inst, update).await
        }
    }
}

/// Carry out `update` and what it takes; a restore point is saved first.
async fn update_with_required(
    state: &mut ActionState,
    inst: &Installation,
    update: ModUpdate,
) -> Result<ActionResult, ActionError> {
    let catalog = state.catalog.clone().with_loader(inst.active_loader());
    let source = Arc::clone(&state.latest_version_source);
    let plan = mod_update::plan_updates(inst, vec![update], &catalog, &*source).await;
    let fetcher = Arc::clone(&state.fetcher);
    let (data_dir, name) = (state.data_dir.clone(), inst.name.clone());
    let applied = tokio::task::spawn_blocking(move || {
        let fetch = |url: &str, to: &Path| fetch_file(&*fetcher, url, to);
        mod_update::apply_updates(&data_dir, &name, plan, fetch)
    })
    .await
    .map_err(|err| ActionError::Message(format!("the task stopped unexpectedly: {err}")))?
    .map_err(|err| ActionError::Message(format!("'{}': {}", inst.name, err.explain())))?;
    state.request_auto_backup(&inst.name);
    Ok(ActionResult {
        summary: applied.summary(),
        data: Some(serde_json::json!({
            "mods": applied.installation.mods.iter().map(mod_entry_json).collect::<Vec<_>>(),
            "restorePoint": applied.restore_point.id,
        })),
    })
}

async fn add_resource_pack(
    state: &mut ActionState,
    installation: String,
    query: String,
    version: Option<String>,
) -> Result<ActionResult, ActionError> {
    let installation = installation.trim().to_string();
    let query = query.trim().to_string();
    if query.is_empty() {
        return Err(ActionError::InvalidArguments {
            action: "add_resource_pack".to_string(),
            reason: "query must not be empty".to_string(),
        });
    }
    let inst = installation::load_installation(&state.data_dir, &installation)?;
    let file = resolve_catalog_file(
        state,
        &query,
        Some(inst.mc_version.as_str()),
        None,
        CatalogKind::ResourcePack,
        version.as_deref(),
    )
    .await
    .map_err(|reason| {
        ActionError::Message(format!(
            "could not add resource pack {query:?} to '{}': {reason}",
            inst.name
        ))
    })?;
    let result = install_pack_file(state, &inst.name, file.pack_entry(), &file).await?;
    // The pack install changed the manifest: the (throttled) automatic
    // backup follows.
    state.request_auto_backup(&inst.name);
    let summary = if result.upgraded {
        format!(
            "Replaced resource pack '{}' in '{}' ({}).",
            result.entry.name, inst.name, result.entry.file
        )
    } else {
        format!(
            "Added resource pack '{}' to '{}' (enabled at launch).",
            result.entry.name, inst.name
        )
    };
    Ok(ActionResult {
        summary,
        data: Some(serde_json::json!({
            "pack": pack_entry_json(&result.entry),
            "warnings": result.warnings,
        })),
    })
}

fn play(
    state: &mut ActionState,
    installation: Option<String>,
) -> Result<ActionResult, ActionError> {
    let name = resolve_installation(state, installation)?;
    if state.play_active.as_deref() == Some(name.as_str()) {
        return Ok(ActionResult {
            summary: format!("Installation '{name}' is already running."),
            data: None,
        });
    }
    if let Some(other) = state.play_active.clone() {
        return Err(ActionError::Message(format!(
            "installation '{other}' is already running — wait for it to exit (or stop it) first"
        )));
    }
    let installation_obj = installation::load_installation(&state.data_dir, &name)?;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    state.client_rx = Some(rx);
    state.play_active = Some(name.clone());
    let data_dir = state.data_dir.clone();
    // The full Play flow (client files, Java, spawn, output pumping) runs
    // in the background, exactly like the UI's Play button.
    state
        .runtime
        .spawn(launcher::run_client(data_dir, installation_obj, tx));
    let log = launcher::client_log_path(&state.data_dir, &name);
    Ok(ActionResult {
        summary: format!(
            "Launching '{name}' in the background — client files are checked, then the game starts."
        ),
        data: Some(serde_json::json!({
            "installation": name,
            "log": log.display().to_string(),
        })),
    })
}

fn start_server(
    state: &mut ActionState,
    installation: Option<String>,
) -> Result<ActionResult, ActionError> {
    let name = resolve_installation(state, installation)?;
    let (status, running) = match state.server_manager.try_lock() {
        Ok(guard) => (
            guard.status(),
            guard.running_installation().map(str::to_string),
        ),
        Err(_) => {
            return Err(ActionError::Message(
                "a server start is already in progress — try again in a moment".to_string(),
            ))
        }
    };
    if status.is_active() {
        let running = running.unwrap_or_default();
        if running == name {
            return Ok(ActionResult {
                summary: format!("The dedicated server for '{name}' is already running."),
                data: None,
            });
        }
        return Err(ActionError::Message(format!(
            "the dedicated server for '{running}' is already running — stop it first (only one server can run at a time)"
        )));
    }

    let installation_obj = installation::load_installation(&state.data_dir, &name)?;
    if !installation_obj.server.enabled {
        return Err(ActionError::Message(format!(
            "the dedicated server is not enabled for '{name}' — enable it first (Server tab, or ask to set it up)"
        )));
    }
    let port = server_files::configured_port(&installation_obj);
    let manager = Arc::clone(&state.server_manager);
    let (tx, rx) = std::sync::mpsc::channel();
    state.server_start_rx = Some(std::sync::Mutex::new(rx));
    let start_name = name.clone();
    // The start (auto-provisioning, EULA, properties, spawn) runs in the
    // background, exactly like the UI's Start button; its result arrives
    // through `server_start_rx`.
    state.runtime.spawn(async move {
        let result = manager
            .lock()
            .await
            .start(&installation_obj)
            .await
            .map(|console_rx| (start_name.clone(), console_rx))
            .map_err(|err| (start_name, err.to_string()));
        let _ = tx.send(result);
    });
    Ok(ActionResult {
        summary: format!(
            "Starting the dedicated server for '{name}' (port {port}) in the background."
        ),
        data: Some(serde_json::json!({ "installation": name, "port": port })),
    })
}

fn stop_server(
    state: &mut ActionState,
    installation: Option<String>,
) -> Result<ActionResult, ActionError> {
    let guard = state.server_manager.try_lock().map_err(|_| {
        ActionError::Message(
            "a server start is already in progress — try again in a moment".to_string(),
        )
    })?;
    if !guard.status().is_active() {
        return Err(ActionError::Message(
            "no dedicated server is running".to_string(),
        ));
    }
    let running = guard
        .running_installation()
        .map(str::to_string)
        .unwrap_or_default();
    if let Some(want) = installation
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty())
    {
        if want != running {
            return Err(ActionError::Message(format!(
                "the running server belongs to '{running}', not '{want}'"
            )));
        }
    }
    guard.stop()?;
    Ok(ActionResult {
        summary: format!(
            "Stopping the dedicated server for '{running}' (graceful; it is killed if it does not exit in time)."
        ),
        data: Some(serde_json::json!({ "installation": running })),
    })
}

fn backup_installation(
    state: &ActionState,
    installation: Option<String>,
) -> Result<ActionResult, ActionError> {
    let name = resolve_installation(state, installation)?;
    let info = backup::backup_installation(&state.data_dir, &name)?;
    let files = info.files.len();
    Ok(ActionResult {
        summary: format!(
            "Backed up '{}' ({} file{}) to {}.",
            info.installation,
            files,
            if files == 1 { "" } else { "s" },
            info.rel_dir()
        ),
        data: Some(serde_json::json!({
            "installation": info.installation,
            "dir": info.dir.display().to_string(),
            "files": info.files,
        })),
    })
}

fn backup_all(state: &ActionState) -> Result<ActionResult, ActionError> {
    let infos = backup::backup_all(&state.data_dir)?;
    if infos.is_empty() {
        return Ok(ActionResult {
            summary: "No installations to back up.".to_string(),
            data: Some(serde_json::json!([])),
        });
    }
    let files: usize = infos.iter().map(|i| i.files.len()).sum();
    let names = infos
        .iter()
        .map(|i| format!("'{}'", i.installation))
        .collect::<Vec<_>>()
        .join(", ");
    Ok(ActionResult {
        summary: format!(
            "Backed up {} installation{} ({} files) to data/backups/: {}.",
            infos.len(),
            if infos.len() == 1 { "" } else { "s" },
            files,
            names
        ),
        data: Some(serde_json::json!({
            "backups": infos.iter().map(|i| serde_json::json!({
                "installation": i.installation,
                "dir": i.rel_dir(),
                "files": i.files,
            })).collect::<Vec<_>>(),
        })),
    })
}

/// Installation name -> the managed Java major it runs on.
fn installations_by_java(state: &ActionState) -> Vec<(String, u32)> {
    installation::list_installations(&state.data_dir)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|inst| {
            let required = cached_required_java(&state.data_dir, &inst.mc_version)?;
            Some((inst.name, java::managed_major(required)))
        })
        .collect()
}

/// The Java major a Minecraft version needs, from the cached version JSON.
fn cached_required_java(data_dir: &std::path::Path, version: &str) -> Option<u32> {
    let path = data_dir
        .join(crate::core::mojang::CACHE_DIR)
        .join("versions")
        .join(format!("{version}.json"));
    let text = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let major = value.get("javaVersion")?.get("majorVersion")?.as_u64()?;
    u32::try_from(major).ok()
}

fn list_java_runtimes(state: &ActionState) -> Result<ActionResult, ActionError> {
    let users = installations_by_java(state);
    let runtimes = java::JavaManager::new(&state.data_dir).list_runtimes();
    let rows: Vec<serde_json::Value> = runtimes
        .iter()
        .map(|r| {
            let used_by: Vec<&str> = users
                .iter()
                .filter(|(_, major)| *major == r.major)
                .map(|(name, _)| name.as_str())
                .collect();
            serde_json::json!({
                "major": r.major,
                "version": r.version,
                "image_type": r.image_type,
                "size_mb": r.size_bytes() / 1_000_000,
                "used_by": used_by,
                "path": r.java.display().to_string(),
            })
        })
        .collect();
    let summary = if runtimes.is_empty() {
        "No Java runtimes downloaded yet; the right one is downloaded automatically on the first Play or server start.".to_string()
    } else {
        format!(
            "{} Java runtime{}: {}.",
            runtimes.len(),
            if runtimes.len() == 1 { "" } else { "s" },
            runtimes
                .iter()
                .map(java::ManagedRuntime::label)
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    Ok(ActionResult {
        summary,
        data: Some(serde_json::json!({ "runtimes": rows })),
    })
}

/// JSON description of a folder scan (shared by scan + import).
fn scan_json(scan: &import::ImportScan) -> serde_json::Value {
    let categories: Vec<serde_json::Value> = scan
        .categories()
        .into_iter()
        .map(|c| {
            let (files, bytes) = scan.category_totals(c);
            serde_json::json!({
                "id": c,
                "label": c.label(),
                "items": scan.items_in(c).count(),
                "files": files,
                "size": import::format_bytes(bytes),
                "copiedByDefault": scan.category_state(c) != Some(false),
            })
        })
        .collect();
    serde_json::json!({
        "path": scan.root.display().to_string(),
        "kind": scan.kind,
        "launcher": scan.launcher.label(),
        "suggestedName": scan.name,
        "mcVersion": scan.mc_version,
        "versionDetectedFrom": scan.version_source,
        "loader": scan.loader.display(),
        "mods": scan.mods.iter().map(|m| serde_json::json!({
            "name": m.name,
            "version": m.version,
            "file": m.file,
        })).collect::<Vec<_>>(),
        "resourcePacks": scan.resource_packs.iter().map(|p| p.file.clone()).collect::<Vec<_>>(),
        "worlds": scan.worlds.iter().map(|w| w.folder.clone()).collect::<Vec<_>>(),
        "copy": categories,
        "notCopied": scan.skipped,
        "warnings": scan.warnings,
    })
}

async fn scan_minecraft_folder(path: Option<String>) -> Result<ActionResult, ActionError> {
    let path = path
        .map(|p| p.trim().trim_matches('"').to_string())
        .filter(|p| !p.is_empty());
    let Some(path) = path else {
        let found = tokio::task::spawn_blocking(import::find_candidates)
            .await
            .unwrap_or_default();
        let summary = if found.is_empty() {
            "No Minecraft launcher folders were found in their usual places — ask the user for the folder path.".to_string()
        } else {
            format!(
                "Found {} Minecraft folder(s): {}.",
                found.len(),
                found
                    .iter()
                    .map(|c| c.label.as_str())
                    .collect::<Vec<_>>()
                    .join("; ")
            )
        };
        return Ok(ActionResult {
            summary,
            data: Some(serde_json::json!({
                "folders": found.iter().map(|c| serde_json::json!({
                    "path": c.path.display().to_string(),
                    "launcher": c.launcher.label(),
                    "label": c.label,
                })).collect::<Vec<_>>(),
            })),
        });
    };
    let scan_path = PathBuf::from(&path);
    let scan = tokio::task::spawn_blocking(move || import::scan_folder(&scan_path))
        .await
        .map_err(|err| ActionError::Message(format!("the folder scan stopped: {err}")))?
        .map_err(|err| ActionError::Message(err.to_string()))?;
    let summary = format!(
        "{} ({}) — {}, Minecraft {}, {} mods, {} resource packs, {} worlds.",
        scan.kind.label(),
        scan.launcher.label(),
        scan.loader.display(),
        scan.mc_version.as_deref().unwrap_or("version unknown"),
        scan.mods.len(),
        scan.resource_packs.len(),
        scan.worlds.len(),
    );
    Ok(ActionResult {
        summary,
        data: Some(scan_json(&scan)),
    })
}

async fn import_installation(
    state: &mut ActionState,
    path: String,
    name: Option<String>,
    mc_version: Option<String>,
    exclude: Vec<String>,
) -> Result<ActionResult, ActionError> {
    let invalid = |reason: String| ActionError::InvalidArguments {
        action: "import_installation".to_string(),
        reason,
    };
    let path = path.trim().trim_matches('"').to_string();
    if path.is_empty() {
        return Err(invalid("path must not be empty".to_string()));
    }
    let mut excluded = Vec::new();
    for id in &exclude {
        match import::ImportCategory::from_id(id) {
            Some(c) => excluded.push(c),
            None => {
                return Err(invalid(format!(
                    "unknown exclude group '{id}' (use mods, resource_packs, shader_packs, config, worlds, server_files, plugins or screenshots)"
                )))
            }
        }
    }
    let data_dir = state.data_dir.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut scan = import::scan_folder(Path::new(&path))?;
        for c in excluded {
            scan.set_category(c, false);
        }
        let request = import::ImportRequest {
            name: name
                .map(|n| n.trim().to_string())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| scan.name.clone()),
            mc_version: mc_version
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .or_else(|| scan.mc_version.clone())
                .unwrap_or_default(),
        };
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let (inst, summary) =
            import::import_folder(&data_dir, &scan, &request, &cancel, &mut |_| {})?;
        Ok::<_, import::ImportError>((scan, inst, summary))
    })
    .await
    .map_err(|err| ActionError::Message(format!("the import stopped: {err}")))?;
    let (scan, inst, summary) = result.map_err(|err| ActionError::Message(err.to_string()))?;

    state.selected_installation = Some(inst.name.clone());
    persist_selection(&state.data_dir, Some(inst.name.as_str()));
    let mut text = format!(
        "Imported '{}' (Minecraft {}, {}) from {}: {} mods, {} resource packs, {} worlds, {} files ({}). It is now selected; client files download on the first play.",
        inst.name,
        inst.mc_version,
        scan.loader.display(),
        scan.root.display(),
        summary.mods,
        summary.resource_packs,
        summary.worlds,
        summary.files,
        import::format_bytes(summary.bytes),
    );
    for warning in &scan.warnings {
        text.push(' ');
        text.push_str(warning);
    }
    Ok(ActionResult {
        summary: text,
        data: Some(serde_json::json!({
            "name": inst.name,
            "mcVersion": inst.mc_version,
            "serverEnabled": inst.server.enabled,
            "copied": summary,
            "scan": scan_json(&scan),
        })),
    })
}

fn open_installation_folder(
    state: &ActionState,
    installation: Option<String>,
) -> Result<ActionResult, ActionError> {
    let name = resolve_installation(state, installation)?;
    // Loading validates the name (clear "not found" error for typos).
    let inst = installation::load_installation(&state.data_dir, &name)?;
    let dir = crate::core::file_manager::display_path(&inst.dir(&state.data_dir));
    (state.folder_opener)(&dir).map_err(|err| {
        ActionError::Message(format!(
            "Could not open the folder of '{}' ({}): {err}",
            inst.name,
            dir.display()
        ))
    })?;
    Ok(ActionResult {
        summary: format!(
            "Opened the folder of '{}' in the file manager: {}",
            inst.name,
            dir.display()
        ),
        data: Some(serde_json::json!({
            "installation": inst.name,
            "path": dir.display().to_string(),
        })),
    })
}

fn remove_java_runtime(state: &ActionState, major: u32) -> Result<ActionResult, ActionError> {
    let manager = java::JavaManager::new(&state.data_dir);
    if manager.managed_java(major).is_none() {
        let have: Vec<String> = manager
            .installed_runtimes()
            .iter()
            .map(|(m, _)| m.to_string())
            .collect();
        return Err(ActionError::Message(format!(
            "Java {major} is not installed (installed: {}).",
            if have.is_empty() {
                "none".to_string()
            } else {
                have.join(", ")
            }
        )));
    }
    manager
        .remove_runtime(major)
        .map_err(|err| ActionError::Message(format!("Could not remove Java {major}: {err}")))?;
    let users: Vec<String> = installations_by_java(state)
        .into_iter()
        .filter(|(_, m)| *m == major)
        .map(|(name, _)| name)
        .collect();
    let summary = if users.is_empty() {
        format!("Removed Java {major}.")
    } else {
        format!(
            "Removed Java {major}; it is downloaded again when {} starts.",
            users.join(", ")
        )
    };
    Ok(ActionResult {
        summary,
        data: None,
    })
}

fn get_settings(state: &ActionState) -> Result<ActionResult, ActionError> {
    let s = &state.settings;
    let data = serde_json::json!({
        "llm": {
            "base_url": s.llm.base_url,
            "model": s.llm.model,
            "api_key": mask_api_key(s.llm.api_key.as_deref()),
        },
        "curseforge_api_key": mask_api_key(s.curseforge_api_key.as_deref()),
        "auto_java_download": s.auto_java_download,
        "backups": { "enabled": s.backups.enabled },
        "holiday_theme": s.holiday_theme.as_str(),
        "data_dir": state.data_dir.display().to_string(),
    });
    let summary = format!(
        "Settings: LLM {} (model {}, api key {}); CurseForge key {}; auto Java download {}; installation backups {}; Christmas theme {}.",
        s.llm.base_url,
        s.llm.model,
        key_state(s.llm.api_key.as_deref()),
        key_state(s.curseforge_api_key.as_deref()),
        s.auto_java_download,
        if s.backups.enabled { "enabled" } else { "disabled" },
        s.holiday_theme.as_str(),
    );
    Ok(ActionResult {
        summary,
        data: Some(data),
    })
}

fn set_setting(
    state: &mut ActionState,
    key: SettingKey,
    value: String,
) -> Result<ActionResult, ActionError> {
    let value = value.trim();
    let key_str = key.as_str();
    let (cleared, value_for_summary) = match key {
        SettingKey::LlmBaseUrl => {
            if value.is_empty() {
                return Err(ActionError::InvalidSettingValue {
                    key: key_str.to_string(),
                    reason: "the LLM base URL must not be empty".to_string(),
                });
            }
            state.settings.llm.base_url = value.to_string();
            (false, format!("\"{value}\""))
        }
        SettingKey::LlmModel => {
            if value.is_empty() {
                return Err(ActionError::InvalidSettingValue {
                    key: key_str.to_string(),
                    reason: "the model name must not be empty".to_string(),
                });
            }
            state.settings.llm.model = value.to_string();
            (false, format!("\"{value}\""))
        }
        SettingKey::LlmApiKey => {
            state.settings.llm.api_key = if value.is_empty() {
                None
            } else {
                Some(value.to_string())
            };
            (value.is_empty(), format!("({} chars)", value.len()))
        }
        SettingKey::CurseforgeApiKey => {
            state.settings.curseforge_api_key = if value.is_empty() {
                None
            } else {
                Some(value.to_string())
            };
            (value.is_empty(), format!("({} chars)", value.len()))
        }
        SettingKey::AutoJavaDownload => {
            let enabled = parse_bool(value, key_str)?;
            state.settings.auto_java_download = enabled;
            (false, enabled.to_string())
        }
        SettingKey::BackupsEnabled => {
            let enabled = parse_bool(value, key_str)?;
            state.settings.backups.enabled = enabled;
            (false, enabled.to_string())
        }
        SettingKey::HolidayTheme => {
            let Some(mode) = crate::model::settings::HolidayTheme::parse(value) else {
                return Err(ActionError::InvalidSettingValue {
                    key: key_str.to_string(),
                    reason: format!(
                        "expected auto (on Nov 12 – Jan 1), on or off, got \"{value}\""
                    ),
                });
            };
            state.settings.holiday_theme = mode;
            (false, mode.as_str().to_string())
        }
    };

    state
        .settings
        .save(&state.data_dir)
        .map_err(ActionError::SettingsSave)?;

    let summary = if cleared {
        format!("Cleared {key_str}.")
    } else {
        format!("Set {key_str} to {value_for_summary}.")
    };
    Ok(ActionResult {
        summary,
        data: Some(serde_json::json!({
            "key": key_str,
            // Secrets are never echoed back into the chat.
            "value": if matches!(key, SettingKey::LlmApiKey | SettingKey::CurseforgeApiKey)
                && !cleared
            {
                serde_json::Value::String("<secret>".to_string())
            } else if cleared {
                serde_json::Value::Null
            } else {
                serde_json::Value::String(value.to_string())
            },
        })),
    })
}

fn parse_bool(value: &str, key: &str) -> Result<bool, ActionError> {
    match value.to_ascii_lowercase().as_str() {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(ActionError::InvalidSettingValue {
            key: key.to_string(),
            reason: format!("expected \"true\" or \"false\", got \"{other}\""),
        }),
    }
}

fn delete_installation(state: &mut ActionState, name: String) -> Result<ActionResult, ActionError> {
    let name = name.trim().to_string();
    // Refuse while the installation's server is active (including
    // starting/stopping); a held lock means a start is in flight, and we
    // cannot tell which installation it is for — refuse as well.
    match state.server_manager.try_lock() {
        Ok(guard) => {
            if guard.running_installation() == Some(name.as_str()) {
                return Err(ActionError::Message(format!(
                    "cannot delete '{name}': its dedicated server is running — stop it first"
                )));
            }
        }
        Err(_) => {
            return Err(ActionError::Message(
                "a server start is in progress — try again in a moment".to_string(),
            ))
        }
    }
    if state.play_active.as_deref() == Some(name.as_str()) {
        return Err(ActionError::Message(format!(
            "cannot delete '{name}': its game is still running — let it exit first"
        )));
    }

    let installation = installation::load_installation(&state.data_dir, &name)?;
    let mods = installation.mods.len();
    let packs = installation.resourcepacks.len();
    // The folder moves into a short-lived backup instead of being erased,
    // so a deletion the user did not mean can be undone.
    let backup =
        short_lived::save_by_moving(&state.data_dir, &name, "Before the assistant deleted it")
            .map_err(|err| ActionError::Message(format!("'{name}' was not deleted: {err}")))?;
    if state.selected_installation.as_deref() == Some(name.as_str()) {
        state.selected_installation = None;
        persist_selection(&state.data_dir, None);
    }
    Ok(ActionResult {
        summary: format!(
            "Deleted installation '{name}' ({mods} mods, {packs} resource packs). It is kept as a short-lived backup for {} days and can be restored from Settings > Backups.",
            short_lived::LIFETIME.as_secs() / 86_400
        ),
        data: Some(serde_json::json!({
            "mods": mods,
            "resourcepacks": packs,
            "shortLivedBackup": backup.id,
        })),
    })
}

/// Refuse a change to installation `name` while its game or server runs.
fn ensure_idle(state: &ActionState, name: &str) -> Result<(), ActionError> {
    match state.server_manager.try_lock() {
        Ok(guard) => {
            if guard.running_installation() == Some(name) {
                return Err(ActionError::Message(format!(
                    "cannot change '{name}': its dedicated server is running — stop it first"
                )));
            }
        }
        Err(_) => {
            return Err(ActionError::Message(
                "a server start is in progress — try again in a moment".to_string(),
            ))
        }
    }
    if state.play_active.as_deref() == Some(name) {
        return Err(ActionError::Message(format!(
            "cannot change '{name}': its game is still running — let it exit first"
        )));
    }
    if state.server_provisioning.as_deref() == Some(name) {
        return Err(ActionError::Message(format!(
            "cannot change '{name}' while its server files are downloading — try again in a moment"
        )));
    }
    Ok(())
}

/// Download the server files of `installation`; the result arrives through
/// [`ActionState::server_provision_rx`].
fn provision_in_background(state: &mut ActionState, installation: &Installation) {
    let (data_dir, installation) = (state.data_dir.clone(), installation.clone());
    let (tx, rx) = std::sync::mpsc::channel();
    state.server_provisioning = Some(installation.name.clone());
    state.server_provision_rx = Some(std::sync::Mutex::new(rx));
    state.runtime.spawn(async move {
        let result = server_files::provision_server(&data_dir, &installation)
            .await
            .map(|_| ())
            .map_err(|err| err.to_string());
        let _ = tx.send(result);
    });
}

/// [`provision_in_background`] unless the server is off or ready.
fn provision_if_needed(state: &mut ActionState, installation: &Installation) {
    let status = server_files::server_status(&state.data_dir, installation);
    if installation.server.enabled && !matches!(status, ServerStatus::Ready { .. }) {
        provision_in_background(state, installation);
    }
}

/// The restore point named by `id`, or the newest one.
pub(super) fn pick_restore_point(
    data_dir: &Path,
    name: &str,
    id: Option<&str>,
) -> Result<RestorePoint, ActionError> {
    let points = restore_point::list(data_dir, name)
        .map_err(|err| ActionError::Message(format!("cannot list the restore points: {err}")))?;
    let picked = match id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => points.iter().find(|p| p.id == id),
        None => points.first(),
    };
    picked.cloned().ok_or_else(|| {
        let known: Vec<String> = points
            .iter()
            .map(|p| format!("{} ({}, {} world(s))", p.id, p.reason, p.worlds))
            .collect();
        ActionError::Message(if known.is_empty() {
            format!("'{name}' has no restore points")
        } else {
            format!("no such restore point; '{name}' has: {}", known.join(", "))
        })
    })
}

async fn go_back(
    state: &mut ActionState,
    name: String,
    id: Option<String>,
    worlds: bool,
) -> Result<ActionResult, ActionError> {
    let name = name.trim().to_string();
    ensure_idle(state, &name)?;
    let point = pick_restore_point(&state.data_dir, &name, id.as_deref())?;
    let (data_dir, target, id) = (state.data_dir.clone(), name.clone(), point.id.clone());
    let restored = tokio::task::spawn_blocking(move || {
        restore_point::restore(&data_dir, &target, &id, worlds)
    })
    .await
    .map_err(|err| ActionError::Message(format!("the task stopped unexpectedly: {err}")))?
    .map_err(|err| ActionError::Message(format!("'{name}' did not go back: {err}")))?;
    provision_if_needed(state, &restored.installation);
    state.request_auto_backup(&name);
    Ok(ActionResult {
        summary: format!(
            "'{name}' is back to \"{}\"{}. The state until now is a restore point too, so this can be undone.",
            point.reason,
            match (point.worlds, worlds) {
                (0, _) => String::new(),
                (n, true) => format!(", including {n} world(s)"),
                (_, false) => ", with its worlds unchanged".to_string(),
            }
        ),
        data: Some(serde_json::json!({
            "installation": name,
            "restorePoint": point.id,
            "previousState": restored.previous.id,
        })),
    })
}

/// The problems of installation `name`, looked for in the background.
async fn find_problems(state: &ActionState, name: &str) -> Result<Vec<Problem>, ActionError> {
    let (data_dir, target) = (state.data_dir.clone(), name.to_string());
    tokio::task::spawn_blocking(move || repair::scan(&data_dir, &target))
        .await
        .map_err(|err| ActionError::Message(format!("the scan stopped unexpectedly: {err}")))?
        .map_err(|err| ActionError::Message(format!("'{name}' could not be scanned: {err}")))
}

fn no_problems(name: &str) -> ActionResult {
    ActionResult {
        summary: format!("No problems found with the mods of '{name}'."),
        data: None,
    }
}

fn describe_all(problems: &[Problem]) -> Vec<String> {
    problems.iter().map(Problem::describe).collect()
}

async fn scan_installation(
    state: &ActionState,
    installation: Option<String>,
) -> Result<ActionResult, ActionError> {
    let name = resolve_installation(state, installation)?;
    let problems = find_problems(state, &name).await?;
    if problems.is_empty() {
        return Ok(no_problems(&name));
    }
    let found = describe_all(&problems);
    Ok(ActionResult {
        summary: format!(
            "Found {} problem(s) in '{name}'; nothing was changed yet. repair_installation would \
             do this. {}.",
            found.len(),
            found.join(". ")
        ),
        data: Some(serde_json::json!({ "installation": name, "problems": found })),
    })
}

async fn repair_installation(
    state: &ActionState,
    name: String,
) -> Result<ActionResult, ActionError> {
    let name = name.trim().to_string();
    ensure_idle(state, &name)?;
    let problems = find_problems(state, &name).await?;
    if problems.is_empty() {
        return Ok(no_problems(&name));
    }
    let (data_dir, target) = (state.data_dir.clone(), name.clone());
    let repaired = tokio::task::spawn_blocking(move || repair::apply(&data_dir, &target, problems))
        .await
        .map_err(|err| ActionError::Message(format!("the task stopped unexpectedly: {err}")))?
        .map_err(|err| ActionError::Message(format!("'{name}': {}", err.explain())))?;
    state.request_auto_backup(&name);
    Ok(ActionResult {
        summary: repaired.summary(&name),
        data: Some(serde_json::json!({
            "installation": name,
            "repaired": describe_all(&repaired.problems),
            "restorePoint": repaired.restore_point.id,
        })),
    })
}

async fn add_loader(
    state: &mut ActionState,
    name: String,
    loader: Option<Loader>,
) -> Result<ActionResult, ActionError> {
    let name = name.trim().to_string();
    ensure_idle(state, &name)?;
    let installation = installation::load_installation(&state.data_dir, &name)?;
    let unchanged = |what: &str, err: String| {
        ActionError::Message(format!(
            "{what} was not added to '{name}', and nothing was changed: {err}"
        ))
    };
    let loader = loader
        .or_else(|| loader::best_for_installed(&state.data_dir, &installation))
        .ok_or_else(|| {
            let version = &installation.mc_version;
            unchanged("A mod loader", format!("none runs on Minecraft {version}"))
        })?;
    let added = Loaders::new(&state.data_dir)
        .add_to(&name, loader)
        .await
        .map_err(|err| unchanged(loader.label(), err.to_string()))?;
    provision_if_needed(state, &added.installation);
    state.request_auto_backup(&name);
    Ok(ActionResult {
        summary: added.summary(),
        data: Some(serde_json::json!({
            "installation": name,
            "restorePoint": added.restore_point.id,
            "modsForOtherLoaders": added.other_mods,
        })),
    })
}

fn set_minecraft_version(
    state: &mut ActionState,
    name: String,
    mc_version: String,
) -> Result<ActionResult, ActionError> {
    let name = name.trim().to_string();
    let mc_version = mc_version.trim().to_string();
    ensure_idle(state, &name)?;

    let old = installation::load_installation(&state.data_dir, &name)?.mc_version;
    let switched = installation::set_installation_version(&state.data_dir, &name, &mc_version)?;
    if old == switched.mc_version {
        return Ok(ActionResult {
            summary: format!("'{name}' already uses Minecraft {old}."),
            data: None,
        });
    }
    if let Err(err) = server_files::forget_server_jar(&state.data_dir, &switched) {
        tracing::warn!(installation = %name, error = %err, "could not remove the old server jar");
    }
    let mut notes = String::new();
    if switched.server.enabled {
        provision_in_background(state, &switched);
        notes.push_str(" The server jar for the new version downloads in the background.");
    }
    let picked = switched.mods.len() + switched.resourcepacks.len();
    if picked > 0 {
        notes.push_str(&format!(
            " Its {} mod(s) and {} resource pack(s) were picked for {old} — update them for {}.",
            switched.mods.len(),
            switched.resourcepacks.len(),
            switched.mc_version
        ));
    }
    if crate::mods::catalog::is_downgrade(&old, &switched.mc_version) {
        notes.push_str(" This is an older version: worlds played on the newer one may not load.");
    }
    state.request_auto_backup(&name);
    Ok(ActionResult {
        summary: format!(
            "Switched '{name}' from Minecraft {old} to {}.{notes}",
            switched.mc_version
        ),
        data: Some(serde_json::json!({
            "from": old,
            "to": switched.mc_version,
            "mods": switched.mods.len(),
            "resourcepacks": switched.resourcepacks.len(),
        })),
    })
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn mod_entry_json(entry: &ModEntry) -> serde_json::Value {
    serde_json::json!({
        "projectName": entry.project_name,
        "versionNumber": entry.version_number,
        "file": entry.file,
        "source": entry.source.to_string(),
    })
}

fn pack_entry_json(entry: &PackEntry) -> serde_json::Value {
    serde_json::json!({
        "name": entry.name,
        "file": entry.file,
        "source": entry.source.to_string(),
        "enabled": entry.enabled,
    })
}

/// Mask an API key for the chat: only whether it is set and its length.
fn mask_api_key(key: Option<&str>) -> serde_json::Value {
    match key {
        Some(k) if !k.trim().is_empty() => {
            serde_json::Value::String(format!("<set, {} chars>", k.len()))
        }
        _ => serde_json::Value::Null,
    }
}

fn key_state(key: Option<&str>) -> &'static str {
    match key {
        Some(k) if !k.trim().is_empty() => "set",
        _ => "not set",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::installation::ModSource;
    use crate::mods::catalog::{CatalogSource, LinkedProject};
    use crate::mods::link::{LinkKind, ProjectLink};
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_data_dir() -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("mc-manager-tools-test-{}-{n}", std::process::id()));
        std::fs::create_dir_all(installation::installations_root(&dir)).unwrap();
        dir
    }

    fn cleanup(dir: &Path) {
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A fake catalog source: canned hits (filtered by query substring) and
    /// per-project version files, keyed by the hit's `version_key`.
    struct FakeSource {
        hits: Vec<CatalogHit>,
        versions: HashMap<String, Vec<CatalogVersionFile>>,
    }

    #[async_trait::async_trait]
    impl CatalogSource for FakeSource {
        fn name(&self) -> &'static str {
            "Modrinth"
        }

        async fn search(
            &self,
            query: &str,
            _game_version: Option<&str>,
            _kind: CatalogKind,
        ) -> Vec<CatalogHit> {
            let q = normalized_title(query);
            self.hits
                .iter()
                .filter(|h| q.is_empty() || h.key.contains(&q))
                .cloned()
                .collect()
        }

        /// Like Modrinth, accepts a slug or an id (here the slug in capitals)
        /// and labels the files with what the hit says.
        async fn get_versions(&self, hit: &CatalogHit) -> Vec<CatalogVersionFile> {
            let mut files = self
                .versions
                .get(&hit.version_key.to_lowercase())
                .cloned()
                .unwrap_or_default();
            for file in &mut files {
                file.project_name = hit.title.clone();
                file.source = ModSource::Modrinth {
                    slug: hit.version_key.clone(),
                };
            }
            files
        }

        async fn lookup(
            &self,
            link: &ProjectLink,
            _wanted: CatalogKind,
        ) -> Result<Option<LinkedProject>, String> {
            let slug = link.project.to_lowercase();
            let file = self.versions.get(&slug).and_then(|files| files.first());
            Ok(file.map(|file| LinkedProject {
                kind: LinkKind::Mod,
                hit: fake_hit(&file.project_name, &slug),
            }))
        }
    }

    fn fake_hit(title: &str, slug: &str) -> CatalogHit {
        CatalogHit {
            key: normalized_title(title),
            title: title.to_string(),
            description: "a test mod".to_string(),
            downloads: 1000,
            icon_url: None,
            source: "Modrinth".to_string(),
            version_key: slug.to_string(),
            ..Default::default()
        }
    }

    fn fake_file(title: &str, slug: &str, version: &str, games: &[&str]) -> CatalogVersionFile {
        CatalogVersionFile {
            file_name: format!("{slug}-{version}.jar"),
            download_url: format!("http://fake.test/{slug}-{version}.jar"),
            version_number: version.to_string(),
            display_name: None,
            game_versions: games.iter().map(|g| g.to_string()).collect(),
            loaders: Vec::new(),
            size_bytes: Some(100),
            sha512: None,
            source: ModSource::Modrinth {
                slug: slug.to_string(),
            },
            project_name: title.to_string(),
            dependencies: Vec::new(),
        }
    }

    /// The standard test catalog (Sodium, Lithium, a resource pack) plus the
    /// fake file contents for every version it can hand out.
    fn test_catalog() -> (Catalog, Vec<(&'static str, Vec<u8>)>) {
        let files = vec![
            (
                "http://fake.test/sodium-0.5.9.jar",
                b"sodium-0.5.9-bytes".to_vec(),
            ),
            (
                "http://fake.test/sodium-0.5.8.jar",
                b"sodium-0.5.8-bytes".to_vec(),
            ),
            (
                "http://fake.test/lithium-0.12.2.jar",
                b"lithium-0.12.2-bytes".to_vec(),
            ),
            (
                "http://fake.test/fafula-1.3.0.jar",
                b"fafula-bytes".to_vec(),
            ),
        ];
        let catalog = Catalog::new(vec![Arc::new(FakeSource {
            hits: vec![
                fake_hit("Sodium", "sodium"),
                fake_hit("Lithium", "lithium"),
                fake_hit("Fafula", "fafula"),
            ],
            versions: HashMap::from([
                (
                    "sodium".to_string(),
                    vec![
                        fake_file("Sodium", "sodium", "0.5.9", &["1.21.4"]),
                        fake_file("Sodium", "sodium", "0.5.8", &["1.20.4"]),
                    ],
                ),
                (
                    "lithium".to_string(),
                    vec![fake_file("Lithium", "lithium", "0.12.2", &["1.21.4"])],
                ),
                (
                    "fafula".to_string(),
                    vec![fake_file("Fafula", "fafula", "1.3.0", &["1.21.4"])],
                ),
            ]),
        }) as Arc<dyn CatalogSource>]);
        (catalog, files)
    }

    /// A fake fetcher serving canned bytes per URL; records every URL asked
    /// for (so tests can assert nothing was downloaded).
    struct FakeFetcher {
        files: HashMap<String, Vec<u8>>,
        calls: std::sync::Mutex<Vec<String>>,
    }

    impl FakeFetcher {
        fn new(files: Vec<(&'static str, Vec<u8>)>) -> Self {
            Self {
                files: files.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
                calls: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl FileFetcher for FakeFetcher {
        fn fetch(&self, url: &str, dest: &Path) -> Result<(), String> {
            self.calls.lock().unwrap().push(url.to_string());
            let bytes = self
                .files
                .get(url)
                .cloned()
                .ok_or_else(|| format!("no fake file for {url}"))?;
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(dest, bytes).map_err(|e| e.to_string())
        }
    }

    /// A fake [`LatestVersionSource`] for the `update_mod` tests.
    struct FakeLatestSource {
        /// Project name → the file reported as the newest version.
        versions: HashMap<String, CatalogVersionFile>,
        /// Projects the source can answer for (available but with no
        /// version reports as Unknown, like a CurseForge project without a
        /// version for the game version).
        available: HashSet<String>,
    }

    #[async_trait::async_trait]
    impl LatestVersionSource for FakeLatestSource {
        fn source_available(&self, entry: &ModEntry) -> bool {
            self.available.contains(&entry.project_name)
        }

        async fn latest_versions(
            &self,
            entry: &ModEntry,
            _game_version: &str,
        ) -> Vec<CatalogVersionFile> {
            self.versions
                .get(&entry.project_name)
                .cloned()
                .into_iter()
                .collect()
        }
    }

    /// An action state rooted at `data_dir` with a fake catalog, fetcher
    /// and latest-version source (zero network).
    fn test_state(
        data_dir: PathBuf,
        catalog: Catalog,
        fetcher: Arc<dyn FileFetcher>,
    ) -> ActionState {
        ActionState::new(
            data_dir.clone(),
            Settings::default(),
            tokio::runtime::Handle::current(),
            Arc::new(tokio::sync::Mutex::new(ServerManager::new(data_dir))),
        )
        .with_catalog(catalog)
        .with_fetcher(fetcher)
        .with_latest_version_source(Arc::new(FakeLatestSource {
            versions: HashMap::new(),
            available: HashSet::new(),
        }))
    }

    /// Seed the Mojang version-manifest cache with `latest` as the release
    /// (no network for the latest-release default).
    fn seed_latest_release(data_dir: &Path, latest: &str) {
        let cache = data_dir.join(crate::core::mojang::CACHE_DIR);
        std::fs::create_dir_all(&cache).unwrap();
        let manifest = serde_json::json!({
            "latest": { "release": latest, "snapshot": "s" },
            "versions": [{
                "id": latest, "type": "release", "url": "u", "sha1": "x",
                "releaseTime": "t", "time": "t"
            }],
        });
        std::fs::write(cache.join("version_manifest_v2.json"), manifest.to_string()).unwrap();
    }

    const SERVER_TEST_VERSION: &str = "1.21.11";

    /// A hermetic data dir for server tests: cached Mojang JSON (requiring
    /// Java `java_major`), a fake java runtime and a fake shared server jar
    /// — zero network.
    fn hermetic_data_dir(java_major: u32) -> PathBuf {
        let dir = temp_data_dir();
        seed_latest_release(&dir, SERVER_TEST_VERSION);
        let cache = dir.join(crate::core::mojang::CACHE_DIR);
        std::fs::create_dir_all(cache.join("versions")).unwrap();
        let version_json = serde_json::json!({
            "id": SERVER_TEST_VERSION, "type": "release", "assets": "29",
            "assetIndex": { "id": "29", "sha1": "x", "size": 1, "url": "u" },
            "mainClass": "net.minecraft.server.Main",
            "javaVersion": { "majorVersion": java_major },
            "downloads": {},
            "releaseTime": "t", "time": "t",
        });
        std::fs::write(
            cache
                .join("versions")
                .join(format!("{SERVER_TEST_VERSION}.json")),
            version_json.to_string(),
        )
        .unwrap();
        // A fake java runtime: installed_runtimes only needs bin/java.
        let bin = dir
            .join("java")
            .join(java_major.to_string())
            .join("jdk")
            .join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let java = bin.join("java");
        std::fs::write(&java, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&java, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // A fake shared server jar (provisioning needs no network).
        let jar = dir
            .join(server_files::SERVERS_DIR)
            .join(SERVER_TEST_VERSION)
            .join(server_files::SERVER_JAR);
        std::fs::create_dir_all(jar.parent().unwrap()).unwrap();
        std::fs::write(&jar, b"fake-server-jar-bytes").unwrap();
        dir
    }

    /// A server manager whose "server" is a `sh -c` stub (POSIX only).
    #[cfg(not(windows))]
    fn stub_server_manager(data_dir: &Path, script: &str) -> ServerManager {
        let data_dir = data_dir.to_path_buf();
        let script = script.to_string();
        ServerManager::new(data_dir.clone())
            .with_command_builder(Box::new(move |_java, installation: &Installation| {
                Ok(crate::core::server_process::ServerCommand {
                    program: PathBuf::from("/bin/sh"),
                    args: vec!["-c".to_string(), script.clone()],
                    cwd: server_files::installation_server_dir(&data_dir, installation),
                })
            }))
            .with_stop_timeout(Duration::from_millis(500))
    }

    /// Wait until the manager reports `Stopped` (or the deadline passes).
    async fn wait_until_stopped(
        manager: &tokio::sync::Mutex<ServerManager>,
        timeout: Duration,
    ) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if let Ok(guard) = manager.try_lock() {
                if guard.status() == crate::core::server_process::ServerState::Stopped {
                    return true;
                }
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Await a value on a std mpsc receiver WITHOUT blocking the (current-
    /// thread) test runtime — blocking here would starve the very task that
    /// is supposed to send the value.
    async fn recv_std<T>(
        rx: std::sync::mpsc::Receiver<T>,
        what: &str,
        timeout: Duration,
    ) -> Result<T, String> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            match rx.try_recv() {
                Ok(value) => return Ok(value),
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(format!("{what} did not finish within {timeout:?}"));
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    return Err(format!("{what} channel closed without a result"));
                }
            }
        }
    }

    fn create_action(name: &str, mods: Vec<ModSpec>) -> AppAction {
        AppAction::CreateInstallation {
            name: name.to_string(),
            mc_version: Some("1.21.4".to_string()),
            loader: Some(LoaderChoice::NeoForge),
            server_enabled: false,
            mods,
        }
    }

    // -- the required scenarios ----------------------------------------------

    /// CreateInstallation with 2 fake mods creates the directory, the
    /// manifest entries and the mod files (and reports them in the summary).
    #[tokio::test]
    async fn create_installation_with_two_fake_mods() {
        let data_dir = temp_data_dir();
        let (catalog, files) = test_catalog();
        let fetcher = Arc::new(FakeFetcher::new(files));
        let mut state = test_state(data_dir.clone(), catalog, fetcher);

        let result = execute(
            &mut state,
            create_action(
                "Test",
                vec![
                    ModSpec {
                        query: "Sodium".into(),
                        version: None,
                    },
                    ModSpec {
                        query: "Lithium".into(),
                        version: None,
                    },
                ],
            ),
        )
        .await
        .unwrap();

        assert_eq!(
            result.summary,
            "Created installation 'Test' (1.21.4, NeoForge) with 2 mods: Sodium 0.5.9, Lithium 0.12.2."
        );
        // The directory layout (server disabled → no server/ subdir).
        let base = installation::installation_dir(&data_dir, "Test");
        for sub in installation::COMMON_SUBDIRS {
            assert!(base.join(sub).is_dir(), "missing subdirectory {sub}");
        }
        assert!(!base.join(installation::SERVER_SUBDIR).exists());
        // The manifest entries.
        let inst = installation::load_installation(&data_dir, "Test").unwrap();
        assert_eq!(inst.name, "Test");
        assert_eq!(inst.mc_version, "1.21.4");
        assert_eq!(inst.mods.len(), 2);
        assert_eq!(inst.mods[0].project_name, "Sodium");
        assert_eq!(inst.mods[0].version_number, "0.5.9");
        assert_eq!(inst.mods[0].file, "sodium-0.5.9.jar");
        assert_eq!(inst.mods[1].project_name, "Lithium");
        assert_eq!(inst.mods[1].version_number, "0.12.2");
        assert_eq!(
            inst.mods[0].source,
            ModSource::Modrinth {
                slug: "sodium".into()
            }
        );
        // The mod files are on disk with the fake bytes.
        assert_eq!(
            std::fs::read(base.join("mods").join("sodium-0.5.9.jar")).unwrap(),
            b"sodium-0.5.9-bytes"
        );
        assert_eq!(
            std::fs::read(base.join("mods").join("lithium-0.12.2.jar")).unwrap(),
            b"lithium-0.12.2-bytes"
        );
        // The structured payload.
        let data = result.data.unwrap();
        assert_eq!(data["name"], "Test");
        assert_eq!(data["mcVersion"], "1.21.4");
        assert_eq!(data["mods"][0]["projectName"], "Sodium");
        assert_eq!(data["mods"][1]["versionNumber"], "0.12.2");
        // And the installation shows up in the list.
        let list = execute(&mut state, AppAction::ListInstallations)
            .await
            .unwrap();
        assert!(list.summary.contains("'Test' (1.21.4)"), "{}", list.summary);
        cleanup(&data_dir);
    }

    /// A pasted project link the app cannot add is explained to the model
    /// (search_mods summary) instead of a bare "nothing found".
    #[tokio::test]
    async fn search_mods_explains_unusable_project_links() {
        let data_dir = temp_data_dir();
        let (catalog, files) = test_catalog();
        let mut state = test_state(data_dir.clone(), catalog, Arc::new(FakeFetcher::new(files)));
        let result = execute(
            &mut state,
            AppAction::SearchMods {
                query: "https://modrinth.com/modpack/fabulously-optimized".into(),
                kind: SearchKind::Mod,
            },
        )
        .await
        .unwrap();
        assert!(
            result.summary.contains("Note: That link is for a modpack"),
            "{}",
            result.summary
        );
        cleanup(&data_dir);
    }

    /// OpenInstallationFolder opens the (selected or named) installation's
    /// directory via the folder opener and reports its path; unknown names
    /// and opener failures are errors.
    #[tokio::test]
    async fn scan_and_import_minecraft_folder_tools() {
        let data_dir = temp_data_dir();
        let (catalog, files) = test_catalog();
        let mut state = test_state(data_dir.clone(), catalog, Arc::new(FakeFetcher::new(files)));
        // A Fabric game folder with one world and a screenshot.
        let src = data_dir.join("external").join(".minecraft");
        std::fs::create_dir_all(src.join("saves/World/region")).unwrap();
        std::fs::write(src.join("saves/World/level.dat"), "nbt").unwrap();
        std::fs::create_dir_all(src.join("versions/fabric-loader-0.16.5-1.21.1")).unwrap();
        std::fs::write(src.join("options.txt"), "fov:0.5\n").unwrap();
        std::fs::create_dir_all(src.join("screenshots")).unwrap();
        std::fs::write(src.join("screenshots/a.png"), "png").unwrap();

        let action = AppAction::from_tool_call(
            "scan_minecraft_folder",
            &serde_json::json!({"path": src.display().to_string()}).to_string(),
        )
        .unwrap();
        let result = execute(&mut state, action).await.unwrap();
        assert!(
            result.summary.contains("Fabric 0.16.5"),
            "{}",
            result.summary
        );
        let data = result.data.unwrap();
        assert_eq!(data["mcVersion"], "1.21.1");
        assert_eq!(data["kind"], "client");
        assert_eq!(data["worlds"], serde_json::json!(["World"]));

        let err = AppAction::from_tool_call(
            "import_installation",
            &serde_json::json!({"path": src.display().to_string(), "exclude": ["bogus"]})
                .to_string(),
        )
        .unwrap();
        assert!(execute(&mut state, err)
            .await
            .unwrap_err()
            .to_string()
            .contains("bogus"));

        let action = AppAction::from_tool_call(
            "import_installation",
            &serde_json::json!({
                "path": src.display().to_string(),
                "name": "Old Fabric",
                "exclude": ["worlds"],
            })
            .to_string(),
        )
        .unwrap();
        let result = execute(&mut state, action).await.unwrap();
        assert!(
            result.summary.contains("Imported 'Old Fabric'"),
            "{}",
            result.summary
        );
        assert_eq!(state.selected_installation.as_deref(), Some("Old Fabric"));
        let inst = installation::load_installation(&data_dir, "Old Fabric").unwrap();
        assert_eq!(inst.mc_version, "1.21.1");
        assert_eq!(
            inst.loader.as_ref().map(|l| l.kind.as_str()),
            Some("fabric")
        );
        let dir = inst.dir(&data_dir);
        assert!(dir.join("options.txt").is_file());
        assert!(!dir.join("saves/World").exists(), "worlds excluded");
        assert!(
            !dir.join("screenshots").exists(),
            "screenshots are off by default"
        );
        cleanup(&data_dir);
    }

    #[tokio::test]
    async fn open_installation_folder_opens_the_installation_dir() {
        let data_dir = temp_data_dir();
        let (catalog, files) = test_catalog();
        let opened: Arc<std::sync::Mutex<Vec<PathBuf>>> = Arc::default();
        let recorder = opened.clone();
        let mut state = test_state(data_dir.clone(), catalog, Arc::new(FakeFetcher::new(files)))
            .with_folder_opener(Arc::new(move |p: &Path| {
                recorder.lock().unwrap().push(p.to_path_buf());
                Ok(())
            }));
        installation::create_installation(&data_dir, "Colony", "1.21.1", false).unwrap();

        // Nothing selected and no name -> asks for one.
        let action = AppAction::from_tool_call("open_installation_folder", "{}").unwrap();
        let err = execute(&mut state, action.clone()).await.unwrap_err();
        assert!(err.to_string().contains("none is selected"), "{err}");

        state.selected_installation = Some("Colony".into());
        let result = execute(&mut state, action).await.unwrap();
        let expected = installation::installation_dir(&data_dir, "Colony");
        assert_eq!(*opened.lock().unwrap(), vec![expected.clone()]);
        assert!(result.summary.contains("Colony"), "{}", result.summary);
        assert_eq!(result.data.unwrap()["path"], expected.display().to_string());

        let err = execute(
            &mut state,
            AppAction::OpenInstallationFolder {
                installation: Some("Nope".into()),
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            ActionError::Installation(installation::InstallationError::NotFound(_))
        ));
        assert_eq!(opened.lock().unwrap().len(), 1);

        state.folder_opener = Arc::new(|_| Err(std::io::Error::other("no file manager")));
        let err = execute(
            &mut state,
            AppAction::OpenInstallationFolder {
                installation: Some("Colony".into()),
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("no file manager"), "{err}");
        cleanup(&data_dir);
    }

    /// SetMinecraftVersion switches the manifest, reports the stale mods
    /// and the downgrade, and refuses while the game is running.
    #[tokio::test]
    async fn set_minecraft_version_switches_the_installation() {
        let data_dir = temp_data_dir();
        let (catalog, files) = test_catalog();
        let mut state = test_state(data_dir.clone(), catalog, Arc::new(FakeFetcher::new(files)));
        let mut inst =
            installation::create_installation(&data_dir, "Colony", "26.3", false).unwrap();
        inst.mods.push(ModEntry {
            source: ModSource::Modrinth {
                slug: "sodium".into(),
            },
            project_name: "Sodium".into(),
            version_number: "0.9".into(),
            file: "sodium.jar".into(),
            dependencies: vec![],
            added_at: 0,
        });
        installation::save_installation(&data_dir, &mut inst).unwrap();

        let action = AppAction::from_tool_call(
            "set_minecraft_version",
            r#"{"installation": "Colony", "mc_version": "1.21.1"}"#,
        )
        .unwrap();
        state.play_active = Some("Colony".into());
        let err = execute(&mut state, action.clone()).await.unwrap_err();
        assert!(err.to_string().contains("game is still running"), "{err}");
        state.play_active = None;

        let result = execute(&mut state, action.clone()).await.unwrap();
        assert!(
            result.summary.contains("from Minecraft 26.3 to 1.21.1"),
            "{}",
            result.summary
        );
        assert!(result.summary.contains("1 mod(s)"), "{}", result.summary);
        assert!(
            result.summary.contains("older version"),
            "{}",
            result.summary
        );
        assert_eq!(
            installation::load_installation(&data_dir, "Colony")
                .unwrap()
                .mc_version,
            "1.21.1"
        );
        let again = execute(&mut state, action).await.unwrap();
        assert!(again.summary.contains("already uses"), "{}", again.summary);
        cleanup(&data_dir);
    }

    /// RemoveMod deletes the mod's file and manifest entry, keeps the rest.
    #[tokio::test]
    async fn remove_mod_cleans_up_file_and_manifest() {
        let data_dir = temp_data_dir();
        let (catalog, files) = test_catalog();
        let mut state = test_state(data_dir.clone(), catalog, Arc::new(FakeFetcher::new(files)));
        execute(
            &mut state,
            create_action(
                "Test",
                vec![
                    ModSpec {
                        query: "Sodium".into(),
                        version: None,
                    },
                    ModSpec {
                        query: "Lithium".into(),
                        version: None,
                    },
                ],
            ),
        )
        .await
        .unwrap();

        let result = execute(
            &mut state,
            AppAction::RemoveMod {
                installation: "Test".into(),
                mod_name: "Sodium".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(result.summary, "Removed Sodium 0.5.9 from 'Test'. A short-lived backup of 'Test' from before the change is kept for 7 days.");

        let base = installation::installation_dir(&data_dir, "Test");
        let inst = installation::load_installation(&data_dir, "Test").unwrap();
        assert_eq!(inst.mods.len(), 1);
        assert_eq!(inst.mods[0].project_name, "Lithium");
        assert!(
            !base.join("mods").join("sodium-0.5.9.jar").exists(),
            "the removed mod's file must be deleted"
        );
        assert!(
            base.join("mods").join("lithium-0.12.2.jar").exists(),
            "the other mod must be kept"
        );

        // Removing a mod that is not installed is a typed error naming it.
        let err = execute(
            &mut state,
            AppAction::RemoveMod {
                installation: "Test".into(),
                mod_name: "Sodium".into(),
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("Sodium"), "{err}");
        cleanup(&data_dir);
    }

    /// SetSetting validates unknown keys as errors.
    #[test]
    fn set_setting_rejects_unknown_keys() {
        // Via the tool-call entry point (what the LLM produces).
        let err = AppAction::from_tool_call("set_setting", r#"{"key": "bogus.key", "value": "x"}"#)
            .unwrap_err();
        match err {
            ActionError::UnknownSettingKey { key, allowed } => {
                assert_eq!(key, "bogus.key");
                for key in SettingKey::WIRE {
                    assert!(
                        allowed.contains(key),
                        "allowed list missing {key}: {allowed}"
                    );
                }
            }
            other => panic!("expected UnknownSettingKey, got {other:?}"),
        }
    }

    /// DeleteInstallation refuses while the installation's server is
    /// running (and succeeds once it is stopped).
    #[cfg(not(windows))]
    #[tokio::test]
    async fn delete_installation_refuses_while_the_server_is_running() {
        let data_dir = hermetic_data_dir(21);
        let (catalog, files) = test_catalog();
        let mut state = test_state(data_dir.clone(), catalog, Arc::new(FakeFetcher::new(files)));
        installation::create_installation(&data_dir, "Srv", SERVER_TEST_VERSION, true).unwrap();
        state.server_manager = Arc::new(tokio::sync::Mutex::new(stub_server_manager(
            &data_dir,
            "exec sleep 30",
        )));

        // Start the server through the dispatcher.
        let result = execute(
            &mut state,
            AppAction::StartServer {
                installation: Some("Srv".into()),
            },
        )
        .await
        .unwrap();
        assert!(
            result
                .summary
                .contains("Starting the dedicated server for 'Srv'"),
            "{}",
            result.summary
        );
        let rx = state.server_start_rx.take().unwrap().into_inner().unwrap();
        let (name, _console) = recv_std(rx, "the start result", Duration::from_secs(15))
            .await
            .expect("the start result must arrive")
            .expect("the server must start");
        assert_eq!(name, "Srv");
        // Wait until the manager reports the server as active.
        let manager = &state.server_manager;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if let Ok(guard) = manager.try_lock() {
                if guard.running_installation() == Some("Srv") {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            manager.try_lock().unwrap().running_installation(),
            Some("Srv")
        );

        // Delete must refuse.
        let err = execute(
            &mut state,
            AppAction::DeleteInstallation { name: "Srv".into() },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("server is running"), "{err}");
        assert!(
            installation::installation_dir(&data_dir, "Srv").exists(),
            "the installation must still be there"
        );

        // Stop (the stub never shuts down gracefully → kill after the 500 ms
        // stop timeout).
        let stop = execute(
            &mut state,
            AppAction::StopServer {
                installation: Some("Srv".into()),
            },
        )
        .await
        .unwrap();
        assert!(
            stop.summary
                .contains("Stopping the dedicated server for 'Srv'"),
            "{}",
            stop.summary
        );
        assert!(
            wait_until_stopped(&state.server_manager, Duration::from_secs(10)).await,
            "the server must stop"
        );

        // ...and now the delete succeeds.
        let result = execute(
            &mut state,
            AppAction::DeleteInstallation { name: "Srv".into() },
        )
        .await
        .unwrap();
        assert_eq!(
            result.summary,
            "Deleted installation 'Srv' (0 mods, 0 resource packs). It is kept as a short-lived backup for 7 days and can be restored from Settings > Backups."
        );
        assert!(!installation::installation_dir(&data_dir, "Srv").exists());
        cleanup(&data_dir);
    }

    // -- create_installation: failure paths and defaults ---------------------

    /// A missing mod fails the whole action with a listing and rolls back
    /// the new installation (nothing is downloaded).
    #[tokio::test]
    async fn create_installation_fails_with_a_listing_and_rolls_back() {
        let data_dir = temp_data_dir();
        let (catalog, files) = test_catalog();
        let fetcher = Arc::new(FakeFetcher::new(files));
        let mut state = test_state(data_dir.clone(), catalog, fetcher.clone());

        let err = execute(
            &mut state,
            create_action(
                "Test",
                vec![
                    ModSpec {
                        query: "Sodium".into(),
                        version: None,
                    },
                    ModSpec {
                        query: "Totally Unknown Mod".into(),
                        version: None,
                    },
                ],
            ),
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Totally Unknown Mod"), "{msg}");
        assert!(msg.contains("Test"), "{msg}");
        assert!(msg.contains("could not be found"), "{msg}");
        // Rolled back: no installation left, nothing downloaded.
        assert!(!installation::installation_dir(&data_dir, "Test").exists());
        assert!(fetcher.calls().is_empty(), "nothing may be downloaded");
        let list = execute(&mut state, AppAction::ListInstallations)
            .await
            .unwrap();
        assert!(
            list.summary.contains("No installations yet"),
            "{}",
            list.summary
        );
        cleanup(&data_dir);
    }

    /// Without mc_version the latest release is resolved (cache-first).
    #[tokio::test]
    async fn create_installation_defaults_to_the_latest_release() {
        let data_dir = temp_data_dir();
        seed_latest_release(&data_dir, "1.99.0");
        let (catalog, files) = test_catalog();
        let mut state = test_state(data_dir.clone(), catalog, Arc::new(FakeFetcher::new(files)));

        let result = execute(
            &mut state,
            AppAction::CreateInstallation {
                name: "T".into(),
                mc_version: None,
                loader: None,
                server_enabled: false,
                mods: vec![],
            },
        )
        .await
        .unwrap();
        assert_eq!(result.summary, "Created installation 'T' (1.99.0).");
        let inst = installation::load_installation(&data_dir, "T").unwrap();
        assert_eq!(inst.mc_version, "1.99.0");
        cleanup(&data_dir);
    }

    fn create_without_version(name: &str, mods: &[&str]) -> AppAction {
        AppAction::CreateInstallation {
            name: name.into(),
            mc_version: None,
            loader: None,
            server_enabled: false,
            mods: mods
                .iter()
                .map(|query| ModSpec {
                    query: query.to_string(),
                    version: None,
                })
                .collect(),
        }
    }

    /// A catalog with Colonies (Minecraft 1.21.1 and 1.20.1) and Shiny
    /// (1.21.4), whose entries list those versions like the real ones.
    fn version_catalog() -> (Catalog, Arc<FakeFetcher>) {
        let mut colonies = fake_hit("Colonies", "colonies");
        colonies.game_versions = vec!["1.20.1".into(), "1.21.1".into()];
        let mut shiny = fake_hit("Shiny", "shiny");
        shiny.game_versions = vec!["1.21.4".into()];
        let catalog = Catalog::new(vec![Arc::new(FakeSource {
            hits: vec![colonies, shiny],
            versions: HashMap::from([
                (
                    "colonies".to_string(),
                    vec![
                        fake_file("Colonies", "colonies", "1.1", &["1.21.1"]),
                        fake_file("Colonies", "colonies", "1.0", &["1.20.1"]),
                    ],
                ),
                (
                    "shiny".to_string(),
                    vec![fake_file("Shiny", "shiny", "2.0", &["1.21.4"])],
                ),
            ]),
        }) as Arc<dyn CatalogSource>]);
        let fetcher = FakeFetcher::new(vec![
            ("http://fake.test/colonies-1.1.jar", b"colonies".to_vec()),
            ("http://fake.test/shiny-2.0.jar", b"shiny".to_vec()),
        ]);
        (catalog, Arc::new(fetcher))
    }

    /// Without mc_version, a mod that does not run on the latest release
    /// gets the newest version it runs on (it once failed instead).
    #[tokio::test]
    async fn create_installation_picks_the_version_the_mods_run_on() {
        let data_dir = temp_data_dir();
        seed_latest_release(&data_dir, "1.21.4");
        let (catalog, fetcher) = version_catalog();
        let mut state = test_state(data_dir.clone(), catalog, fetcher);

        let result = execute(&mut state, create_without_version("Old", &["Colonies"]))
            .await
            .unwrap();
        assert!(result.summary.contains("(1.21.1"), "{}", result.summary);
        let inst = installation::load_installation(&data_dir, "Old").unwrap();
        assert_eq!(inst.mc_version, "1.21.1");
        assert_eq!(inst.mods[0].version_number, "1.1");

        // A mod for the latest release keeps it.
        execute(&mut state, create_without_version("New", &["Shiny"]))
            .await
            .unwrap();
        let inst = installation::load_installation(&data_dir, "New").unwrap();
        assert_eq!(inst.mc_version, "1.21.4");
        cleanup(&data_dir);
    }

    /// Mods without a common Minecraft version fail with what they
    /// support, so the model can ask the user to choose.
    #[tokio::test]
    async fn create_installation_explains_mods_without_a_common_version() {
        let data_dir = temp_data_dir();
        seed_latest_release(&data_dir, "1.21.4");
        let (catalog, fetcher) = version_catalog();
        let mut state = test_state(data_dir.clone(), catalog, fetcher.clone());

        let err = execute(
            &mut state,
            create_without_version("T", &["Colonies", "Shiny"]),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("Colonies"), "{err}");
        assert!(
            err.contains("No Minecraft version was found that runs all of them together"),
            "{err}"
        );
        assert!(err.contains("ask the user"), "{err}");
        assert!(installation::load_installation(&data_dir, "T").is_err());
        assert!(fetcher.calls.lock().unwrap().is_empty());
        cleanup(&data_dir);
    }

    /// A created installation with a server enabled gets its server files
    /// provisioned in the background (the LLM result does not wait for the
    /// jar download).
    #[tokio::test]
    async fn create_installation_with_server_provisions_in_background() {
        let data_dir = hermetic_data_dir(21);
        let (catalog, files) = test_catalog();
        let mut state = test_state(data_dir.clone(), catalog, Arc::new(FakeFetcher::new(files)));

        let result = execute(
            &mut state,
            AppAction::CreateInstallation {
                name: "Srv".into(),
                mc_version: Some(SERVER_TEST_VERSION.into()),
                loader: None,
                server_enabled: true,
                mods: vec![],
            },
        )
        .await
        .unwrap();
        assert!(
            result.summary.contains("dedicated server is enabled"),
            "{}",
            result.summary
        );
        assert_eq!(state.server_provisioning.as_deref(), Some("Srv"));
        let rx = state
            .server_provision_rx
            .take()
            .unwrap()
            .into_inner()
            .unwrap();
        recv_std(rx, "provisioning", Duration::from_secs(15))
            .await
            .expect("provisioning must finish")
            .expect("provisioning must succeed");
        let inst = installation::load_installation(&data_dir, "Srv").unwrap();
        assert!(
            matches!(
                server_files::server_status(&data_dir, &inst),
                server_files::ServerStatus::Ready { .. }
            ),
            "the per-installation server files must be ready"
        );
        assert!(inst
            .dir(&data_dir)
            .join(installation::SERVER_SUBDIR)
            .join(server_files::SERVER_JAR)
            .is_file());
        cleanup(&data_dir);
    }

    // -- settings -------------------------------------------------------------

    #[tokio::test]
    async fn set_setting_applies_and_persists() {
        let data_dir = temp_data_dir();
        let (catalog, files) = test_catalog();
        let mut state = test_state(data_dir.clone(), catalog, Arc::new(FakeFetcher::new(files)));

        // A boolean.
        let result = execute(
            &mut state,
            AppAction::SetSetting {
                key: SettingKey::AutoJavaDownload,
                value: "false".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(result.summary, "Set auto_java_download to false.");
        assert!(!state.settings.auto_java_download);

        // A string.
        let result = execute(
            &mut state,
            AppAction::SetSetting {
                key: SettingKey::LlmModel,
                value: "llama3.1:8b".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(result.summary, "Set llm.model to \"llama3.1:8b\".");
        assert_eq!(state.settings.llm.model, "llama3.1:8b");

        // An API key: set, then cleared (the secret never comes back).
        execute(
            &mut state,
            AppAction::SetSetting {
                key: SettingKey::LlmApiKey,
                value: "sekret".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(state.settings.llm.api_key.as_deref(), Some("sekret"));
        let data = execute(&mut state, AppAction::GetSettings)
            .await
            .unwrap()
            .data
            .unwrap();
        assert_eq!(data["llm"]["api_key"], "<set, 6 chars>");
        assert!(
            !data.to_string().contains("sekret"),
            "the secret must not leak"
        );
        let result = execute(
            &mut state,
            AppAction::SetSetting {
                key: SettingKey::LlmApiKey,
                value: "".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(result.summary, "Cleared llm.api_key.");
        assert!(state.settings.llm.api_key.is_none());

        // An invalid boolean is rejected and not persisted.
        let err = execute(
            &mut state,
            AppAction::SetSetting {
                key: SettingKey::BackupsEnabled,
                value: "yes".into(),
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ActionError::InvalidSettingValue { .. }));
        assert!(
            state.settings.backups.enabled,
            "the default (true) must be kept"
        );

        // The Christmas theme takes auto / on / off (synonyms allowed).
        let result = execute(
            &mut state,
            AppAction::SetSetting {
                key: SettingKey::HolidayTheme,
                value: "Always".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(result.summary, "Set holiday_theme to on.");
        let err = execute(
            &mut state,
            AppAction::SetSetting {
                key: SettingKey::HolidayTheme,
                value: "sometimes".into(),
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ActionError::InvalidSettingValue { .. }));

        // The settings file on disk has it all.
        let on_disk = Settings::load(&data_dir);
        assert_eq!(
            on_disk.holiday_theme,
            crate::model::settings::HolidayTheme::On
        );
        assert!(!on_disk.auto_java_download);
        assert_eq!(on_disk.llm.model, "llama3.1:8b");
        assert!(on_disk.llm.api_key.is_none());
        assert!(on_disk.backups.enabled);
        cleanup(&data_dir);
    }

    // -- update_mod -----------------------------------------------------------

    /// No version → the newest compatible version, installed in place.
    #[tokio::test]
    async fn update_mod_to_the_newest_compatible_version() {
        let data_dir = temp_data_dir();
        let (catalog, files) = test_catalog();
        let mut state = test_state(data_dir.clone(), catalog, Arc::new(FakeFetcher::new(files)));
        // Create with the older Sodium (0.5.8).
        execute(
            &mut state,
            create_action(
                "Test",
                vec![ModSpec {
                    query: "Sodium".into(),
                    version: Some("0.5.8".into()),
                }],
            ),
        )
        .await
        .unwrap();
        // The fake source reports 0.5.9 as the newest compatible version.
        state.latest_version_source = Arc::new(FakeLatestSource {
            versions: HashMap::from([(
                "Sodium".to_string(),
                fake_file("Sodium", "sodium", "0.5.9", &["1.21.4"]),
            )]),
            available: ["Sodium".to_string()].into_iter().collect(),
        });

        let result = execute(
            &mut state,
            AppAction::UpdateMod {
                installation: "Test".into(),
                mod_name: "Sodium".into(),
                version: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            result.summary,
            "Updated in 'Test': Sodium 0.5.8 to 0.5.9. If something stops working, go back to the restore point \"Before updating Sodium\". A short-lived backup of 'Test' from before the change is kept for 7 days."
        );

        let base = installation::installation_dir(&data_dir, "Test");
        let inst = installation::load_installation(&data_dir, "Test").unwrap();
        assert_eq!(inst.mods.len(), 1, "an update must not add a second entry");
        assert_eq!(inst.mods[0].version_number, "0.5.9");
        // In-place upgrade: the old file name is kept, its bytes replaced.
        let old_file = base.join("mods").join("sodium-0.5.8.jar");
        assert!(old_file.is_file());
        assert_eq!(std::fs::read(old_file).unwrap(), b"sodium-0.5.9-bytes");

        // Updating again reports up-to-date (no download).
        let result = execute(
            &mut state,
            AppAction::UpdateMod {
                installation: "Test".into(),
                mod_name: "Sodium".into(),
                version: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            result.summary,
            "Sodium in 'Test' is already up to date (0.5.9)."
        );
        cleanup(&data_dir);
    }

    /// An exact version is resolved from the catalog; requesting the
    /// installed version is a no-op; a missing version errors.
    #[tokio::test]
    async fn update_mod_to_an_exact_version() {
        let data_dir = temp_data_dir();
        let (catalog, files) = test_catalog();
        let fetcher = Arc::new(FakeFetcher::new(files));
        let mut state = test_state(data_dir.clone(), catalog, fetcher.clone());
        execute(
            &mut state,
            create_action(
                "Test",
                vec![ModSpec {
                    query: "Sodium".into(),
                    version: None,
                }],
            ),
        )
        .await
        .unwrap(); // → Sodium 0.5.9

        // Already at that version → no download, no error.
        let calls_before = fetcher.calls().len();
        let result = execute(
            &mut state,
            AppAction::UpdateMod {
                installation: "Test".into(),
                mod_name: "Sodium".into(),
                version: Some("0.5.9".into()),
            },
        )
        .await
        .unwrap();
        assert_eq!(result.summary, "Sodium is already at 0.5.9 in 'Test'. A short-lived backup of 'Test' from before the change is kept for 7 days.");
        assert_eq!(
            fetcher.calls().len(),
            calls_before,
            "nothing may be downloaded"
        );

        // Downgrade to an exact version.
        let result = execute(
            &mut state,
            AppAction::UpdateMod {
                installation: "Test".into(),
                mod_name: "Sodium".into(),
                version: Some("0.5.8".into()),
            },
        )
        .await
        .unwrap();
        assert!(
            result.summary.contains("Sodium 0.5.9 to 0.5.8"),
            "{}",
            result.summary
        );
        let inst = installation::load_installation(&data_dir, "Test").unwrap();
        assert_eq!(inst.mods.len(), 1);
        assert_eq!(inst.mods[0].version_number, "0.5.8");

        // A version the catalog does not have → error listing the newest.
        let err = execute(
            &mut state,
            AppAction::UpdateMod {
                installation: "Test".into(),
                mod_name: "Sodium".into(),
                version: Some("9.9.9".into()),
            },
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("9.9.9"), "{msg}");
        assert!(msg.contains("0.5.9"), "{msg}");

        // An unknown mod name → typed error.
        let err = execute(
            &mut state,
            AppAction::UpdateMod {
                installation: "Test".into(),
                mod_name: "Lithium".into(),
                version: None,
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            ActionError::ModInstall(ModInstallError::ModNotFound { .. })
        ));
        cleanup(&data_dir);
    }

    /// A mod whose source cannot be queried (local mod) cannot be updated.
    #[tokio::test]
    async fn update_mod_reports_when_the_source_cannot_be_queried() {
        let data_dir = temp_data_dir();
        let (catalog, files) = test_catalog();
        let mut state = test_state(data_dir.clone(), catalog, Arc::new(FakeFetcher::new(files)));
        let mut inst =
            installation::create_installation(&data_dir, "Test", "1.21.4", false).unwrap();
        let base = installation::installation_dir(&data_dir, "Test");
        std::fs::write(base.join("mods").join("local.jar"), b"x").unwrap();
        inst.mods.push(ModEntry {
            source: ModSource::Local {
                original_path: r"C:\mods\local.jar".into(),
            },
            project_name: "Local".into(),
            version_number: "1.0".into(),
            file: "local.jar".into(),
            dependencies: vec![],
            added_at: 1,
        });
        installation::save_installation(&data_dir, &mut inst).unwrap();

        let err = execute(
            &mut state,
            AppAction::UpdateMod {
                installation: "Test".into(),
                mod_name: "Local".into(),
                version: None,
            },
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("cannot determine updates"),
            "{err}"
        );
        cleanup(&data_dir);
    }

    // -- add_mod / add_resource_pack ------------------------------------------

    /// "Colony" needs "lib", which needs "core"; `lib_dependencies` adds to
    /// what "lib" needs.
    fn dependency_state(
        data_dir: &Path,
        lib_dependencies: &[&str],
        files: &[&'static str],
    ) -> (ActionState, Arc<FakeFetcher>) {
        let file = |title: &str, slug: &str, dependencies: &[&str]| {
            let mut file = fake_file(title, slug, "1.0", &["1.21.4"]);
            file.dependencies = dependencies.iter().map(|d| d.to_string()).collect();
            (slug.to_string(), vec![file])
        };
        let lib_dependencies = [&["core"], lib_dependencies].concat();
        let catalog = Catalog::new(vec![Arc::new(FakeSource {
            hits: vec![fake_hit("Colony", "colony"), fake_hit("Core", "core")],
            versions: HashMap::from([
                file("Colony", "colony", &["lib"]),
                file("Lib", "lib", &lib_dependencies),
                file("Core", "core", &["colony"]),
            ]),
        }) as Arc<dyn CatalogSource>]);
        let files = files.iter().map(|url| (*url, url.as_bytes().to_vec()));
        let fetcher = Arc::new(FakeFetcher::new(files.collect()));
        let state = test_state(data_dir.to_path_buf(), catalog, fetcher.clone());
        (state, fetcher)
    }

    const COLONY: &str = "http://fake.test/colony-1.0.jar";
    const LIB: &str = "http://fake.test/lib-1.0.jar";
    const CORE: &str = "http://fake.test/core-1.0.jar";

    fn add_action(query: &str) -> AppAction {
        AppAction::AddMod {
            installation: "Test".into(),
            query: query.into(),
            version: None,
        }
    }

    fn installed_mods(data_dir: &Path) -> Vec<String> {
        let inst = installation::load_installation(data_dir, "Test").unwrap();
        inst.mods.into_iter().map(|m| m.project_name).collect()
    }

    #[tokio::test]
    async fn add_mod_adds_required_mods_once() {
        let dir = temp_data_dir();
        let (mut state, fetcher) = dependency_state(&dir, &[], &[COLONY, LIB, CORE]);
        execute(&mut state, create_action("Test", vec![]))
            .await
            .unwrap();
        execute(&mut state, add_action("Core")).await.unwrap();
        let before = fetcher.calls().len();

        // "Core" listed "Colony" and so "Lib" as required: all are there.
        assert_eq!(installed_mods(&dir), ["Colony", "Lib", "Core"]);
        let result = execute(&mut state, add_action("Colony")).await.unwrap();
        assert_eq!(result.summary, "Colony is already at 1.0 in 'Test'.");
        assert_eq!(fetcher.calls().len(), before);
        assert_eq!(installed_mods(&dir).len(), 3);
        cleanup(&dir);
    }

    /// Modrinth lists dependencies by project id, not by slug.
    #[tokio::test]
    async fn required_mods_listed_by_id_are_recognized() {
        let dir = temp_data_dir();
        let (mut state, fetcher) = dependency_state(&dir, &["COLONY"], &[COLONY, LIB, CORE]);
        let catalog = state.catalog.clone();
        let colony = CatalogVersionFile {
            dependencies: vec!["LIB".into(), "CORE".into()],
            ..fake_file("Colony", "colony", "1.0", &["1.21.4"])
        };
        let installed = [fake_file("Core", "core", "1.0", &["1.21.4"]).mod_entry()];
        let needed = find_required_mods(&catalog, None, &[colony], &installed).await;
        let names: Vec<_> = needed.files.iter().map(|f| &f.project_name).collect();
        assert_eq!(names, ["Lib"]);
        assert_eq!(needed.skipped, ["Core"]);
        assert!(needed.unresolvable.is_empty());

        // "Lib" needs "COLONY", which is the mod being added.
        execute(&mut state, create_action("Test", vec![]))
            .await
            .unwrap();
        execute(&mut state, add_action("Colony")).await.unwrap();
        assert_eq!(installed_mods(&dir), ["Lib", "Core", "Colony"]);
        assert_eq!(fetcher.calls().len(), 3);
        cleanup(&dir);
    }

    #[tokio::test]
    async fn add_mod_reports_what_it_added_and_what_is_missing() {
        let dir = temp_data_dir();
        let (mut state, _) = dependency_state(&dir, &["ghost"], &[COLONY, LIB, CORE]);
        execute(&mut state, create_action("Test", vec![]))
            .await
            .unwrap();
        let result = execute(&mut state, add_action("Colony")).await.unwrap();
        assert_eq!(
            result.summary,
            "Added Colony 1.0 to 'Test'. Also added the mods it needs: Lib 1.0, Core 1.0. \
             Required mods that could not be found: ghost. The game may not start without them. A short-lived backup of 'Test' from before the change is kept for 7 days."
        );
        assert_eq!(
            result.data.unwrap()["requiredMods"][0]["projectName"],
            "Lib"
        );
        assert_eq!(installed_mods(&dir), ["Lib", "Core", "Colony"]);
        cleanup(&dir);
    }

    #[tokio::test]
    async fn add_mod_is_not_installed_when_a_required_mod_fails() {
        let dir = temp_data_dir();
        let (mut state, _) = dependency_state(&dir, &[], &[COLONY, LIB]);
        execute(&mut state, create_action("Test", vec![]))
            .await
            .unwrap();
        let err = execute(&mut state, add_action("Colony")).await.unwrap_err();
        assert!(
            err.to_string().contains("because Core, which it needs"),
            "{err}"
        );
        assert_eq!(installed_mods(&dir), ["Lib"]);
        cleanup(&dir);
    }

    #[tokio::test]
    async fn add_loader_is_confirmed_and_refuses_busy_or_unsupported_installations() {
        let dir = temp_data_dir();
        let (catalog, files) = test_catalog();
        let mut state = test_state(dir.clone(), catalog, Arc::new(FakeFetcher::new(files)));
        installation::create_installation(&dir, "Old", "1.20.1", false).unwrap();
        let action = AppAction::from_tool_call(
            "add_loader",
            r#"{"installation":"Old","loader":"neoforge"}"#,
        );
        let action = action.unwrap();
        assert!(action.needs_confirmation(), "the user is asked first");

        state.play_active = Some("Old".into());
        let err = execute(&mut state, action.clone()).await.unwrap_err();
        assert!(err.to_string().contains("game is still running"), "{err}");
        state.play_active = None;
        let err = execute(&mut state, action).await.unwrap_err().to_string();
        assert!(err.contains("nothing was changed"), "{err}");
        assert!(err.contains("no build for Minecraft 1.20.1"), "{err}");
        cleanup(&dir);
    }

    #[tokio::test]
    async fn go_back_picks_a_restore_point_and_refuses_while_running() {
        let dir = temp_data_dir();
        let (catalog, files) = test_catalog();
        let mut state = test_state(dir.clone(), catalog, Arc::new(FakeFetcher::new(files)));
        let inst = installation::create_installation(&dir, "Test", "1.21.4", false).unwrap();
        let jar = inst.dir(&dir).join("mods/a.jar");
        let go_back = |arguments: &str| AppAction::from_tool_call("go_back", arguments).unwrap();
        let newest = go_back(r#"{"installation":"Test"}"#);
        assert!(newest.needs_confirmation());

        let err = execute(&mut state, newest.clone()).await.unwrap_err();
        assert!(err.to_string().contains("has no restore points"), "{err}");
        std::fs::write(&jar, "first").unwrap();
        let first = restore_point::create(&dir, "Test", "first").unwrap();
        std::fs::write(&jar, "second").unwrap();
        restore_point::create(&dir, "Test", "second").unwrap();
        std::fs::write(&jar, "broken").unwrap();

        let err = execute(
            &mut state,
            go_back(r#"{"installation":"Test","restore_point":"x"}"#),
        );
        let err = err.await.unwrap_err().to_string();
        assert!(
            err.contains(&first.id) && err.contains("(second, 0 world(s))"),
            "{err}"
        );
        state.play_active = Some("Test".into());
        let err = execute(&mut state, newest.clone()).await.unwrap_err();
        assert!(err.to_string().contains("game is still running"), "{err}");
        state.play_active = None;

        let result = execute(&mut state, newest).await.unwrap();
        assert!(
            result.summary.starts_with("'Test' is back to \"second\"."),
            "{}",
            result.summary
        );
        assert_eq!(std::fs::read(&jar).unwrap(), b"second");
        let arguments = serde_json::json!({ "installation": "Test", "restore_point": first.id });
        execute(&mut state, go_back(&arguments.to_string()))
            .await
            .unwrap();
        assert_eq!(std::fs::read(&jar).unwrap(), b"first");
        cleanup(&dir);
    }

    #[tokio::test]
    async fn repair_saves_a_restore_point_and_keeps_the_newer_duplicate() {
        let dir = temp_data_dir();
        let (catalog, files) = test_catalog();
        let mut state = test_state(dir.clone(), catalog, Arc::new(FakeFetcher::new(files)));
        let inst = installation::create_installation(&dir, "Test", "1.21.1", false).unwrap();
        let mods = inst.dir(&dir).join("mods");
        for version in ["1.0", "1.1"] {
            let file = std::fs::File::create(mods.join(format!("dungeon-{version}.jar"))).unwrap();
            let mut jar = zip::ZipWriter::new(file);
            jar.start_file(
                "META-INF/neoforge.mods.toml",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
            let toml = format!("[[mods]]\nmodId=\"dungeon\"\nversion=\"{version}\"\n");
            std::io::Write::write_all(&mut jar, toml.as_bytes()).unwrap();
            jar.finish().unwrap();
        }
        let act =
            |name: &str| AppAction::from_tool_call(name, r#"{"installation":"Test"}"#).unwrap();
        let (scan, repair) = (act("scan_installation"), act("repair_installation"));
        assert!(!scan.needs_confirmation() && repair.needs_confirmation());

        let found = execute(&mut state, scan.clone()).await.unwrap().summary;
        assert!(found.contains("remove dungeon-1.0.jar"), "{found}");
        assert!(mods.join("dungeon-1.0.jar").is_file(), "only looked");
        let prompt = crate::llm::chat::confirm_summary(&repair, &state);
        assert!(prompt.contains("remove dungeon-1.0.jar"), "{prompt}");

        state.play_active = Some("Test".into());
        let err = execute(&mut state, repair.clone()).await.unwrap_err();
        assert!(err.to_string().contains("game is still running"), "{err}");
        state.play_active = None;

        execute(&mut state, repair.clone()).await.unwrap();
        assert!(!mods.join("dungeon-1.0.jar").exists());
        assert!(mods.join("dungeon-1.1.jar").is_file());
        assert_eq!(restore_point::list(&dir, "Test").unwrap().len(), 1);

        let again = execute(&mut state, repair).await.unwrap().summary;
        assert!(again.starts_with("No problems found"), "{again}");
        assert_eq!(restore_point::list(&dir, "Test").unwrap().len(), 1);
        cleanup(&dir);
    }

    #[tokio::test]
    async fn created_installations_only_get_mods_for_their_loader() {
        let dir = temp_data_dir();
        let (mut state, _) = test_state_with_loaders(&dir);
        let create = |query: &str, loader: &str| {
            let arguments = serde_json::json!({
                "name": "Test", "mc_version": "1.21.4", "mods": [{ "query": query }],
            });
            let mut arguments = arguments.as_object().unwrap().clone();
            if !loader.is_empty() {
                arguments.insert("loader".into(), loader.into());
            }
            let arguments = serde_json::Value::from(arguments).to_string();
            AppAction::from_tool_call("create_installation", &arguments)
        };

        let err = execute(&mut state, create("Fabric Only", "neoforge").unwrap()).await;
        let err = err.unwrap_err().to_string();
        assert!(err.contains("no mods for NeoForge"), "{err}");
        assert!(installation::load_installation(&dir, "Test").is_err());

        let result = execute(&mut state, create("Both", "").unwrap())
            .await
            .unwrap();
        assert_eq!(
            result.summary,
            "Created installation 'Test' (1.21.4, NeoForge) with 1 mods: Both neo."
        );
        let inst = installation::load_installation(&dir, "Test").unwrap();
        assert_eq!(inst.active_loader(), Some(Loader::NeoForge.id()));

        let result = execute(&mut state, create("Both", "vanilla").unwrap()).await;
        let summary = result.unwrap().summary;
        assert!(
            summary.contains("Mods don't run in this installation"),
            "{summary}"
        );
        assert!(
            create("Both", "quilt").is_err(),
            "unknown loaders are refused"
        );
        cleanup(&dir);
    }

    #[tokio::test]
    async fn the_loader_is_picked_for_the_requested_mods() {
        let dir = temp_data_dir();
        let (mut state, _) = test_state_with_loaders(&dir);
        let create = r#"{"name":"Mix","mc_version":"1.21.4",
            "mods":[{"query":"Both"},{"query":"Fabric Only"}]}"#;
        let action = AppAction::from_tool_call("create_installation", create).unwrap();
        let result = execute(&mut state, action).await.unwrap();
        assert!(
            result.summary.contains("(1.21.4, Fabric) with 2 mods"),
            "{}",
            result.summary
        );

        // A vanilla installation gets the file for the loader it needs.
        installation::create_installation(&dir, "Plain", "1.21.4", false).unwrap();
        let add = r#"{"installation":"Plain","query":"Fabric Only"}"#;
        let action = AppAction::from_tool_call("add_mod", add).unwrap();
        let summary = execute(&mut state, action).await.unwrap().summary;
        assert!(summary.contains("Add Fabric with add_loader"), "{summary}");

        // Too old for every loader.
        let old = create.replace("1.21.4", "1.12.2");
        let action = AppAction::from_tool_call("create_installation", &old).unwrap();
        let err = execute(&mut state, action).await.unwrap_err().to_string();
        assert!(
            err.contains("All of them run on Minecraft 1.21.4 with Fabric"),
            "{err}"
        );
        assert!(installation::load_installation(&dir, "Mix-2").is_err());
        cleanup(&dir);
    }

    /// "Both" has a Fabric and an older NeoForge build, "Fabric Only" none
    /// for NeoForge.
    fn test_state_with_loaders(data_dir: &Path) -> (ActionState, Arc<FakeFetcher>) {
        let file = |title: &str, slug: &str, version: &str, loader: &str| CatalogVersionFile {
            loaders: vec![loader.to_string()],
            ..fake_file(title, slug, version, &["1.21.4"])
        };
        let hit = |title: &str, slug: &str, loaders: &[&str]| CatalogHit {
            loaders: loaders.iter().map(|l| l.to_string()).collect(),
            ..fake_hit(title, slug)
        };
        let catalog = Catalog::new(vec![Arc::new(FakeSource {
            hits: vec![
                hit("Both", "both", &["fabric", "neoforge"]),
                hit("Fabric Only", "fabric-only", &["fabric"]),
            ],
            versions: HashMap::from([
                (
                    "both".to_string(),
                    vec![
                        file("Both", "both", "fab", "fabric"),
                        file("Both", "both", "neo", "neoforge"),
                    ],
                ),
                (
                    "fabric-only".to_string(),
                    vec![file("Fabric Only", "fabric-only", "only", "fabric")],
                ),
            ]),
        }) as Arc<dyn CatalogSource>]);
        let fetcher = Arc::new(FakeFetcher::new(vec![
            ("http://fake.test/both-fab.jar", b"fabric".to_vec()),
            ("http://fake.test/both-neo.jar", b"neoforge".to_vec()),
            ("http://fake.test/fabric-only-only.jar", b"fabric".to_vec()),
        ]));
        let state = test_state(data_dir.to_path_buf(), catalog, fetcher.clone());
        (state, fetcher)
    }

    #[tokio::test]
    async fn create_installation_includes_required_mods() {
        let dir = temp_data_dir();
        let (mut state, _) = dependency_state(&dir, &["ghost"], &[COLONY, LIB, CORE]);
        let colony = ModSpec {
            query: "Colony".into(),
            version: None,
        };
        let result = execute(&mut state, create_action("Test", vec![colony])).await;
        let summary = result.unwrap().summary;
        assert!(
            summary.contains("3 mods: Lib 1.0, Core 1.0, Colony 1.0."),
            "{summary}"
        );
        assert!(summary.contains("could not be found: ghost"), "{summary}");
        cleanup(&dir);
    }

    #[tokio::test]
    async fn update_mod_adds_newly_required_mods() {
        let dir = temp_data_dir();
        let (mut state, _) = dependency_state(
            &dir,
            &[],
            &[COLONY, LIB, CORE, "http://fake.test/colony-0.9.jar"],
        );
        let mut inst = installation::create_installation(&dir, "Test", "1.21.4", false).unwrap();
        inst.mods = vec![fake_file("Colony", "colony", "0.9", &["1.21.4"]).mod_entry()];
        installation::save_installation(&dir, &mut inst).unwrap();

        let update = AppAction::UpdateMod {
            installation: "Test".into(),
            mod_name: "Colony".into(),
            version: Some("1.0".into()),
        };
        let summary = execute(&mut state, update).await.unwrap().summary;
        assert!(
            summary.starts_with(
                "Updated in 'Test': Colony 0.9 to 1.0, Lib 1.0 (needed, new), Core 1.0 (needed, new)."
            ),
            "{summary}"
        );
        cleanup(&dir);
    }

    #[tokio::test]
    async fn add_mod_adds_new_and_skips_already_installed() {
        let data_dir = temp_data_dir();
        let (catalog, files) = test_catalog();
        let fetcher = Arc::new(FakeFetcher::new(files));
        let mut state = test_state(data_dir.clone(), catalog, fetcher.clone());
        execute(
            &mut state,
            create_action(
                "Test",
                vec![ModSpec {
                    query: "Sodium".into(),
                    version: None,
                }],
            ),
        )
        .await
        .unwrap();

        // A new mod is added.
        let result = execute(
            &mut state,
            AppAction::AddMod {
                installation: "Test".into(),
                query: "Lithium".into(),
                version: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(result.summary, "Added Lithium 0.12.2 to 'Test'. A short-lived backup of 'Test' from before the change is kept for 7 days.");
        let inst = installation::load_installation(&data_dir, "Test").unwrap();
        assert_eq!(inst.mods.len(), 2);

        // Another version is an update, which the user has to ask for.
        let err = execute(
            &mut state,
            AppAction::AddMod {
                installation: "Test".into(),
                query: "Sodium".into(),
                version: Some("0.5.8".into()),
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("update_mod"), "{err}");

        // Re-adding at the installed version is a no-op.
        let result = execute(
            &mut state,
            AppAction::AddMod {
                installation: "Test".into(),
                query: "Sodium".into(),
                version: Some("0.5.9".into()),
            },
        )
        .await
        .unwrap();
        assert_eq!(result.summary, "Sodium is already at 0.5.9 in 'Test'.");
        assert_eq!(fetcher.calls().len(), 2, "the no-op must not download");

        // An unknown mod → error naming the query.
        let err = execute(
            &mut state,
            AppAction::AddMod {
                installation: "Test".into(),
                query: "Nope".into(),
                version: None,
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("Nope"), "{err}");

        // A non-existent installation → typed NotFound.
        let err = execute(
            &mut state,
            AppAction::AddMod {
                installation: "Ghost".into(),
                query: "Sodium".into(),
                version: None,
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            ActionError::Installation(installation::InstallationError::NotFound(n)) if n == "Ghost"
        ));
        cleanup(&data_dir);
    }

    #[tokio::test]
    async fn add_resource_pack_installs_into_resourcepacks() {
        let data_dir = temp_data_dir();
        let (catalog, files) = test_catalog();
        let mut state = test_state(data_dir.clone(), catalog, Arc::new(FakeFetcher::new(files)));
        execute(&mut state, create_action("Test", vec![]))
            .await
            .unwrap();

        let result = execute(
            &mut state,
            AppAction::AddResourcePack {
                installation: "Test".into(),
                query: "Fafula".into(),
                version: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            result.summary,
            "Added resource pack 'Fafula' to 'Test' (enabled at launch). A short-lived backup of 'Test' from before the change is kept for 7 days."
        );
        let base = installation::installation_dir(&data_dir, "Test");
        let inst = installation::load_installation(&data_dir, "Test").unwrap();
        assert_eq!(inst.resourcepacks.len(), 1);
        assert_eq!(inst.resourcepacks[0].name, "Fafula");
        assert!(inst.resourcepacks[0].enabled);
        assert_eq!(
            std::fs::read(base.join("resourcepacks").join("fafula-1.3.0.jar")).unwrap(),
            b"fafula-bytes"
        );
        cleanup(&data_dir);
    }

    // -- search / list / select / backup / settings read ----------------------

    #[tokio::test]
    async fn search_mods_reports_hits_and_empty() {
        let data_dir = temp_data_dir();
        let (catalog, files) = test_catalog();
        let mut state = test_state(data_dir.clone(), catalog, Arc::new(FakeFetcher::new(files)));

        let result = execute(
            &mut state,
            AppAction::SearchMods {
                query: "sodium".into(),
                kind: SearchKind::Mod,
            },
        )
        .await
        .unwrap();
        assert_eq!(result.summary, "Found 1 mod for 'sodium': Sodium.");
        let data = result.data.unwrap();
        assert_eq!(data[0]["title"], "Sodium");
        assert_eq!(data[0]["source"], "Modrinth");

        let result = execute(
            &mut state,
            AppAction::SearchMods {
                query: "zzz".into(),
                kind: SearchKind::Mod,
            },
        )
        .await
        .unwrap();
        assert_eq!(result.summary, "No mods matching 'zzz' found.");
        cleanup(&data_dir);
    }

    #[tokio::test]
    async fn list_and_select_installations() {
        let data_dir = temp_data_dir();
        let (catalog, files) = test_catalog();
        let mut state = test_state(data_dir.clone(), catalog, Arc::new(FakeFetcher::new(files)));

        let empty = execute(&mut state, AppAction::ListInstallations)
            .await
            .unwrap();
        assert_eq!(
            empty.summary,
            "No installations yet — use create_installation to make one."
        );

        installation::create_installation(&data_dir, "A", "1.21.4", false).unwrap();
        installation::create_installation(&data_dir, "B", "1.20.1", true).unwrap();
        let list = execute(&mut state, AppAction::ListInstallations)
            .await
            .unwrap();
        assert!(list.summary.contains("'A' (1.21.4)"), "{}", list.summary);
        assert!(list.summary.contains("'B' (1.20.1)"), "{}", list.summary);
        let data = list.data.unwrap();
        assert_eq!(data[0]["name"], "A");
        assert_eq!(data[1]["serverEnabled"], true);

        let sel = execute(
            &mut state,
            AppAction::SelectInstallation { name: "B".into() },
        )
        .await
        .unwrap();
        assert_eq!(sel.summary, "Selected installation 'B' (1.20.1).");
        assert_eq!(state.selected_installation.as_deref(), Some("B"));
        // Persisted to ui-state.json (the UI reads it on startup).
        let ui: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(data_dir.join("ui-state.json")).unwrap())
                .unwrap();
        assert_eq!(ui["selected_installation"], "B");

        // Unknown installation → typed error.
        let err = execute(
            &mut state,
            AppAction::SelectInstallation {
                name: "Ghost".into(),
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            ActionError::Installation(installation::InstallationError::NotFound(_))
        ));
        cleanup(&data_dir);
    }

    #[tokio::test]
    async fn backup_actions_write_necessary_files_only() {
        let data_dir = temp_data_dir();
        let (catalog, files) = test_catalog();
        let mut state = test_state(data_dir.clone(), catalog, Arc::new(FakeFetcher::new(files)));
        execute(
            &mut state,
            create_action(
                "Test",
                vec![ModSpec {
                    query: "Sodium".into(),
                    version: None,
                }],
            ),
        )
        .await
        .unwrap();
        let base = installation::installation_dir(&data_dir, "Test");
        std::fs::write(base.join("config").join("fabric.properties"), b"i18n").unwrap();

        let result = execute(
            &mut state,
            AppAction::BackupInstallation {
                installation: Some("Test".into()),
            },
        )
        .await
        .unwrap();
        assert!(
            result.summary.starts_with("Backed up 'Test' (2 files)"),
            "{}",
            result.summary
        );
        let data = result.data.unwrap();
        let dir: PathBuf = data["dir"].as_str().unwrap().into();
        assert!(dir.is_dir());
        assert!(dir.join("mc-manager.json").is_file());
        assert!(dir.join("config").join("fabric.properties").is_file());
        assert!(
            !dir.join("mods").exists(),
            "re-downloadable mod files are not backed up"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("mc-manager.json")).unwrap(),
            std::fs::read_to_string(base.join("mc-manager.json")).unwrap()
        );

        let all = execute(&mut state, AppAction::BackupAll).await.unwrap();
        assert!(
            all.summary
                .starts_with("Backed up 1 installation (2 files)"),
            "{}",
            all.summary
        );
        cleanup(&data_dir);
    }

    #[tokio::test]
    async fn java_runtimes_can_be_listed_and_removed() {
        let data_dir = hermetic_data_dir(21);
        installation::create_installation(&data_dir, "J", SERVER_TEST_VERSION, false).unwrap();
        let (catalog, files) = test_catalog();
        let mut state = test_state(data_dir.clone(), catalog, Arc::new(FakeFetcher::new(files)));

        let result = execute(&mut state, AppAction::ListJavaRuntimes)
            .await
            .unwrap();
        let data = result.data.unwrap();
        assert_eq!(data["runtimes"][0]["major"], 21, "{data}");
        assert_eq!(data["runtimes"][0]["used_by"], serde_json::json!(["J"]));

        let removed = execute(&mut state, AppAction::RemoveJavaRuntime { major: 21 })
            .await
            .unwrap();
        assert!(
            removed.summary.contains("Removed Java 21"),
            "{}",
            removed.summary
        );
        assert!(removed.summary.contains('J'), "{}", removed.summary);
        assert!(!data_dir.join("java").join("21").exists());

        let err = execute(&mut state, AppAction::RemoveJavaRuntime { major: 21 })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not installed"), "{err}");
        cleanup(&data_dir);
    }

    #[tokio::test]
    async fn get_settings_masks_the_api_keys() {
        let data_dir = temp_data_dir();
        let (catalog, files) = test_catalog();
        let mut state = test_state(data_dir.clone(), catalog, Arc::new(FakeFetcher::new(files)));
        state.settings.llm.api_key = Some("secret-key".into());

        let result = execute(&mut state, AppAction::GetSettings).await.unwrap();
        let data = result.data.unwrap();
        assert_eq!(data["llm"]["api_key"], "<set, 10 chars>");
        assert_eq!(data["curseforge_api_key"], serde_json::Value::Null);
        assert!(
            !data.to_string().contains("secret-key"),
            "the key must not leak"
        );
        assert!(result.summary.contains("api key set"), "{}", result.summary);
        cleanup(&data_dir);
    }

    // -- play / server guardrails ----------------------------------------------

    #[tokio::test]
    async fn play_guardrails() {
        let data_dir = temp_data_dir();
        let (catalog, files) = test_catalog();
        let mut state = test_state(data_dir.clone(), catalog, Arc::new(FakeFetcher::new(files)));

        // No installation at all → the selection fallback fails.
        let err = execute(&mut state, AppAction::Play { installation: None })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("none is selected"), "{err}");

        installation::create_installation(&data_dir, "A", "1.21.4", false).unwrap();
        installation::create_installation(&data_dir, "B", "1.21.4", false).unwrap();
        state.selected_installation = Some("B".into());
        // A launch for a different installation is in flight.
        state.play_active = Some("A".into());
        let err = execute(&mut state, AppAction::Play { installation: None })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("'A' is already running"), "{err}");
        // "Play A" reports already-running (not an error).
        let result = execute(
            &mut state,
            AppAction::Play {
                installation: Some("A".into()),
            },
        )
        .await
        .unwrap();
        assert_eq!(result.summary, "Installation 'A' is already running.");
        cleanup(&data_dir);
    }

    #[tokio::test]
    async fn stop_server_with_nothing_running_is_an_error() {
        let data_dir = temp_data_dir();
        let (catalog, files) = test_catalog();
        let mut state = test_state(data_dir.clone(), catalog, Arc::new(FakeFetcher::new(files)));
        let err = execute(&mut state, AppAction::StopServer { installation: None })
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("no dedicated server is running"),
            "{err}"
        );
        cleanup(&data_dir);
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn start_server_refuses_when_disabled_and_while_another_runs() {
        let data_dir = hermetic_data_dir(21);
        let (catalog, files) = test_catalog();
        let mut state = test_state(data_dir.clone(), catalog, Arc::new(FakeFetcher::new(files)));
        installation::create_installation(&data_dir, "NoSrv", SERVER_TEST_VERSION, false).unwrap();
        installation::create_installation(&data_dir, "SrvA", SERVER_TEST_VERSION, true).unwrap();

        // The server must be enabled first.
        let err = execute(
            &mut state,
            AppAction::StartServer {
                installation: Some("NoSrv".into()),
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("not enabled"), "{err}");

        // Start SrvA; a start for SrvB must then refuse.
        installation::create_installation(&data_dir, "SrvB", SERVER_TEST_VERSION, true).unwrap();
        state.server_manager = Arc::new(tokio::sync::Mutex::new(stub_server_manager(
            &data_dir,
            "exec sleep 30",
        )));
        execute(
            &mut state,
            AppAction::StartServer {
                installation: Some("SrvA".into()),
            },
        )
        .await
        .unwrap();
        let rx = state.server_start_rx.take().unwrap().into_inner().unwrap();
        let (name, _console) = recv_std(rx, "the start result", Duration::from_secs(15))
            .await
            .expect("the start result must arrive")
            .expect("the server must start");
        assert_eq!(name, "SrvA");
        let manager = &state.server_manager;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if let Ok(guard) = manager.try_lock() {
                if guard.running_installation() == Some("SrvA") {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let err = execute(
            &mut state,
            AppAction::StartServer {
                installation: Some("SrvB".into()),
            },
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("'SrvA' is already running"),
            "{err}"
        );
        // Stopping by the wrong name is refused as well.
        let err = execute(
            &mut state,
            AppAction::StopServer {
                installation: Some("SrvB".into()),
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("belongs to 'SrvA'"), "{err}");
        // Cleanup: stop SrvA.
        execute(
            &mut state,
            AppAction::StopServer {
                installation: Some("SrvA".into()),
            },
        )
        .await
        .unwrap();
        assert!(
            wait_until_stopped(&state.server_manager, Duration::from_secs(10)).await,
            "the server must stop"
        );
        cleanup(&data_dir);
    }

    /// "Test" with Sodium, created through the dispatcher.
    async fn state_with_sodium() -> (PathBuf, ActionState) {
        let data_dir = temp_data_dir();
        let (catalog, files) = test_catalog();
        let mut state = test_state(data_dir.clone(), catalog, Arc::new(FakeFetcher::new(files)));
        let sodium = ModSpec {
            query: "Sodium".into(),
            version: None,
        };
        execute(&mut state, create_action("Test", vec![sodium]))
            .await
            .unwrap();
        (data_dir, state)
    }

    fn remove_sodium() -> AppAction {
        AppAction::RemoveMod {
            installation: "Test".into(),
            mod_name: "Sodium".into(),
        }
    }

    #[tokio::test]
    async fn an_edit_saves_one_short_lived_backup_per_turn_first() {
        let (data_dir, mut state) = state_with_sodium().await;
        assert!(
            short_lived::list_all(&data_dir).is_empty(),
            "creating needs no backup"
        );
        let mods_dir = installation::installation_dir(&data_dir, "Test").join("mods");
        let jar = std::fs::read_dir(&mods_dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .file_name();

        let result = execute(&mut state, remove_sodium()).await.unwrap();
        assert!(
            result.summary.contains("short-lived backup of 'Test'"),
            "{}",
            result.summary
        );
        let backups = short_lived::list_all(&data_dir);
        assert_eq!(backups.len(), 1);
        assert_eq!(backups[0].reason, "Before the assistant removed Sodium");
        assert!(
            backups[0].dir.join("files/mods").join(&jar).is_file(),
            "the backup holds the state before the change"
        );

        // A second change in the same turn reuses that backup.
        let add = AppAction::AddMod {
            installation: "Test".into(),
            query: "Sodium".into(),
            version: None,
        };
        execute(&mut state, add.clone()).await.unwrap();
        assert_eq!(short_lived::list_all(&data_dir).len(), 1);

        // The next turn starts over.
        state.backed_up.clear();
        execute(&mut state, remove_sodium()).await.unwrap();
        assert_eq!(short_lived::list_all(&data_dir).len(), 2);

        // Reading and creating never back up.
        execute(&mut state, AppAction::ListInstallations)
            .await
            .unwrap();
        assert_eq!(short_lived::list_all(&data_dir).len(), 2);
        cleanup(&data_dir);
    }

    #[tokio::test]
    async fn no_change_is_made_when_the_backup_fails() {
        let (data_dir, mut state) = state_with_sodium().await;
        let lock = restore_point::InstallationLock::acquire(&data_dir, "Test").unwrap();
        let err = execute(&mut state, remove_sodium()).await.unwrap_err();
        assert!(err.to_string().starts_with("Nothing was changed"), "{err}");
        drop(lock);
        let inst = installation::load_installation(&data_dir, "Test").unwrap();
        assert_eq!(inst.mods.len(), 1, "Sodium is still installed");
        assert!(short_lived::list_all(&data_dir).is_empty());
        cleanup(&data_dir);
    }

    #[tokio::test]
    async fn a_deleted_installation_can_be_restored() {
        let (data_dir, mut state) = state_with_sodium().await;
        let result = execute(
            &mut state,
            AppAction::DeleteInstallation {
                name: "Test".into(),
            },
        )
        .await
        .unwrap();
        let id = result.data.unwrap()["shortLivedBackup"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(!installation::installation_dir(&data_dir, "Test").exists());
        let backups = short_lived::list_all(&data_dir);
        assert_eq!(backups.len(), 1);
        assert_eq!(backups[0].reason, "Before the assistant deleted it");

        short_lived::restore(&data_dir, "Test", &id).unwrap();
        let inst = installation::load_installation(&data_dir, "Test").unwrap();
        assert_eq!(inst.mods.len(), 1, "it comes back with its mod");
        cleanup(&data_dir);
    }

    #[tokio::test]
    async fn delete_installation_removes_everything() {
        let data_dir = temp_data_dir();
        let (catalog, files) = test_catalog();
        let mut state = test_state(data_dir.clone(), catalog, Arc::new(FakeFetcher::new(files)));
        execute(
            &mut state,
            create_action(
                "Test",
                vec![
                    ModSpec {
                        query: "Sodium".into(),
                        version: None,
                    },
                    ModSpec {
                        query: "Lithium".into(),
                        version: None,
                    },
                ],
            ),
        )
        .await
        .unwrap();
        state.selected_installation = Some("Test".into());

        let result = execute(
            &mut state,
            AppAction::DeleteInstallation {
                name: "Test".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            result.summary,
            "Deleted installation 'Test' (2 mods, 0 resource packs). It is kept as a short-lived backup for 7 days and can be restored from Settings > Backups."
        );
        assert!(!installation::installation_dir(&data_dir, "Test").exists());
        assert!(
            state.selected_installation.is_none(),
            "the selection must be cleared"
        );
        // Deleting again → NotFound.
        let err = execute(
            &mut state,
            AppAction::DeleteInstallation {
                name: "Test".into(),
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            ActionError::Installation(installation::InstallationError::NotFound(_))
        ));
        cleanup(&data_dir);
    }

    // -- schemas and (de)serialization -----------------------------------------

    #[test]
    fn tool_schemas_cover_every_action() {
        let tools = all_tools();
        assert_eq!(tools.len(), 26);
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, action_names());
        for tool in &tools {
            assert!(!tool.description.is_empty());
            assert_eq!(tool.parameters["type"], "object");
            assert!(tool.parameters.get("properties").is_some());
        }
        // Required fields are declared.
        let create = tools
            .iter()
            .find(|t| t.name == "create_installation")
            .unwrap();
        assert_eq!(create.parameters["required"], serde_json::json!(["name"]));
        assert_eq!(
            create.parameters["properties"]["mods"]["items"]["required"],
            serde_json::json!(["query"])
        );
        assert_eq!(
            create.parameters["properties"]["mc_version"]["type"],
            "string"
        );
        let set = tools.iter().find(|t| t.name == "set_setting").unwrap();
        assert_eq!(
            set.parameters["properties"]["key"]["enum"],
            serde_json::json!(SettingKey::WIRE)
        );
        // Destructive marking.
        assert!(AppAction::DeleteInstallation { name: "x".into() }.needs_confirmation());
        assert!(!AppAction::RemoveMod {
            installation: "x".into(),
            mod_name: "y".into()
        }
        .needs_confirmation());
        assert_eq!(
            all_actions()
                .iter()
                .filter(|a| a.needs_confirmation())
                .count(),
            5
        );
    }

    #[test]
    fn from_tool_call_parses_each_action_and_rejects_garbage() {
        // Representative arguments, including nested mod specs.
        let action = AppAction::from_tool_call(
            "create_installation",
            r#"{"name":"T","mc_version":"1.21.4","server_enabled":true,"mods":[{"query":"Sodium"},{"query":"Lithium","version":"0.12.2"}]}"#,
        )
        .unwrap();
        assert_eq!(
            action,
            AppAction::CreateInstallation {
                name: "T".into(),
                mc_version: Some("1.21.4".into()),
                loader: None,
                server_enabled: true,
                mods: vec![
                    ModSpec {
                        query: "Sodium".into(),
                        version: None,
                    },
                    ModSpec {
                        query: "Lithium".into(),
                        version: Some("0.12.2".into()),
                    },
                ],
            }
        );

        // Defaults: unit variants without arguments, optional fields.
        assert_eq!(
            AppAction::from_tool_call("list_installations", "").unwrap(),
            AppAction::ListInstallations
        );
        assert_eq!(
            AppAction::from_tool_call("backup_all", "{}").unwrap(),
            AppAction::BackupAll
        );
        assert_eq!(
            AppAction::from_tool_call("play", "{}").unwrap(),
            AppAction::Play { installation: None }
        );
        assert_eq!(
            AppAction::from_tool_call("search_mods", r#"{"query":"sodium"}"#).unwrap(),
            AppAction::SearchMods {
                query: "sodium".into(),
                kind: SearchKind::Mod,
            }
        );
        assert_eq!(
            AppAction::from_tool_call("search_mods", r#"{"query":"sodium","kind":"resourcepack"}"#)
                .unwrap(),
            AppAction::SearchMods {
                query: "sodium".into(),
                kind: SearchKind::ResourcePack,
            }
        );

        // Unknown action name.
        let err = AppAction::from_tool_call("hack_the_planet", "{}").unwrap_err();
        assert!(matches!(err, ActionError::UnknownAction(ref n) if n == "hack_the_planet"));
        // Malformed JSON.
        let err = AppAction::from_tool_call("add_mod", "{nope").unwrap_err();
        assert!(matches!(err, ActionError::InvalidArguments { .. }));
        // A missing required parameter.
        let err = AppAction::from_tool_call("add_mod", r#"{"query":"sodium"}"#).unwrap_err();
        assert!(matches!(err, ActionError::InvalidArguments { .. }));
    }

    #[test]
    fn app_action_serde_round_trip() {
        for action in all_actions() {
            let value = serde_json::to_value(&action).unwrap();
            let back: AppAction = serde_json::from_value(value).unwrap();
            assert_eq!(back, action, "round trip failed for {}", action.name());
        }
        // The wire shape is {"name", "args"}.
        let value = serde_json::to_value(AppAction::Play {
            installation: Some("A".into()),
        })
        .unwrap();
        assert_eq!(value["name"], "play");
        assert_eq!(value["args"]["installation"], "A");
    }
}
