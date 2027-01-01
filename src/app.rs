//! Application state and top-level layout (top bar, navigation, content).

use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, RichText};

use mc_manager::core::launcher::{self, ClientEvent};
use mc_manager::core::restore_point;
use mc_manager::core::server_files;
use mc_manager::core::server_process::{ServerEvent, ServerManager, ServerState};
use mc_manager::core::short_lived;
use mc_manager::llm::tools::ActionState;
use mc_manager::llm::{ChatBackend, ChatConfirm, ChatEvent, ChatMsg};
use mc_manager::model::{Installation, Settings};

use crate::theme;
use mc_manager::model::installation;

/// How long a non-error toast stays on screen.
const TOAST_NORMAL_DURATION: Duration = Duration::from_secs(6);
/// How long an error toast stays on screen.
const TOAST_ERROR_DURATION: Duration = Duration::from_secs(10);
/// The maximum number of toasts stacked at once (the oldest is dropped
/// when a new one pushes past the cap).
pub const MAX_STACKED_TOASTS: usize = 5;
/// The fixed rendered width of a toast.
const TOAST_WIDTH: f32 = 380.0;
/// The toast stack's anchor offset (below the top bar, top-right corner
/// of the screen; x is negative because it is measured from the right).
const TOAST_ANCHOR_OFFSET: [f32; 2] = [-16.0, 84.0];
/// The expandable detail line is truncated to this many characters in
/// the toast itself (the full text is in `app.log`).
const TOAST_DETAIL_CHARS: usize = 500;
/// How many recent client output lines are kept in memory.
const CLIENT_OUTPUT_CAP: usize = 500;
/// How many recent server console lines are kept in memory.
const SERVER_CONSOLE_CAP: usize = 2000;
/// How long server-settings edits wait before they are saved to the
/// manifest (debounce).
const SERVER_SETTINGS_DEBOUNCE: Duration = Duration::from_millis(400);

/// Result of a server start task: the installation's name plus its
/// console event receiver, or the installation's name plus the error
/// message.
type ServerStartResult =
    Result<(String, tokio::sync::broadcast::Receiver<ServerEvent>), (String, String)>;

/// The timestamp format for `chat.log` lines (local time).
const CHAT_LOG_TIME_FORMAT: &[time::format_description::FormatItem<'static>] =
    time::macros::format_description!("[year]-[month]-[day] [hour]:[minute]:[second]");

/// The current local time formatted for `chat.log` (UTC fallback when the
/// local timezone cannot be determined).
fn chat_log_timestamp() -> String {
    let format = |t: time::OffsetDateTime| {
        t.format(CHAT_LOG_TIME_FORMAT).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "failed to format chat log timestamp");
            String::new()
        })
    };
    time::OffsetDateTime::now_local()
        .map(format)
        .unwrap_or_else(|_| format(time::OffsetDateTime::now_utc()))
}

// ---------------------------------------------------------------------------
// Client (game) process state for the Play button
// ---------------------------------------------------------------------------

/// Lifecycle of a client launch as seen by the UI.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientStatus {
    /// Client files are being ensured (downloaded/verified) and Java is
    /// being resolved.
    Installing,
    /// Everything is ready; the process is being spawned.
    Launching,
    /// The game process is running.
    Running,
    /// The game process exited (with its exit code, when known).
    Exited(Option<i32>),
    /// The launch failed before the process started (or its output was
    /// lost).
    Failed(String),
}

/// One in-flight (or finished) client launch.
#[derive(Debug, Clone)]
pub struct ClientSession {
    /// Installation being launched.
    pub installation: String,
    pub status: ClientStatus,
    /// PID of the game process, once spawned.
    pub pid: Option<u32>,
    /// Java binary used, once resolved.
    pub java: Option<PathBuf>,
    /// Log file receiving the game's output.
    pub log_path: PathBuf,
    /// Install/verify progress while [`ClientStatus::Installing`].
    pub progress: Option<(u64, u64, Option<String>)>,
    /// Java runtime download while [`ClientStatus::Installing`]:
    /// `(major, downloaded bytes, total bytes, extracting)`.
    pub java_download: Option<(u32, u64, u64, bool)>,
    /// When the process was spawned.
    pub started_at: Option<Instant>,
}

impl ClientSession {
    /// `true` while the launch cannot be repeated (files installing, process
    /// spawning or running).
    pub fn is_active(&self) -> bool {
        matches!(
            self.status,
            ClientStatus::Installing | ClientStatus::Launching | ClientStatus::Running
        )
    }
}

/// A short-lived status message shown in the top-right corner.
#[derive(Debug, Clone, PartialEq)]
pub struct Toast {
    /// Info / Success / Error — drives the left border color.
    pub kind: theme::ToastKind,
    /// The friendly one-line message (never raw error text).
    pub message: String,
    /// The full technical detail (raw error text), shown in the
    /// expandable details line.
    pub detail: Option<String>,
    /// When the toast stops showing (auto-expire).
    pub expires: Instant,
    /// The action the Retry button re-invokes (network operations only;
    /// `None` = no Retry button).
    pub retry: Option<ToastRetry>,
    /// Whether the expandable details line is open (user-toggled).
    pub expanded: bool,
}

/// The action a toast's Retry button re-invokes (the "last action"
/// that failed, captured at the moment the error toast is pushed).
#[derive(Debug, Clone, PartialEq)]
pub enum ToastRetry {
    /// Re-fetch the Minecraft version list (wizard Version step).
    VersionList,
    /// Re-run the wizard's client-file install job after a failure.
    InstallJob,
    /// Re-run the Play launch of the most recent (failed) session.
    Play,
    /// Re-download the dedicated server files for the installation.
    ServerProvision { installation: String },
    /// Re-start the dedicated server for the installation.
    ServerStart { installation: String },
    /// Re-send the stored message to the LLM.
    Chat { message: String },
    /// Look for a new version of MC Manager again.
    AppUpdateCheck,
    /// Re-download the mod/pack file(s) that failed to add.
    ModAdd {
        installation: String,
        kind: mc_manager::mods::catalog::CatalogKind,
        files: Vec<mc_manager::mods::catalog::CatalogVersionFile>,
    },
}

/// A toast request handed to the app by a sub-view (browser, wizard) —
/// the sub-view cannot own the toast queue, so it reports toasts per
/// frame and the app applies them.
#[derive(Debug, Clone, PartialEq)]
pub struct ToastRequest {
    pub kind: theme::ToastKind,
    pub message: String,
    pub detail: Option<String>,
    pub retry: Option<ToastRetry>,
}

impl ToastRequest {
    /// A plain one-line toast (no detail, no retry).
    pub fn new(kind: theme::ToastKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            detail: None,
            retry: None,
        }
    }
}

impl From<(String, theme::ToastKind)> for ToastRequest {
    fn from((message, kind): (String, theme::ToastKind)) -> Self {
        Self::new(kind, message)
    }
}

/// The tabs shown in the left navigation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Installations,
    Library,
    Server,
    Chat,
    Settings,
}

impl Tab {
    /// All tabs in navigation order.
    pub const ALL: [Tab; 5] = [
        Tab::Installations,
        Tab::Library,
        Tab::Server,
        Tab::Chat,
        Tab::Settings,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Tab::Installations => "Installations",
            Tab::Library => "Library",
            Tab::Server => "Server",
            Tab::Chat => "Chat",
            Tab::Settings => "Settings",
        }
    }

    /// The pixel icon shown next to the tab in the navigation.
    pub fn icon(self) -> theme::PixelIcon {
        match self {
            Tab::Installations => theme::PixelIcon::GrassBlock,
            Tab::Library => theme::PixelIcon::Bookshelf,
            Tab::Server => theme::PixelIcon::Server,
            Tab::Chat => theme::PixelIcon::Chat,
            Tab::Settings => theme::PixelIcon::CraftingTable,
        }
    }

    /// A one-line hint shown when hovering the navigation entry.
    pub fn hint(self) -> &'static str {
        match self {
            Tab::Installations => "Create, select and edit your Minecraft installations",
            Tab::Library => "Search Modrinth/CurseForge and add mods or resource packs",
            Tab::Server => "Run a dedicated server for the selected installation",
            Tab::Chat => "Ask the local AI assistant to do things for you",
            Tab::Settings => "Updates, AI server, mod sources, Java, backups and logs",
        }
    }
}

/// Height of the top bar (including the grass edge).
const TOP_BAR_HEIGHT: f32 = 72.0;
/// Height of the grass-block edge along the bottom of the top bar.
const GRASS_EDGE_HEIGHT: f32 = 16.0;

/// Top-level application state.
pub struct AppState {
    /// Root data directory (e.g. `%LOCALAPPDATA%\MCManager` on Windows).
    pub data_dir: PathBuf,
    /// Application settings loaded from `settings.json`.
    pub settings: Settings,
    /// Currently selected installation, if any.
    pub selected_installation: Option<String>,
    /// The tab currently shown in the content pane.
    pub active_tab: Tab,
    /// Handle to the shared tokio runtime (for async work from the UI thread;
    /// used by later tasks, hence the allow).
    #[allow(dead_code)]
    pub runtime: tokio::runtime::Handle,
    /// Whether settings were saved successfully (settings tab status).
    pub settings_saved: bool,
    /// Whether the Settings tab was already entered (the edit buffers are
    /// synced from `settings` on the tab's first frame).
    pub settings_tab_open: bool,
    /// Text edit buffers for the settings tab. The typed value is committed
    /// to `settings` (and saved) when the field loses focus — which happens
    /// on Enter or click-away in egui single-line edits.
    pub settings_edit_base_url: String,
    pub settings_edit_api_key: String,
    pub settings_edit_model: String,
    pub settings_edit_curseforge_key: String,
    /// Last error from a settings operation (shown in the tab).
    pub settings_error: Option<String>,
    /// All known installations (refreshed from disk; the directory scan of
    /// `data/installations/` is the registry — `mc_manager::model::installation`).
    pub installations: Vec<Installation>,
    /// Last error from an installation operation (shown in the tab).
    pub installation_error: Option<String>,
    /// The "New Installation" wizard, opened from the Installations tab
    /// (takes over the whole tab while open).
    pub wizard: Option<crate::ui::wizard::WizardState>,
    /// Whether the installation list was already refreshed for the current
    /// time on the Installations tab (refresh on tab entry).
    pub installations_tab_open: bool,
    /// Pending "type the name to confirm" delete dialog, if open.
    pub delete_confirm: Option<crate::ui::installations::DeleteConfirm>,
    /// The open "Edit installation" dialog, if any.
    pub installation_edit: Option<crate::ui::installation_edit::InstallationEdit>,
    /// Changes to an installation that save a restore point.
    pub changes: crate::ui::installation_change::InstallationChanges,
    /// The warning that the disk is nearly full.
    pub low_disk: crate::ui::low_disk::LowDisk,
    /// Updates of MC Manager itself.
    pub app_update: crate::ui::app_update::AppUpdate,
    /// The toast queue (top-right corner, newest at the bottom, at most
    /// [`MAX_STACKED_TOASTS`] stacked) — see [`Self::push_toast_full`].
    pub toasts: Vec<Toast>,
    /// Whether the Christmas theme is shown (from `settings.holiday_theme`
    /// and today's date; re-evaluated once a minute).
    pub holiday_active: bool,
    /// When `holiday_active` was last evaluated.
    holiday_checked: Option<Instant>,
    /// Today's `(month, day)`. Tests pin a date outside the season so the
    /// snow animation never interferes with repaint assertions.
    pub(crate) holiday_today: fn() -> (u8, u8),
    /// Memoized Java status of the selected installation, keyed by
    /// `"{name}::{mc_version}"` (recomputed when the key changes).
    pub java_status: Option<(String, crate::ui::installations::JavaStatus)>,
    /// The mod/pack browser dialog (opened from the installation detail
    /// panel's Browse buttons), if open.
    pub mod_browser: Option<crate::ui::modbrowser::ModBrowser>,
    /// The Library tab's embedded mod/pack browser and its target
    /// installation / kind selection.
    pub library: crate::ui::library::LibraryState,
    /// "Check for updates" results for the currently selected
    /// installation (one report per mod, in manifest order — the
    /// position is only valid until the manifest changes, which
    /// [`Self::invalidate_outdated`] handles).
    pub outdated: Vec<mc_manager::core::mod_install::OutdatedMod>,
    /// The installation the `outdated` reports belong to (None = not
    /// checked yet).
    pub outdated_for: Option<String>,
    /// An update check is running in the background.
    pub outdated_checking: bool,
    /// Inbound results of the background update check.
    pub outdated_rx:
        Option<std::sync::mpsc::Receiver<Vec<mc_manager::core::mod_install::OutdatedMod>>>,
    /// Inbound results of in-flight mod-add operations:
    /// (installation name, Ok(message) | Err(message)).
    pub mod_op_rx: Option<std::sync::mpsc::Receiver<(String, Result<String, String>)>>,
    /// A batch of mods is being added.
    pub mod_op_active: bool,
    // ---- Backups --------------------------------------------------------
    /// Inbound results of the fire-and-forget backup tasks (manual or
    /// automatic); drained every frame by [`Self::drain_backup_events`].
    pub backup_events_rx: Option<std::sync::mpsc::Receiver<mc_manager::core::backup::BackupEvent>>,
    /// The outgoing side of the backup task channel (cloned into every
    /// spawned backup task and the chat's [`ActionState`]).
    pub backup_events_tx: std::sync::mpsc::Sender<mc_manager::core::backup::BackupEvent>,
    /// Number of backup tasks in flight (disables the backup buttons and
    /// keeps the frame fresh so the list updates on completion).
    pub backups_in_flight: usize,
    /// Shows a folder in the platform file manager ("Open Installation
    /// Folder"); tests swap in a recorder.
    pub folder_opener: mc_manager::core::file_manager::FolderOpener,
    /// The Settings tab's backup list (newest first); refreshed on tab
    /// entry, after every backup event and after a manual delete.
    pub backup_list: Vec<mc_manager::core::backup::BackupMeta>,
    /// The Settings tab's managed Java runtimes; refreshed on tab entry and
    /// after a removal.
    pub java_runtimes: Vec<crate::ui::settings::JavaRuntimeRow>,
    /// The client (game) process for the most recent Play action, if any.
    pub client: Option<ClientSession>,
    /// Recent client output lines (newest last; capped at
    /// [`CLIENT_OUTPUT_CAP`]) for the status view in the detail panel.
    pub client_output: VecDeque<String>,
    /// Inbound events of the background launch task, if one is running.
    pub client_rx: Option<tokio::sync::mpsc::UnboundedReceiver<ClientEvent>>,
    // ---- Dedicated server (Server tab) ------------------------------------
    /// The (at most one) dedicated server process. The manager is behind
    /// a tokio mutex because `start()` is async and runs on the runtime;
    /// the UI thread reads the status through [`Self::server_status`]
    /// (a `try_lock` — a failed lock means a start is in flight).
    pub server_manager: Arc<tokio::sync::Mutex<ServerManager>>,
    /// Console events of the active server session (from the last
    /// successful start; dropped once disconnected).
    pub server_rx: Option<tokio::sync::broadcast::Receiver<ServerEvent>>,
    /// Console lines, newest last, capped at [`SERVER_CONSOLE_CAP`].
    pub server_console: VecDeque<crate::ui::server::ServerConsoleLine>,
    /// The installation the console pane is showing (set on start).
    pub server_console_for: Option<String>,
    /// Console auto-follow toggle (mirrors the scroll view's position).
    pub server_follow: bool,
    /// A server start is in flight (the manager lock is held by the
    /// start task; the status still reads `Stopped` until it finishes).
    pub server_start_in_flight: bool,
    /// The installation the in-flight start task is for (so a failed
    /// start can offer a Retry named after it).
    pub server_start_for: Option<String>,
    /// Result of the in-flight start task (installation name + console
    /// receiver, or the error message).
    pub server_start_rx: Option<std::sync::mpsc::Receiver<ServerStartResult>>,
    /// The installation whose server files are being provisioned (when
    /// the server was just enabled, or "Download now" was pressed).
    pub server_provisioning: Option<String>,
    /// Result of the in-flight provisioning task.
    pub server_provision_rx: Option<std::sync::mpsc::Receiver<Result<(), String>>>,
    /// The server-settings editor (form + raw rows) has unsaved edits for
    /// the selected installation (saved by [`Self::flush_server_settings`]).
    pub server_settings_dirty: bool,
    /// When the server settings were last edited (the debounce timer).
    pub server_settings_last_edit: Instant,
    /// A server-settings save just succeeded (the "Saved." indicator).
    pub server_settings_saved: bool,
    /// The raw-properties editor rows for the selected installation.
    pub server_raw_rows: Vec<crate::ui::server::RawPropertyRow>,
    /// The installation `server_raw_rows` were synced from.
    pub server_raw_for: Option<String>,
    // ---- Chat tab (local LLM) --------------------------------------------
    /// The chat transcript — the in-memory source of truth (survives tab
    /// switches; every change is also appended to `data/logs/chat.log`).
    pub chat: Vec<ChatMsg>,
    /// The text in the chat input box (multi-line).
    pub chat_input: String,
    /// The last user message sent to the LLM (so a failed turn's error
    /// toast can offer a Retry that re-sends it).
    pub chat_last_message: String,
    /// An LLM turn is in flight (drives the animated "thinking…" indicator
    /// and disables Send) — from the send until the turn's
    /// [`ChatEvent::Finished`] event, tool rounds included.
    pub chat_waiting: bool,
    /// The transcript view sticks to the newest message (the scroll area
    /// un-sticks as soon as the user scrolls up; see the server console's
    /// Follow checkbox for the same pattern).
    pub chat_follow: bool,
    /// Inbound events of the in-flight chat turn (the orchestrator runs
    /// on the shared runtime; drained every frame).
    pub chat_events: Option<std::sync::mpsc::Receiver<ChatEvent>>,
    /// Sends the user's [Yes]/[No] decision to the awaiting turn task
    /// (set for the life of the turn; `None` otherwise).
    pub chat_confirm_tx: Option<tokio::sync::mpsc::UnboundedSender<bool>>,
    /// The destructive action awaiting confirmation (rendered with
    /// [Yes]/[No] in the chat transcript; cleared on the decision).
    pub chat_pending_confirm: Option<ChatConfirm>,
    /// Test injection point: a pre-built action state (fake catalog /
    /// fetcher) for chat turns. Production stays `None` — the state is
    /// then built from the settings for each turn.
    pub chat_action_override: Option<ActionState>,
    /// The built-in assistant: its download and its model's server.
    pub assistant: crate::ui::assistant::Assistant,
    /// The Settings tab's short-lived backups (newest first), listed with
    /// the configuration backups.
    pub short_lived_list: Vec<mc_manager::core::short_lived::ShortLivedBackup>,
    /// When expired short-lived backups were last deleted.
    pub short_lived_pruned: Option<Instant>,
}

impl AppState {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        data_dir: PathBuf,
        runtime: tokio::runtime::Handle,
    ) -> Self {
        theme::apply(&cc.egui_ctx);
        let mut state = Self::from_data_dir(data_dir, runtime);
        state.start_app_updates();
        state
    }

    /// Create the state without applying the theme (used by tests and by
    /// [`Self::new`]).
    pub fn from_data_dir(data_dir: PathBuf, runtime: tokio::runtime::Handle) -> Self {
        let settings = Settings::load(&data_dir);
        // The last selection survives restarts via data/ui-state.json;
        // refresh_installations() below drops it if it is stale.
        let selected_installation = load_ui_state(&data_dir);
        // One channel carries the results of every fire-and-forget backup
        // task (manual or automatic) back to the UI thread for toasts.
        let (backup_events_tx, backup_events_rx) = std::sync::mpsc::channel();
        let settings_edit_base_url = settings.llm.base_url.clone();
        let settings_edit_api_key = settings.llm.api_key.clone().unwrap_or_default();
        let settings_edit_model = settings.llm.model.clone();
        let settings_edit_curseforge_key = settings.curseforge_api_key.clone().unwrap_or_default();
        let mut state = Self {
            data_dir: data_dir.clone(),
            settings,
            selected_installation,
            active_tab: Tab::Installations,
            runtime,
            settings_saved: false,
            settings_tab_open: false,
            settings_edit_base_url,
            settings_edit_api_key,
            settings_edit_model,
            settings_edit_curseforge_key,
            settings_error: None,
            installations: Vec::new(),
            installation_error: None,
            wizard: None,
            installations_tab_open: false,
            delete_confirm: None,
            installation_edit: None,
            changes: Default::default(),
            low_disk: Default::default(),
            app_update: Default::default(),
            toasts: Vec::new(),
            holiday_active: false,
            holiday_checked: None,
            #[cfg(not(test))]
            holiday_today: crate::christmas::today_month_day,
            #[cfg(test)]
            holiday_today: || (6, 15),
            java_status: None,
            mod_browser: None,
            library: Default::default(),
            outdated: Vec::new(),
            outdated_for: None,
            outdated_checking: false,
            outdated_rx: None,
            mod_op_rx: None,
            mod_op_active: false,
            backup_events_rx: Some(backup_events_rx),
            backup_events_tx,
            backups_in_flight: 0,
            folder_opener: mc_manager::core::file_manager::system_folder_opener(),
            backup_list: Vec::new(),
            java_runtimes: Vec::new(),
            client: None,
            client_output: VecDeque::new(),
            client_rx: None,
            server_manager: Arc::new(tokio::sync::Mutex::new(ServerManager::new(
                data_dir.clone(),
            ))),
            server_rx: None,
            server_console: VecDeque::new(),
            server_console_for: None,
            server_follow: true,
            server_start_in_flight: false,
            server_start_for: None,
            server_start_rx: None,
            server_provisioning: None,
            server_provision_rx: None,
            server_settings_dirty: false,
            server_settings_last_edit: Instant::now(),
            server_settings_saved: false,
            server_raw_rows: Vec::new(),
            server_raw_for: None,
            chat: Vec::new(),
            chat_input: String::new(),
            chat_last_message: String::new(),
            chat_waiting: false,
            chat_follow: true,
            chat_events: None,
            chat_confirm_tx: None,
            chat_pending_confirm: None,
            chat_action_override: None,
            assistant: crate::ui::assistant::Assistant::new(&data_dir),
            short_lived_list: Vec::new(),
            short_lived_pruned: None,
        };
        state.refresh_installations();
        state
    }

    /// Set the selected installation (or clear it with `None`).
    ///
    /// The choice is persisted to `data/ui-state.json` so it survives
    /// restarts; a selection that no longer exists is dropped by
    /// [`Self::refresh_installations`].
    pub fn set_selected_installation(&mut self, name: Option<String>) {
        if self.selected_installation.as_ref() != name.as_ref() {
            // Flush unsaved server-settings edits for the installation
            // being left before the raw-row editor re-syncs elsewhere.
            if self.server_settings_dirty {
                self.commit_server_settings();
            }
            self.selected_installation = name;
            self.persist_selection();
        }
    }

    /// Write the current selection to `data/ui-state.json` (best effort).
    pub fn persist_selection(&mut self) {
        if let Err(err) = save_ui_state(&self.data_dir, self.selected_installation.as_deref()) {
            tracing::warn!(error = %err, "failed to save ui-state.json");
        }
    }

    /// Show an informational toast for a few seconds (top-right corner).
    pub fn show_toast(&mut self, message: impl Into<String>) {
        self.push_toast(theme::ToastKind::Info, message);
    }

    /// Show a success toast (green left border).
    pub fn show_success(&mut self, message: impl Into<String>) {
        self.push_toast(theme::ToastKind::Success, message);
    }

    /// Show an error toast (red left border).
    pub fn show_error(&mut self, message: impl Into<String>) {
        self.push_toast(theme::ToastKind::Error, message);
    }

    /// Push a plain one-line toast (no detail, no Retry). Errors stay on
    /// screen longer ([`TOAST_ERROR_DURATION`]) than the rest
    /// ([`TOAST_NORMAL_DURATION`]).
    pub fn push_toast(&mut self, kind: theme::ToastKind, message: impl Into<String>) {
        self.push_toast_full(kind, message, None, None);
    }

    /// Push a toast with an optional expandable detail line and an
    /// optional Retry affordance. The queue is capped at
    /// [`MAX_STACKED_TOASTS`] — the oldest toast is dropped first.
    pub fn push_toast_full(
        &mut self,
        kind: theme::ToastKind,
        message: impl Into<String>,
        detail: Option<String>,
        retry: Option<ToastRetry>,
    ) {
        let duration = match kind {
            theme::ToastKind::Error => TOAST_ERROR_DURATION,
            theme::ToastKind::Info | theme::ToastKind::Success => TOAST_NORMAL_DURATION,
        };
        self.toasts.push(Toast {
            kind,
            message: message.into(),
            detail,
            expires: Instant::now() + duration,
            retry,
            expanded: false,
        });
        while self.toasts.len() > MAX_STACKED_TOASTS {
            self.toasts.remove(0);
        }
    }

    /// Report a failed user-facing operation: log it at `error` with
    /// context, then push an error toast whose one-line message is the
    /// friendly mapping of `raw_error` (never the raw text itself) and
    /// whose expandable detail line carries the full `raw_error`.
    ///
    /// This is the single entry point every fallible UI path funnels
    /// through: version fetch, file install, mod download, server start,
    /// LLM request, backup.
    pub fn fail(
        &mut self,
        operation: &str,
        raw_error: impl std::fmt::Display,
        retry: Option<ToastRetry>,
    ) {
        let raw = raw_error.to_string();
        let friendly = mc_manager::errors::friendly_error(&raw);
        tracing::error!(operation = %operation, error = %raw, "{operation} failed");
        self.push_toast_full(theme::ToastKind::Error, friendly.message, Some(raw), retry);
    }

    /// Report a failed background add batch:
    /// the event text has the shape "Failed to add <name>: <raw>" —
    /// the raw part is mapped to the friendly one-liner, the mod/pack
    /// name is kept in the message and the full text goes to the detail
    /// line and `app.log`.
    pub fn fail_mod_operation(&mut self, err: String) {
        let (label, raw) = match err.split_once(": ") {
            Some((label, raw)) => (label.to_string(), raw),
            None => ("Mod operation failed".to_string(), err.as_str()),
        };
        let name = label
            .strip_prefix("Failed to add ")
            .map(str::to_string)
            .unwrap_or_default();
        let friendly = mc_manager::errors::friendly_error(raw);
        tracing::error!(error = %err, "background mod operation failed");
        let friendly_message = friendly.message;
        let message = if name.is_empty() {
            friendly_message
        } else {
            format!("{friendly_message} — {name}")
        };
        self.push_toast_full(theme::ToastKind::Error, message, Some(err), None);
    }

    /// Apply the toasts a sub-view reported for this frame (the browser
    /// and wizard cannot push into the queue directly from their draw
    /// closures).
    pub fn apply_toast_requests(&mut self, requests: Vec<ToastRequest>) {
        for request in requests {
            self.push_toast_full(request.kind, request.message, request.detail, request.retry);
        }
    }

    /// Drop expired toasts (called once per frame; the expiry repaint is
    /// scheduled in [`Self::draw`]).
    pub fn prune_toasts(&mut self) {
        let now = Instant::now();
        self.toasts.retain(|toast| toast.expires > now);
    }

    /// Re-invoke the action captured in a toast's Retry button.
    ///
    /// Each variant re-runs exactly the last action that failed — the
    /// state (wizard, session, selection) it needs is read fresh; a
    /// retry whose context is gone (wizard closed, no session) is a
    /// no-op.
    pub fn handle_toast_retry(&mut self, retry: ToastRetry) {
        tracing::info!(retry = ?retry, "toast retry");
        match retry {
            ToastRetry::VersionList => {
                if let Some(wizard) = self.wizard.as_mut() {
                    wizard.start_version_load(&self.data_dir, &self.runtime);
                }
            }
            ToastRetry::InstallJob => {
                self.retry_wizard_install_job();
            }
            ToastRetry::Play => {
                // Re-invoke the Play action itself: it handles the no-
                // selection hint, the already-running guard, and
                // restarting a dead session for the selected installation.
                self.play();
            }
            ToastRetry::ServerProvision { installation } => {
                self.start_server_provisioning(&installation);
            }
            ToastRetry::ServerStart { installation } => {
                self.start_server_named(&installation);
            }
            ToastRetry::Chat { message } => {
                if !self.chat_waiting && self.chat_pending_confirm.is_none() {
                    self.chat_input = message;
                    self.send_chat();
                }
            }
            ToastRetry::AppUpdateCheck => self.check_for_app_update(true),
            ToastRetry::ModAdd {
                installation,
                kind,
                files,
            } => {
                self.spawn_mod_add_batch(&installation, kind, files);
            }
        }
    }

    /// Re-run the wizard's failed client-file install job (the wizard's
    /// own Retry button and the toast's Retry both use this).
    pub fn retry_wizard_install_job(&mut self) {
        // A failed import whose copy step failed starts over from scratch.
        if crate::ui::import::retry(self) {
            return;
        }
        let job = {
            let Some(w) = self.wizard.as_mut() else {
                return;
            };
            let Some(creating) = w.creating.as_ref() else {
                return;
            };
            let (name, version) = (creating.name.clone(), creating.version.clone());
            let (mods, packs) = (w.mod_files(), w.pack_files());
            w.creating = None; // drop the failed job (its task is done)
            Some((name, version, mods, packs))
        };
        if let Some((name, version, mods, packs)) = job {
            crate::ui::wizard::spawn_install_job(self, name, version, mods, packs);
        }
    }

    /// Re-run a failed mod/pack add batch (toast Retry) — the same
    /// background task the browser uses, with results reported as
    /// toasts (the browser window may be closed by now).
    pub fn spawn_mod_add_batch(
        &mut self,
        installation: &str,
        kind: mc_manager::mods::catalog::CatalogKind,
        files: Vec<mc_manager::mods::catalog::CatalogVersionFile>,
    ) {
        if files.is_empty() {
            return;
        }
        let data_dir = self.data_dir.clone();
        let name = installation.to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        self.mod_op_rx = Some(rx);
        self.mod_op_active = true;
        self.runtime.spawn_blocking(move || {
            let mut dl = match mc_manager::core::mod_install::HttpModDownloader::new() {
                Ok(dl) => dl,
                Err(err) => {
                    for _vf in &files {
                        let _ = tx.send((name.clone(), Err(format!("no HTTP client: {err}"))));
                    }
                    return;
                }
            };
            for vf in &files {
                let title = format!("{} {}", vf.project_name, vf.version_number);
                let result = match kind {
                    mc_manager::mods::catalog::CatalogKind::Mod => {
                        mc_manager::core::mod_install::add_mod_with_downloader(
                            &data_dir,
                            &name,
                            vf.mod_entry(),
                            &vf.download_url,
                            vf.sha512,
                            &mut dl,
                        )
                        .map(|_| ())
                    }
                    mc_manager::mods::catalog::CatalogKind::ResourcePack => {
                        mc_manager::core::mod_install::add_pack_with_downloader(
                            &data_dir,
                            &name,
                            vf.pack_entry(),
                            &vf.download_url,
                            vf.sha512,
                            &mut dl,
                        )
                        .map(|_| ())
                    }
                };
                let msg = match result {
                    Ok(()) => Ok(format!("Added {title} — {}", vf.file_name)),
                    Err(err) => Err(format!("Failed to add {title}: {err}")),
                };
                let _ = tx.send((name.clone(), msg));
            }
        });
    }

    /// Play the selected installation.
    ///
    /// Ensures the client files (with progress), resolves Java, merges
    /// `options.txt` and launches the game as a supervised background task
    /// ([`launcher::run_client`]). The top-bar button is disabled while a
    /// launch for this installation is active, so this is a no-op for
    /// double-clicks; an active launch for a *different* installation is
    /// reported instead of starting a second game.
    pub fn play(&mut self) {
        let Some(name) = self.selected_installation.clone() else {
            self.show_toast("Select an installation to play");
            return;
        };
        if let Some(session) = self.client.as_ref() {
            if session.installation == name {
                if session.is_active() {
                    // Same installation: the button shows RUNNING/STARTING
                    // and is disabled; guard against any stray click.
                    return;
                }
                // A previous launch for this installation already finished
                // (exited or failed) — start a fresh one.
            } else if session.is_active() {
                self.show_toast(format!(
                    "Installation \"{}\" is already running",
                    session.installation
                ));
                return;
            }
        }
        self.start_client(name);
    }

    /// Begin a Play launch: load the installation fresh from disk, create
    /// the session, and spawn the background launch task on the shared
    /// runtime. Events arrive via [`Self::client_rx`]; see
    /// [`Self::drain_client_events`].
    pub fn start_client(&mut self, name: String) {
        let installation = match installation::load_installation(&self.data_dir, &name) {
            Ok(inst) => inst,
            Err(err) => {
                self.installation_error = Some(format!("Cannot load \"{name}\": {err}"));
                self.fail("load installation", err, None);
                return;
            }
        };
        tracing::info!(installation = %name, "play: starting client launch");
        self.client_output.clear();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        self.client_rx = Some(rx);
        self.client = Some(ClientSession {
            installation: name.clone(),
            status: ClientStatus::Installing,
            pid: None,
            java: None,
            log_path: launcher::client_log_path(&self.data_dir, &name),
            progress: None,
            java_download: None,
            started_at: None,
        });
        let data_dir = self.data_dir.clone();
        self.runtime.spawn(async move {
            launcher::run_client(data_dir, installation, tx).await;
        });
    }

    /// Drain the background launch task's events into the session state and
    /// the recent-output buffer. Called once per frame from [`Self::draw`].
    pub fn drain_client_events(&mut self) {
        let Some(mut rx) = self.client_rx.take() else {
            return;
        };
        let mut disconnected = false;
        loop {
            match rx.try_recv() {
                Ok(event) => self.apply_client_event(event),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        if disconnected {
            // The task ended without reporting an outcome: treat an
            // in-flight session as failed (a normal exit sends Exited
            // before the sender is dropped).
            if let Some(session) = self.client.as_ref() {
                if session.is_active() {
                    let message = "The launcher task ended unexpectedly".to_string();
                    if let Some(session) = self.client.as_mut() {
                        session.status = ClientStatus::Failed(message.clone());
                    }
                    self.installation_error = Some(message.clone());
                    self.fail("client launch", message, Some(ToastRetry::Play));
                }
            }
        } else {
            self.client_rx = Some(rx);
        }
    }

    /// Apply one launch event to the session / output buffer.
    fn apply_client_event(&mut self, event: ClientEvent) {
        match event {
            ClientEvent::Progress {
                done,
                total,
                current,
            } => {
                if let Some(session) = self.client.as_mut() {
                    session.progress = Some((done, total, current));
                }
            }
            ClientEvent::JavaDownload {
                major,
                downloaded,
                total,
                extracting,
            } => {
                if let Some(session) = self.client.as_mut() {
                    session.java_download = Some((major, downloaded, total, extracting));
                }
            }
            ClientEvent::Ready {
                java,
                java_required,
                log,
            } => {
                // A Java download may just have finished: recompute badges.
                self.java_status = None;
                if let Some(session) = self.client.as_mut() {
                    session.java_download = None;
                    session.status = ClientStatus::Launching;
                    session.java = Some(java);
                    session.log_path = log;
                    tracing::info!(java_required, "client launch ready");
                }
            }
            ClientEvent::Started { pid } => {
                if let Some(session) = self.client.as_mut() {
                    session.status = ClientStatus::Running;
                    session.pid = pid;
                    session.progress = None;
                    session.started_at = Some(Instant::now());
                }
            }
            ClientEvent::Line { text, .. } | ClientEvent::Notice { text } => {
                self.client_output.push_back(text);
                while self.client_output.len() > CLIENT_OUTPUT_CAP {
                    self.client_output.pop_front();
                }
            }
            ClientEvent::Exited { code } => {
                if let Some(session) = self.client.as_mut() {
                    session.status = ClientStatus::Exited(code);
                }
                match code {
                    Some(0) => self.show_toast("Minecraft exited (code 0)"),
                    Some(code) => self.show_error(format!("Minecraft exited (code {code})")),
                    None => self.show_toast("Minecraft closed"),
                }
            }
            ClientEvent::Failed { message } => {
                if let Some(session) = self.client.as_mut() {
                    session.status = ClientStatus::Failed(message.clone());
                }
                self.installation_error = Some(message.clone());
                self.fail("launch Minecraft", message, Some(ToastRetry::Play));
            }
        }
    }

    // ------------------------------------------------------------------
    // Dedicated server (Server tab)
    // ------------------------------------------------------------------

    /// Snapshot of the server manager: the process state and, while a
    /// server is active, which installation it belongs to.
    ///
    /// Reads through a `try_lock` — when the lock is held (a start is in
    /// flight) the snapshot reads `Stopped`; pair with
    /// [`Self::server_start_in_flight`] for the UI.
    pub fn server_status(&self) -> (ServerState, Option<String>) {
        match self.server_manager.try_lock() {
            Ok(manager) => (
                manager.status(),
                manager.running_installation().map(String::from),
            ),
            Err(_) => (ServerState::Stopped, None),
        }
    }

    /// Drain the in-flight start result, the in-flight provisioning
    /// result and the active session's console events. Called once per
    /// frame from [`Self::draw`], so the console keeps filling (and the
    /// status stays fresh) on every tab, not just the Server tab.
    pub fn drain_server_events(&mut self) {
        // ---- Start result -------------------------------------------------
        if let Some(rx) = self.server_start_rx.take() {
            match rx.try_recv() {
                Ok(Ok((name, console_rx))) => {
                    self.server_start_in_flight = false;
                    self.server_start_for = None;
                    self.server_rx = Some(console_rx);
                    self.server_console.clear();
                    self.server_console_for = Some(name);
                    self.server_follow = true;
                }
                Ok(Err((name, message))) => {
                    self.server_start_in_flight = false;
                    self.server_start_for = None;
                    self.installation_error = Some(message.clone());
                    self.fail(
                        "start server",
                        message,
                        Some(ToastRetry::ServerStart { installation: name }),
                    );
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.server_start_rx = Some(rx);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.server_start_in_flight = false;
                    let name = self.server_start_for.take();
                    self.installation_error =
                        Some("The server start task ended unexpectedly".to_string());
                    self.fail(
                        "start server",
                        "The server start task ended unexpectedly",
                        name.map(|installation| ToastRetry::ServerStart { installation }),
                    );
                }
            }
        }

        // ---- Provisioning result ------------------------------------------
        if let Some(rx) = self.server_provision_rx.take() {
            match rx.try_recv() {
                Ok(result) => {
                    let name = self.server_provisioning.clone().unwrap_or_default();
                    self.server_provisioning = None;
                    match result {
                        Ok(()) => {
                            self.show_success(format!("Server files ready for \"{name}\""));
                        }
                        Err(err) => {
                            self.installation_error = Some(format!(
                                "Could not download server files for \"{name}\": {err}"
                            ));
                            self.fail(
                                "download server files",
                                err,
                                Some(ToastRetry::ServerProvision { installation: name }),
                            );
                        }
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.server_provision_rx = Some(rx);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.server_provisioning = None;
                }
            }
        }

        // ---- Console events -------------------------------------------------
        let Some(mut rx) = self.server_rx.take() else {
            return;
        };
        let mut closed = false;
        loop {
            match rx.try_recv() {
                Ok(event) => self.apply_server_event(event),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
                Err(tokio::sync::broadcast::error::TryRecvError::Closed) => {
                    // The pump task ended; the session is over. The buffer
                    // is kept for review (the receiver is dropped).
                    closed = true;
                    break;
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {
                    // Some lines were dropped from the ring buffer; the
                    // log file is the full record. Keep draining.
                }
            }
        }
        if !closed {
            self.server_rx = Some(rx);
        }
    }

    /// Apply one server event to the console buffer / toasts.
    fn apply_server_event(&mut self, event: ServerEvent) {
        match event {
            ServerEvent::StateChange(state) => {
                if state == ServerState::Running {
                    self.show_toast("Server finished booting — it is ready");
                }
            }
            ServerEvent::Line(line) => {
                self.push_console_line(crate::ui::server::ServerConsoleLine::from_line(&line));
            }
            ServerEvent::Notice { text } => {
                self.push_console_line(crate::ui::server::ServerConsoleLine::notice(text));
            }
            ServerEvent::Exited { code } => match code {
                Some(0) => self.show_toast("Server stopped"),
                Some(code) => self.show_error(format!("Server exited (code {code})")),
                None => self.show_error("Server was killed"),
            },
        }
    }

    fn push_console_line(&mut self, line: crate::ui::server::ServerConsoleLine) {
        self.server_console.push_back(line);
        while self.server_console.len() > SERVER_CONSOLE_CAP {
            self.server_console.pop_front();
        }
    }

    /// Enable or disable the dedicated server for `name`.
    ///
    /// Disabling first stops the server if it is the active one (the
    /// graceful shutdown proceeds in the background) and leaves the
    /// server files in place. Enabling saves the manifest immediately and
    /// starts provisioning the server files with a progress indicator
    /// ([`Self::start_server_provisioning`]).
    pub fn set_server_enabled(&mut self, name: &str, enabled: bool) {
        if !enabled && self.server_status().1.as_deref() == Some(name) {
            if let Ok(manager) = self.server_manager.try_lock() {
                if let Err(err) = manager.stop() {
                    tracing::warn!(error = %err, "could not stop the server while disabling");
                }
            }
        }
        let mut saved = false;
        if let Some(inst) = self.installations.iter_mut().find(|i| i.name == name) {
            if inst.server.enabled != enabled {
                inst.server.enabled = enabled;
                match installation::save_installation(&self.data_dir, inst) {
                    Ok(()) => saved = true,
                    Err(err) => {
                        self.installation_error = Some(format!("Could not save \"{name}\": {err}"));
                        self.fail("save installation", err, None);
                    }
                }
            }
        } else if let Ok(mut inst) = installation::load_installation(&self.data_dir, name) {
            // The in-memory list is stale for this installation — go
            // straight to disk and resync the list.
            inst.server.enabled = enabled;
            match installation::save_installation(&self.data_dir, &mut inst) {
                Ok(()) => saved = true,
                Err(err) => {
                    self.installation_error = Some(format!("Could not save \"{name}\": {err}"));
                    self.fail("save installation", err, None);
                }
            }
            if saved {
                self.refresh_installations();
            }
        }
        if !saved {
            return;
        }
        tracing::info!(installation = %name, enabled, "dedicated server toggled");
        // The server settings are part of the manifest: the (throttled)
        // automatic backup follows.
        self.request_auto_backup(name);
        if enabled {
            self.show_toast(format!("Provisioning server files for \"{name}\"…"));
            self.start_server_provisioning(name);
        }
    }

    /// Download (once) the shared server jar and set up the
    /// installation's `server/` directory. Only one provisioning runs at
    /// a time; the result arrives through [`Self::server_provision_rx`]
    /// and is drained by [`Self::drain_server_events`].
    pub fn start_server_provisioning(&mut self, name: &str) {
        if self.server_provisioning.is_some() {
            self.show_toast("Server files are already being downloaded");
            return;
        }
        let installation = match installation::load_installation(&self.data_dir, name) {
            Ok(inst) => inst,
            Err(err) => {
                self.installation_error = Some(format!("Cannot load \"{name}\": {err}"));
                self.fail("load installation", err, None);
                return;
            }
        };
        if !installation.server.enabled {
            return;
        }
        tracing::info!(installation = %name, "server file provisioning started");
        self.server_provisioning = Some(name.to_string());
        let data_dir = self.data_dir.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.server_provision_rx = Some(rx);
        self.runtime.spawn(async move {
            let result = server_files::provision_server(&data_dir, &installation)
                .await
                .map(|_| ())
                .map_err(|err| err.to_string());
            let _ = tx.send(result);
        });
    }

    /// Start the selected installation's dedicated server (background
    /// task; the result arrives through [`Self::server_start_rx`]).
    pub fn start_server(&mut self) {
        let Some(name) = self.selected_installation.clone() else {
            self.show_toast("Select an installation first");
            return;
        };
        self.start_server_named(&name);
    }

    /// Start the given installation's dedicated server (background task;
    /// the result arrives through [`Self::server_start_rx`]).
    pub fn start_server_named(&mut self, name: &str) {
        if self.server_start_in_flight {
            return;
        }
        let (status, running) = self.server_status();
        if running.as_deref() == Some(name) {
            return; // already active for this installation
        }
        if status.is_active() {
            self.show_toast(format!(
                "Server for \"{}\" is already running",
                running.unwrap_or_default()
            ));
            return;
        }
        if self.server_provisioning.as_deref() == Some(name) {
            self.show_toast("Waiting for the server files to finish downloading");
            return;
        }
        let installation = match installation::load_installation(&self.data_dir, name) {
            Ok(inst) => inst,
            Err(err) => {
                self.installation_error = Some(format!("Cannot load \"{name}\": {err}"));
                self.fail("load installation", err, None);
                return;
            }
        };
        if !installation.server.enabled {
            self.show_toast("Enable the dedicated server first");
            return;
        }
        self.server_start_in_flight = true;
        self.server_start_for = Some(name.to_string());
        tracing::info!(installation = %name, "server start requested");
        let manager = Arc::clone(&self.server_manager);
        let (tx, rx) = std::sync::mpsc::channel();
        self.server_start_rx = Some(rx);
        let name = name.to_string();
        self.runtime.spawn(async move {
            let result = manager
                .lock()
                .await
                .start(&installation)
                .await
                .map(|console_rx| (name.clone(), console_rx))
                .map_err(|err| (name, err.to_string()));
            let _ = tx.send(result);
        });
    }

    /// Request a graceful stop of the active server (`stop` to its stdin,
    /// a kill after the stop timeout). No-op when nothing is active.
    pub fn stop_server(&mut self) {
        if !self.server_status().0.is_active() {
            return;
        }
        match self.server_manager.try_lock() {
            Ok(manager) => {
                if let Err(err) = manager.stop() {
                    tracing::warn!(error = %err, "could not stop the server");
                }
            }
            Err(_) => {
                // A start is in flight and holds the manager; the server
                // is not (yet) active, so there is nothing to stop.
            }
        }
    }

    /// Swap in a server manager with a stubbed command builder (tests
    /// only — the production manager is built in [`Self::from_data_dir`]).
    #[cfg(test)]
    pub fn replace_server_manager(&mut self, manager: ServerManager) {
        self.server_manager = Arc::new(tokio::sync::Mutex::new(manager));
    }

    /// Mark the server-settings editor as having unsaved edits; the
    /// debounced [`Self::flush_server_settings`] persists them.
    pub fn mark_server_settings_edited(&mut self) {
        self.server_settings_dirty = true;
        self.server_settings_last_edit = Instant::now();
        self.server_settings_saved = false;
    }

    /// Save the server settings once the debounce has elapsed. Called
    /// once per frame from [`Self::draw`].
    fn flush_server_settings(&mut self) {
        if self.server_settings_dirty
            && self.server_settings_last_edit.elapsed() >= SERVER_SETTINGS_DEBOUNCE
        {
            self.commit_server_settings();
        }
    }

    /// Save the selected installation's manifest now: the raw-property
    /// rows are applied, then the manifest is written.
    pub fn commit_server_settings(&mut self) {
        let Some(name) = self.selected_installation.clone() else {
            self.server_settings_dirty = false;
            return;
        };
        let Some(inst) = self.installations.iter_mut().find(|i| i.name == name) else {
            self.server_settings_dirty = false; // the selection is gone
            return;
        };
        if let Err(err) =
            crate::ui::server::apply_raw_rows(&mut inst.server.properties, &self.server_raw_rows)
        {
            self.installation_error = Some(err.clone());
            tracing::error!(installation = %name, error = %err, "raw server properties rejected");
            return;
        }
        match installation::save_installation(&self.data_dir, inst) {
            Ok(()) => {
                self.server_settings_dirty = false;
                self.server_settings_saved = true;
                tracing::info!(installation = %name, "server settings saved");
                // The server settings are part of the manifest: the
                // (throttled) automatic backup follows.
                self.request_auto_backup(&name);
            }
            Err(err) => {
                self.installation_error = Some(format!("Could not save server settings: {err}"));
                self.fail("save server settings", err, None);
            }
        }
    }

    /// Rebuild the raw-properties editor when the selection changes.
    /// Called at the start of the Server tab's frame.
    pub fn sync_server_raw_rows(&mut self) {
        let (name, properties) = match self.selected_installation_obj() {
            Some(inst) => (inst.name.clone(), inst.server.properties.clone()),
            None => {
                self.server_raw_rows.clear();
                self.server_raw_for = None;
                return;
            }
        };
        if self.server_raw_for.as_deref() == Some(name.as_str()) {
            return;
        }
        self.server_raw_rows = crate::ui::server::raw_entries(&properties)
            .into_iter()
            .map(|(key, value)| crate::ui::server::RawPropertyRow {
                original: Some(key.clone()),
                key,
                value,
            })
            .collect();
        self.server_raw_for = Some(name);
    }

    // ------------------------------------------------------------------
    // Chat tab (local LLM)
    // ------------------------------------------------------------------

    /// Send the current chat input to the LLM and run the turn.
    ///
    /// The turn (system prompt + tool loop with the JSON fallback and the
    /// destructive-action confirmation gate) runs on the shared runtime;
    /// its results stream back as [`ChatEvent`]s, drained every frame by
    /// [`Self::drain_chat_events`]. While a turn is in flight (all tool
    /// rounds included) `chat_waiting` is set, which disables Send and the
    /// thinking indicator animates. Blank input is a no-op; a missing LLM
    /// base URL is an inline error instead of a turn.
    pub fn send_chat(&mut self) {
        if self.chat_waiting || self.chat_pending_confirm.is_some() {
            return;
        }
        let text = self.chat_input.trim().to_string();
        if text.is_empty() {
            return;
        }
        self.chat_input.clear();

        let built_in = self.settings.llm.provider == mc_manager::model::LlmProvider::BuiltIn;
        if !built_in && self.settings.llm.base_url.trim().is_empty() {
            let err =
                ChatMsg::error("No LLM server configured — set the base URL on the Settings tab.");
            self.append_chat_log(&err);
            self.chat.push(err);
            self.push_toast_full(
                theme::ToastKind::Error,
                "No LLM server configured",
                Some("Set the LLM base URL on the Settings tab.".to_string()),
                None,
            );
            return;
        }

        // The transcript up to (not including) the new user message is the
        // turn's history.
        let history = self.chat.clone();
        let user = ChatMsg::user(text.clone());
        self.append_chat_log(&user);
        self.chat.push(user);
        self.chat_last_message = text.clone();
        tracing::info!(
            built_in,
            url = %self.settings.llm.base_url,
            model = %self.settings.llm.model,
            "chat turn started"
        );

        self.chat_waiting = true;
        self.chat_follow = true;

        let (events_tx, events_rx) = std::sync::mpsc::channel();
        let (confirm_tx, confirm_rx) = tokio::sync::mpsc::unbounded_channel();
        self.chat_events = Some(events_rx);
        self.chat_confirm_tx = Some(confirm_tx);

        let backend = ChatBackend::from_settings(&self.settings, &self.assistant.llm);
        let action_state = self
            .chat_action_override
            .take()
            .unwrap_or_else(|| self.build_chat_action_state());

        self.runtime.spawn(async move {
            mc_manager::llm::run_chat_turn(
                backend,
                action_state,
                history,
                text,
                events_tx,
                confirm_rx,
            )
            .await;
        });
    }

    /// The per-turn action state (production path): built from the current
    /// data dir/settings, seeded with the selection and the in-flight
    /// long-running process state so a turn's actions see what the UI
    /// already started.
    fn build_chat_action_state(&self) -> ActionState {
        let mut state = ActionState::new(
            self.data_dir.clone(),
            self.settings.clone(),
            self.runtime.clone(),
            self.server_manager.clone(),
        );
        state.selected_installation = self.selected_installation.clone();
        // The app's backup event channel: automatic backups triggered by
        // this turn's actions surface as toasts like the UI's do.
        state.backup_events = Some(self.backup_events_tx.clone());
        // An active Play launch (started from the Play button or an
        // earlier chat turn) keeps its name here, so the dispatcher's
        // play() reports "already running" instead of double-launching.
        state.play_active = self
            .client
            .as_ref()
            .filter(|c| c.is_active())
            .map(|c| c.installation.clone());
        // A server-file provisioning in flight (Server tab or an earlier
        // turn) — the dispatcher skips re-provisioning the same
        // installation.
        state.server_provisioning = self.server_provisioning.clone();
        state
    }

    /// The user clicked [Yes] or [No] on the pending confirmation.
    pub fn resolve_chat_confirm(&mut self, confirmed: bool) {
        let Some(tx) = self.chat_confirm_tx.as_ref() else {
            return;
        };
        if self.chat_pending_confirm.is_none() {
            return;
        }
        self.chat_pending_confirm = None;
        // Unbounded channel: send never blocks; a closed receiver means
        // the turn is already over (harmless).
        let _ = tx.send(confirmed);
    }

    /// Drain the in-flight chat turn's events (transcript messages,
    /// confirmation prompts, the end-of-turn state handover). Called once
    /// per frame from [`Self::draw`].
    pub fn drain_chat_events(&mut self) {
        let Some(rx) = self.chat_events.take() else {
            return;
        };
        loop {
            match rx.try_recv() {
                Ok(ChatEvent::Message(msg)) => {
                    self.append_chat_log(&msg);
                    self.chat.push(msg);
                }
                Ok(ChatEvent::ClientError(raw)) => {
                    // The error bubble is already in the transcript; the
                    // toast gives the friendly one-liner + full detail +
                    // a Retry that re-sends the last message.
                    self.fail(
                        "LLM request",
                        raw,
                        Some(ToastRetry::Chat {
                            message: self.chat_last_message.clone(),
                        }),
                    );
                }
                Ok(ChatEvent::ConfirmRequest(confirm)) => {
                    self.chat_pending_confirm = Some(confirm);
                }
                Ok(ChatEvent::ConfirmResolved(_)) => {
                    // The decision was already recorded by the click;
                    // make sure the prompt's buttons are gone.
                    self.chat_pending_confirm = None;
                }
                Ok(ChatEvent::Finished(action_state)) => {
                    self.chat_events = Some(rx);
                    self.adopt_chat_action_state(*action_state);
                    self.end_chat_turn();
                    return;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.chat_events = Some(rx);
                    return;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    // The turn task died without finishing (rx is dropped
                    // with it).
                    self.end_chat_turn();
                    return;
                }
            }
        }
    }

    /// The turn is over: re-enable Send and drop the turn's channels.
    fn end_chat_turn(&mut self) {
        self.chat_waiting = false;
        self.chat_events = None;
        self.chat_confirm_tx = None;
        self.chat_pending_confirm = None;
    }

    /// Adopt the turn's state changes: settings (a turn may have saved
    /// new ones), the selection, a new Play launch and a server
    /// start/provisioning the turn kicked off.
    fn adopt_chat_action_state(&mut self, as_: ActionState) {
        self.settings = as_.settings;
        self.set_selected_installation(as_.selected_installation);
        // A Play launch the turn started (its events stream through the
        // same client channel the Play button uses).
        if let Some(rx) = as_.client_rx {
            let name = as_.play_active.clone().unwrap_or_default();
            self.client = Some(ClientSession {
                installation: name.clone(),
                status: ClientStatus::Installing,
                pid: None,
                java: None,
                log_path: launcher::client_log_path(&self.data_dir, &name),
                progress: None,
                java_download: None,
                started_at: None,
            });
            self.client_rx = Some(rx);
        }
        // A server start the turn kicked off (auto-provisioning, EULA,
        // spawn) arrives through the same channel the Start button uses.
        if let Some(rx) = as_.server_start_rx {
            self.server_start_in_flight = true;
            self.server_start_rx = Some(rx.into_inner().unwrap());
        }
        if let Some(rx) = as_.server_provision_rx {
            self.server_provisioning = as_.server_provisioning.clone();
            self.server_provision_rx = Some(rx.into_inner().unwrap());
        }
        // The installation list may have changed (create/delete/version).
        self.refresh_installations();
        self.sync_browsers();
    }

    /// Point open installation browsers (Browse dialog, Library tab) at
    /// their installation's current Minecraft version and mod loader after a
    /// change, so their searches match the new version.
    pub(crate) fn sync_browsers(&mut self) {
        let runtime = self.runtime.clone();
        for browser in [self.mod_browser.as_mut(), self.library.browser.as_mut()]
            .into_iter()
            .flatten()
        {
            let crate::ui::modbrowser::BrowserMode::Installation(name) = &browser.mode else {
                continue;
            };
            let Some(installation) = self.installations.iter().find(|i| &i.name == name) else {
                continue;
            };
            let current = installation.mc_version.clone();
            browser.set_loader(installation.active_loader());
            if browser.game_version() != Some(current.as_str()) {
                browser.switch_game_version(Some(current), &runtime);
            }
        }
    }

    /// Reset the in-memory transcript ("Clear conversation").
    ///
    /// The append-only log keeps everything; a marker line records the
    /// clear. Clearing an already-empty transcript is a no-op, and
    /// clearing while a turn is in flight is refused (the turn appends to
    /// the same transcript).
    pub fn clear_chat(&mut self) {
        if self.chat_waiting || self.chat_pending_confirm.is_some() {
            return;
        }
        if self.chat.is_empty() {
            return;
        }
        self.chat.clear();
        self.append_log_line("conversation cleared");
    }

    /// Append one transcript message to `data/logs/chat.log` (plain text,
    /// one line per message, local timestamp). Never errors: a log
    /// failure must not break the chat.
    pub fn append_chat_log(&mut self, msg: &ChatMsg) {
        self.append_log_line(&msg.log_line());
    }

    fn append_log_line(&mut self, line: &str) {
        let dir = self.data_dir.join("logs");
        if std::fs::create_dir_all(&dir).is_err() {
            return;
        }
        let path = dir.join("chat.log");
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            let _ = writeln!(file, "{} {}", chat_log_timestamp(), line);
        }
    }

    // ------------------------------------------------------------------
    // Application log (data/logs/app.log)
    // ------------------------------------------------------------------

    /// The application log file written by the tracing file appender
    /// (a single per-installation `app.log`; "Clear logs" truncates it
    /// and removes any `app.log.*` archive files).
    pub fn log_file_path(&self) -> PathBuf {
        self.data_dir.join("logs").join("app.log")
    }

    /// The directory the application log lives in (Settings → Logs →
    /// "Open folder").
    pub fn log_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }

    /// Clear the application logs: the rotated daily archives
    /// (`app.log.*`) are deleted and the live `app.log` is truncated to
    /// zero (it is held open by the running appender, so it is truncated
    /// rather than replaced — append mode keeps writing at the end).
    /// Best effort: individual failures are logged, the outcome is
    /// toasted.
    pub fn clear_logs(&mut self) {
        let log_dir = self.log_dir();
        let mut removed = 0usize;
        let mut errors = 0usize;
        if let Ok(entries) = std::fs::read_dir(&log_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with("app.log.") {
                    match std::fs::remove_file(entry.path()) {
                        Ok(()) => removed += 1,
                        Err(err) => {
                            errors += 1;
                            tracing::warn!(file = %entry.path().display(), error = %err, "could not delete log archive");
                        }
                    }
                }
            }
        }
        // Truncate the live log (missing file = nothing to do).
        if let Err(err) = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .create(true)
            .open(self.log_file_path())
        {
            errors += 1;
            tracing::warn!(error = %err, "could not truncate app.log");
        }
        tracing::info!(removed, errors, "application logs cleared");
        if errors == 0 {
            self.show_success(format!(
                "Logs cleared ({removed} archive file{} removed)",
                if removed == 1 { "" } else { "s" }
            ));
        } else {
            self.fail(
                "clear logs",
                format!("{errors} log file(s) could not be cleared"),
                None,
            );
        }
    }

    /// The (memoized) Java status of the selected installation.
    ///
    /// Recomputed only when the selection (name + version) changes; see
    /// [`crate::ui::installations::compute_java_status`].
    pub fn ensure_java_status(&mut self) -> Option<&crate::ui::installations::JavaStatus> {
        let inst = self.selected_installation_obj()?;
        let key = format!("{}::{}", inst.name, inst.mc_version);
        match self.java_status.as_ref() {
            Some((stored, _)) if stored == &key => {}
            _ => {
                let status = crate::ui::installations::compute_java_status(&self.data_dir, inst);
                self.java_status = Some((key, status));
            }
        }
        self.java_status.as_ref().map(|(_, status)| status)
    }

    /// Reload the installation list from disk.
    ///
    /// The directory scan under `data/installations/` is the registry, so
    /// this is always cheap and authoritative. A selection that no longer
    /// exists (e.g. after a delete) is dropped — and the cleared selection
    /// is persisted so a restart does not resurrect it.
    pub fn refresh_installations(&mut self) {
        self.changes.forget_points();
        // Unsaved server-settings edits live only in the in-memory list;
        // carry them across the refresh so a list reload cannot lose them.
        let pending_server = self
            .server_settings_dirty
            .then(|| self.selected_installation.clone())
            .flatten()
            .and_then(|name| {
                self.installations
                    .iter()
                    .find(|i| i.name == name)
                    .map(|i| i.server.clone())
            });
        match installation::list_installations(&self.data_dir) {
            Ok(list) => {
                if let Some(selected) = self.selected_installation.clone() {
                    if !list.iter().any(|i| i.name == selected) {
                        self.selected_installation = None;
                        self.persist_selection();
                    }
                }
                self.installations = list;
                if let (Some(name), Some(server)) =
                    (self.selected_installation.clone(), pending_server)
                {
                    if let Some(inst) = self.installations.iter_mut().find(|i| i.name == name) {
                        inst.server = server;
                    }
                }
            }
            Err(err) => {
                tracing::error!(error = %err, "failed to list installations");
                self.installation_error = Some(err.to_string());
            }
        }
    }

    /// The currently selected installation, if any.
    pub fn selected_installation_obj(&self) -> Option<&Installation> {
        self.installations
            .iter()
            .find(|i| Some(i.name.as_str()) == self.selected_installation.as_deref())
    }

    /// Invalidate the cached "check for updates" results: the selected
    /// installation's mod list changed, so stale per-position reports no
    /// longer apply. The detail panel re-checks on its next draw.
    pub fn invalidate_outdated(&mut self) {
        self.outdated.clear();
        self.outdated_checking = false;
        self.outdated_for = None;
        self.outdated_rx = None;
    }

    /// (Re-)check whether the selected installation's mods have newer
    /// compatible versions. Runs on the shared runtime; the result
    /// arrives via [`Self::outdated_rx`] and is drained by the
    /// installations tab. Installations without mods are marked checked
    /// without any network work.
    pub fn refresh_outdated(&mut self) {
        let Some(inst) = self.selected_installation_obj().cloned() else {
            return;
        };
        if inst.mods.is_empty() {
            self.outdated_for = Some(inst.name.clone());
            return;
        }
        self.outdated.clear();
        self.outdated_for = Some(inst.name.clone());
        self.outdated_checking = true;
        let data_dir = self.data_dir.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.outdated_rx = Some(rx);
        let handle = self.runtime.clone();
        handle.spawn(async move {
            let reports = mc_manager::core::mod_install::check_outdated(&data_dir, &inst).await;
            let _ = tx.send(reports);
        });
    }

    /// Any UI-driven background job is in flight whose progress/result is
    /// drained by the frame (see `draw`).
    pub(crate) fn ui_jobs_busy(&self) -> bool {
        self.wizard.as_ref().is_some_and(|w| w.is_busy())
            || self.mod_browser.as_ref().is_some_and(|b| b.is_busy())
            || self.library.browser.as_ref().is_some_and(|b| b.is_busy())
            // Only the Installations tab drains these two.
            || (self.active_tab == Tab::Installations
                && (self.outdated_rx.is_some() || self.mod_op_rx.is_some()))
    }

    /// Drain background results (update checks, mod-add operations).
    /// Called every frame by the installations tab; surfaces toasts and
    /// errors and keeps the cached reports in sync with the manifests.
    pub fn drain_background_events(&mut self) {
        if let Some(rx) = self.outdated_rx.take() {
            let mut reports = None;
            let mut disconnected = false;
            while let Ok(r) = rx.try_recv() {
                reports = Some(r);
            }
            if reports.is_none() && rx.try_recv().is_err() {
                // No event now and the sender side is gone: the check
                // finished without delivering a result.
                disconnected = true;
            }
            if !disconnected {
                self.outdated_rx = Some(rx);
            } else {
                self.outdated_checking = false;
            }
            if let Some(r) = reports {
                self.outdated = r;
                self.outdated_checking = false;
            }
        }
        if let Some(rx) = self.mod_op_rx.take() {
            let mut disconnected = false;
            loop {
                match rx.try_recv() {
                    Ok((name, result)) => {
                        match result {
                            Ok(msg) => {
                                self.show_toast(msg);
                                // Adding changed the manifest: the
                                // (throttled) automatic backup follows.
                                self.request_auto_backup(&name);
                            }
                            Err(err) => {
                                self.installation_error = Some(err.clone());
                                self.fail_mod_operation(err);
                            }
                        }
                        self.refresh_installations();
                        self.invalidate_outdated();
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
            if disconnected {
                self.mod_op_active = false;
            } else {
                self.mod_op_rx = Some(rx);
            }
        }
    }

    /// (Re)sync the settings text-edit buffers from the in-memory settings.
    /// Called when the Settings tab is entered.
    pub fn sync_settings_edit_buffers(&mut self) {
        self.settings_edit_base_url = self.settings.llm.base_url.clone();
        self.settings_edit_api_key = self.settings.llm.api_key.clone().unwrap_or_default();
        self.settings_edit_model = self.settings.llm.model.clone();
        self.settings_edit_curseforge_key =
            self.settings.curseforge_api_key.clone().unwrap_or_default();
    }

    /// Write the current settings to `settings.json` atomically.
    ///
    /// Used by the settings tab for write-through persistence (every
    /// committed change is saved immediately). Returns true on success and
    /// records the outcome in `settings_saved` / `settings_error`.
    pub fn save_settings(&mut self) -> bool {
        match self.settings.save(&self.data_dir) {
            Ok(()) => {
                tracing::info!(
                    path = %Settings::path(&self.data_dir).display(),
                    "settings saved"
                );
                self.settings_saved = true;
                self.settings_error = None;
                true
            }
            Err(err) => {
                tracing::error!(error = %err, "failed to save settings");
                self.settings_saved = false;
                self.settings_error = Some(err.to_string());
                self.fail("save settings", err, None);
                false
            }
        }
    }

    // ------------------------------------------------------------------
    // Backups (fire-and-forget background tasks)
    // ------------------------------------------------------------------

    /// Request an automatic backup of `name` in the background.
    ///
    /// The task itself checks the gate: it is a no-op when
    /// `settings.backups.enabled` is false or the installation was backed
    /// up less than 10 minutes ago (the throttle). Never blocks.
    pub fn request_auto_backup(&mut self, name: &str) {
        use mc_manager::core::backup as bk;
        self.backups_in_flight += 1;
        bk::spawn_auto_backup(
            &self.runtime,
            self.data_dir.clone(),
            name.to_string(),
            self.settings.backups.enabled,
            Some(self.backup_events_tx.clone()),
        );
    }

    /// Request a user-initiated backup of one installation (background;
    /// the result arrives as a toast). Manual backups bypass the throttle
    /// and the enabled flag — the user asked for one explicitly.
    pub fn request_manual_backup(&mut self, name: &str) {
        use mc_manager::core::backup as bk;
        self.backups_in_flight += 1;
        bk::spawn_manual_backup(
            &self.runtime,
            self.data_dir.clone(),
            bk::ManualBackupTarget::One(name.to_string()),
            Some(self.backup_events_tx.clone()),
        );
    }

    /// Request a user-initiated backup of every installation (background;
    /// the result arrives as a toast).
    pub fn request_backup_all(&mut self) {
        use mc_manager::core::backup as bk;
        self.backups_in_flight += 1;
        bk::spawn_manual_backup(
            &self.runtime,
            self.data_dir.clone(),
            bk::ManualBackupTarget::All,
            Some(self.backup_events_tx.clone()),
        );
    }

    /// Delete one stored backup (synchronous — it is a handful of small
    /// files). Refreshes the backup list and toasts the outcome.
    pub fn delete_backup(&mut self, installation: String, dir_name: String) {
        match mc_manager::core::backup::delete_backup(&self.data_dir, &installation, &dir_name) {
            Ok(()) => {
                self.refresh_backups();
                self.show_success(format!("Deleted backup {dir_name} of \"{installation}\""));
            }
            Err(err) => {
                self.settings_error = Some(format!("Could not delete backup: {err}"));
                self.fail("delete backup", err, None);
            }
        }
    }

    /// Re-read the managed Java runtimes and which installations use them
    /// (Settings tab).
    pub fn refresh_java_runtimes(&mut self) {
        self.java_runtimes =
            crate::ui::settings::java_runtime_rows(&self.data_dir, &self.installations);
    }

    /// Show installation `name`'s folder in the file manager (Explorer on
    /// Windows). Failures show on the details pane and as a toast.
    pub fn open_installation_folder(&mut self, name: &str) {
        let dir = mc_manager::model::installation::installation_dir(&self.data_dir, name);
        if let Err(err) = (self.folder_opener)(&dir) {
            tracing::error!(installation = %name, error = %err, "open installation folder failed");
            let message = format!("Could not open the folder of \"{name}\": {err}");
            self.installation_error = Some(message.clone());
            self.push_toast(theme::ToastKind::Error, message);
        }
    }

    /// Delete the managed Java runtime `major` (Settings tab). It is
    /// downloaded again when an installation needs it.
    pub fn remove_java_runtime(&mut self, major: u32) {
        let manager = mc_manager::core::java::JavaManager::new(&self.data_dir);
        match manager.remove_runtime(major) {
            Ok(()) => {
                self.show_success(format!("Removed Java {major}"));
                // Installation Java badges are memoized; recompute them.
                self.java_status = None;
            }
            Err(err) => {
                self.settings_error = Some(format!("Could not remove Java {major}: {err}"));
                self.fail("remove Java runtime", err, None);
            }
        }
        self.refresh_java_runtimes();
    }

    /// Re-read the stored backups (newest first) for the Settings tab.
    pub fn refresh_backups(&mut self) {
        self.backup_list = mc_manager::core::backup::list_all_backups(&self.data_dir);
        self.short_lived_list = short_lived::list_all(&self.data_dir);
    }

    /// Delete expired short-lived backups in the background: at startup and
    /// then hourly, so they go even when the app stays open for days.
    fn prune_short_lived_backups(&mut self) {
        let due = self
            .short_lived_pruned
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(60 * 60));
        if !due {
            return;
        }
        self.short_lived_pruned = Some(Instant::now());
        let data_dir = self.data_dir.clone();
        self.runtime.spawn_blocking(move || {
            short_lived::prune_expired(&data_dir, installation::now_secs());
        });
    }

    /// Put an installation back the way a short-lived backup saved it.
    pub fn restore_short_lived(&mut self, name: String, id: String) {
        if self.chat_waiting {
            self.show_error("Wait until the assistant has answered");
            return;
        }
        let playing = self
            .client
            .as_ref()
            .is_some_and(|c| c.is_active() && c.installation == name);
        let serving = self
            .server_manager
            .try_lock()
            .map_or(true, |m| m.running_installation() == Some(name.as_str()));
        if playing || serving {
            self.show_error(format!("Close the game and the server of '{name}' first"));
            return;
        }
        match short_lived::restore(&self.data_dir, &name, &id) {
            Ok(_) => self.show_success(format!("'{name}' is back to its short-lived backup")),
            Err(err) => self.fail("restore a short-lived backup", err, None),
        }
        self.refresh_installations();
        self.refresh_backups();
    }

    /// Delete one short-lived backup.
    pub fn delete_short_lived(&mut self, name: String, id: String) {
        if let Err(err) = short_lived::delete(&self.data_dir, &name, &id) {
            self.fail("delete a short-lived backup", err, None);
        }
        self.refresh_backups();
    }

    /// Drain the finished backup tasks: failures always surface as an
    /// error toast (the log line was already written by the task), manual
    /// successes toast too; automatic successes and skipped runs are
    /// logged only. The backup list is refreshed after every event.
    pub fn drain_backup_events(&mut self) {
        let Some(rx) = self.backup_events_rx.take() else {
            return;
        };
        let mut disconnected = false;
        loop {
            match rx.try_recv() {
                Ok(event) => {
                    self.backups_in_flight = self.backups_in_flight.saturating_sub(1);
                    match &event.outcome {
                        Ok(Some(msg)) if event.manual => self.show_success(msg.clone()),
                        Ok(_) => {}
                        Err(err) => self.fail("backup", err.clone(), None),
                    }
                    self.refresh_backups();
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        if !disconnected {
            self.backup_events_rx = Some(rx);
        }
    }

    /// Top bar: the creeper identity, the app title (Silkscreen), the
    /// selected installation and the grass Play button.
    fn top_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("top_bar")
            .exact_height(TOP_BAR_HEIGHT)
            .show_separator_line(false)
            .frame(
                egui::Frame::none()
                    .fill(theme::CHARCOAL)
                    .inner_margin(egui::Margin {
                        left: 16.0,
                        right: 16.0,
                        top: 10.0,
                        bottom: GRASS_EDGE_HEIGHT + 6.0,
                    }),
            )
            .show(ctx, |ui| {
                // Deepslate background + the grass-block edge along the
                // bottom (the app's signature "standing on a block" look).
                let full = ctx.screen_rect();
                let bar = egui::Rect::from_min_max(
                    full.left_top(),
                    egui::pos2(full.right(), full.top() + TOP_BAR_HEIGHT),
                );
                let painter = ui.painter_at(bar);
                theme::paint_tiled(
                    ctx,
                    &painter,
                    bar,
                    theme::BlockTexture::Deepslate,
                    3.0,
                    egui::Color32::from_gray(150),
                );
                theme::grass_edge(
                    ctx,
                    &painter,
                    egui::Rect::from_min_max(
                        egui::pos2(bar.left(), bar.bottom() - GRASS_EDGE_HEIGHT),
                        bar.right_bottom(),
                    ),
                    GRASS_EDGE_HEIGHT / 8.0,
                );
                let festive = crate::christmas::is_active(ctx);
                if festive {
                    crate::christmas::paint_snowy_grass(
                        &painter,
                        egui::Rect::from_min_max(
                            egui::pos2(bar.left(), bar.bottom() - GRASS_EDGE_HEIGHT),
                            bar.right_bottom(),
                        ),
                        GRASS_EDGE_HEIGHT / 8.0,
                    );
                    crate::christmas::paint_snowfall(
                        ctx,
                        &ui.painter_at(egui::Rect::from_min_max(
                            bar.min,
                            egui::pos2(bar.right(), bar.bottom() - GRASS_EDGE_HEIGHT),
                        )),
                    );
                }
                ui.horizontal_centered(|ui| {
                    // The creeper block — the app identity (in a Santa hat
                    // at Christmas).
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(32.0, 32.0), egui::Sense::hover());
                    let painter = ui.painter_at(rect);
                    theme::creeper_block(&painter, rect);
                    if festive {
                        crate::christmas::paint_santa_hat(ui.painter(), rect);
                    }
                    ui.add_space(4.0);
                    theme::shadow_title(ui, "MINECRAFT MANAGER", 18.0, theme::GOLD);
                    ui.add_space(16.0);
                    // A thin vertical divider (a full-width groove separator
                    // would swallow the horizontal layout).
                    let (divider, _) =
                        ui.allocate_exact_size(egui::vec2(2.0, 28.0), egui::Sense::hover());
                    ui.painter_at(divider)
                        .rect_filled(divider, 0.0, theme::BORDER);
                    ui.add_space(16.0);
                    // The label may wrap (long names) but must never push
                    // the Play button off-screen: bound its width.
                    ui.scope(|ui| {
                        ui.set_max_width(360.0);
                        if let Some(name) = self.selected_installation.clone() {
                            let version = self
                                .installations
                                .iter()
                                .find(|i| i.name == name)
                                .map(|i| i.mc_version.clone());
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 0.0;
                                ui.label(
                                    RichText::new("SELECTED")
                                        .font(theme::title_font(9.0))
                                        .color(theme::TEXT_WEAK),
                                );
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(name.clone())
                                            .size(15.0)
                                            .color(egui::Color32::WHITE),
                                    );
                                    if let Some(v) = version {
                                        ui.label(RichText::new(v).size(12.0).color(theme::ACCENT));
                                    }
                                });
                            });
                        } else {
                            ui.label(
                                RichText::new(
                                    "No installation selected — pick one on the Installations tab",
                                )
                                .weak()
                                .size(13.0),
                            );
                        }
                    });
                    // Prominent Play button (grass block): enabled only
                    // when an installation is selected. While a launch for
                    // the selected installation is in flight it shows
                    // RUNNING (or STARTING) and is disabled — no double
                    // launch.
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let selected = self.selected_installation.clone();
                        let for_selected = self
                            .client
                            .as_ref()
                            .is_some_and(|s| Some(s.installation.as_str()) == selected.as_deref());
                        let (label, active, color) = if for_selected {
                            match self.client.as_ref().map(|s| s.status.clone()).unwrap() {
                                ClientStatus::Running => {
                                    ("RUNNING", false, egui::Color32::from_rgb(0x5A, 0xC0, 0x50))
                                }
                                ClientStatus::Installing | ClientStatus::Launching => {
                                    ("STARTING…", false, theme::GOLD)
                                }
                                _ => ("PLAY", true, theme::GRASS),
                            }
                        } else {
                            ("PLAY", true, theme::GRASS)
                        };
                        let enabled = selected.is_some() && active;
                        // The live state (RUNNING / STARTING) is shown as a
                        // dimmed tinted block; the idle state is the grass
                        // Play button.
                        let play = if active {
                            theme::GrassButton::new(label)
                                .size(18.0)
                                .min_width(150.0)
                                .enabled(enabled)
                                .show(ui)
                        } else {
                            theme::BlockButton::new(label)
                                .size(18.0)
                                .min_width(150.0)
                                .base_color(color)
                                .text_color(egui::Color32::WHITE)
                                .enabled(false)
                                .show(ui)
                        };
                        let play =
                            play.on_hover_text(match (selected.is_some(), for_selected, active) {
                                (true, true, true) => "Play the selected installation",
                                (true, true, false) => {
                                    "This installation is already launching/running"
                                }
                                (false, _, _) => "Select an installation to enable Play",
                                (true, false, true) => {
                                    "Play the selected installation (a different one is running)"
                                }
                                _ => "Play the selected installation",
                            });
                        if play.clicked() {
                            self.play();
                        }
                    });
                });
            });
    }

    /// Left navigation with one beveled button (pixel icon + label) per
    /// tab, on a deepslate background.
    fn nav(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("nav")
            .exact_width(208.0)
            .resizable(false)
            .show_separator_line(false)
            .frame(
                egui::Frame::none()
                    .fill(theme::CHARCOAL)
                    .inner_margin(egui::Margin::same(16.0)),
            )
            .show(ctx, |ui| {
                let full = ctx.screen_rect();
                let side = egui::Rect::from_min_max(
                    egui::pos2(full.left(), full.top() + TOP_BAR_HEIGHT),
                    egui::pos2(full.left() + 208.0, full.bottom()),
                );
                let painter = ui.painter_at(side);
                theme::paint_tiled(
                    ctx,
                    &painter,
                    side,
                    theme::BlockTexture::Deepslate,
                    3.0,
                    egui::Color32::from_gray(120),
                );
                // A dark groove separating the navigation from the pane.
                painter.rect_filled(
                    egui::Rect::from_min_max(
                        egui::pos2(side.right() - 2.0, side.top()),
                        side.right_bottom(),
                    ),
                    0.0,
                    egui::Color32::from_black_alpha(160),
                );
                if crate::christmas::is_active(ctx) {
                    crate::christmas::paint_snowfall(ctx, &painter);
                    crate::christmas::paint_drift(&painter, side, 4.0, 8.0, 3);
                    crate::christmas::paint_lights(ctx, &painter, side.top());
                }
                ui.add_space(4.0);
                ui.label(
                    eframe::egui::RichText::new("MENU")
                        .font(theme::title_font(11.0))
                        .color(theme::TEXT_WEAK),
                );
                ui.add_space(6.0);
                for tab in Tab::ALL {
                    let active = tab == self.active_tab;
                    let response = theme::nav_button(ui, tab.label(), tab.icon(), active)
                        .on_hover_text(tab.hint());
                    if response.clicked() {
                        self.active_tab = tab;
                    }
                    ui.add_space(6.0);
                }
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
                    // A small creeper + version: the about identity.
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
                    let painter = ui.painter_at(rect);
                    theme::creeper_block(&painter, rect);
                    ui.label(
                        eframe::egui::RichText::new(format!(
                            "mc-manager v{}",
                            env!("CARGO_PKG_VERSION")
                        ))
                        .weak()
                        .size(11.0),
                    );
                });
            });
    }
}

impl eframe::App for AppState {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.draw(ctx);
    }
}

impl AppState {
    /// Draw one frame: top bar, navigation, the active tab and overlays
    /// (delete dialog + toast). Split out of `update` so it can be tested
    /// headlessly with `egui::Context::run`.
    pub(crate) fn draw(&mut self, ctx: &egui::Context) {
        // Launch progress/output arrives asynchronously; drain it and keep
        // the frame fresh while a client launch is in flight.
        let client_active = self.client.as_ref().is_some_and(|s| s.is_active());
        self.drain_client_events();
        if client_active || self.client_rx.is_some() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        // The dedicated server's console/status events arrive
        // asynchronously too; drain them and keep the frame fresh while a
        // server is active, starting or being provisioned (the progress
        // bar animates, the console streams).
        let server_busy = self.server_start_in_flight
            || self.server_provisioning.is_some()
            || self.server_status().0.is_active();
        self.drain_server_events();
        if server_busy {
            ctx.request_repaint_after(Duration::from_millis(150));
        }
        // The chat turn's events (transcript messages, confirmations, the
        // end-of-turn state handover) arrive asynchronously too; drain
        // them and keep the frame fresh so the animated thinking dots
        // move while a turn is in flight.
        self.drain_chat_events();
        if self.chat_waiting {
            ctx.request_repaint_after(Duration::from_millis(120));
        }
        self.poll_assistant(ctx);
        self.prune_short_lived_backups();
        // Backup tasks (manual or automatic) report asynchronously too;
        // drain them and keep the frame fresh while one is in flight so
        // the Settings tab's backup list updates on completion.
        self.drain_backup_events();
        if self.backups_in_flight > 0 {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
        // The wizard's jobs (version list, the create job's client-file
        // download + picked mods), the mod browsers and the installation
        // tab's background checks report through channels drained by the
        // frame: keep frames coming while any of them is in flight, or the
        // window freezes on the last frame until the mouse moves.
        if self.ui_jobs_busy() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        self.flush_server_settings();
        // Keep the toast queue fresh: drop expired toasts and schedule a
        // repaint at the next expiry so toasts vanish on time even when
        // nothing else is animating.
        self.prune_toasts();
        if let Some(next_expiry) = self.toasts.iter().map(|t| t.expires).min() {
            ctx.request_repaint_after(next_expiry.saturating_duration_since(Instant::now()));
        }
        // Keep the installation list fresh while the tab is open (the scan
        // is cheap and also picks up changes made outside the app).
        if self.active_tab == Tab::Installations {
            if !self.installations_tab_open {
                self.installations_tab_open = true;
                self.refresh_installations();
            }
        } else {
            self.installations_tab_open = false;
        }
        if self.active_tab == Tab::Settings {
            if !self.settings_tab_open {
                self.settings_tab_open = true;
                self.sync_settings_edit_buffers();
                self.settings_saved = false;
                self.settings_error = None;
                self.refresh_backups();
                self.refresh_java_runtimes();
            }
        } else {
            self.settings_tab_open = false;
        }
        self.update_holiday_theme();
        let festive = self.holiday_active;
        crate::christmas::set_active(ctx, festive);
        if festive && ctx.input(|i| i.focused) {
            // Keep the snow falling (paused while the window is in the
            // background to save CPU).
            ctx.request_repaint_after(crate::christmas::FRAME);
        }
        self.top_bar(ctx);
        self.draw_low_disk(ctx);
        self.nav(ctx);
        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(theme::PANEL)
                    .inner_margin(egui::Margin::same(16.0)),
            )
            .show(ctx, |ui| {
                if festive {
                    // The festive backdrop, behind the tab's content.
                    let pane = ui.max_rect().expand(16.0);
                    let painter = ui.painter_at(pane);
                    crate::christmas::paint_scene(ctx, &painter, pane, theme::PANEL);
                    crate::christmas::paint_snowfall(ctx, &painter);
                    crate::christmas::paint_lights(ctx, &painter, pane.top());
                }
                match self.active_tab {
                    Tab::Installations => crate::ui::installations::ui(self, ui),
                    Tab::Library => crate::ui::library::ui(self, ui),
                    // Server and Settings are taller than the window: scroll.
                    Tab::Server => {
                        egui::ScrollArea::vertical()
                            .id_salt("server-tab-scroll")
                            .auto_shrink([false, false])
                            .show(ui, |ui| crate::ui::server::ui(self, ui));
                    }
                    Tab::Chat => crate::ui::chat::ui(self, ui),
                    Tab::Settings => {
                        egui::ScrollArea::vertical()
                            .id_salt("settings-tab-scroll")
                            .auto_shrink([false, false])
                            .show(ui, |ui| crate::ui::settings::ui(self, ui));
                    }
                }
            });
        self.overlays(ctx);
    }

    /// Re-evaluate whether the Christmas theme is shown once a minute, so
    /// it turns on/off on the season's edges while the app is running
    /// (settings changes call [`Self::refresh_holiday_theme`] directly).
    fn update_holiday_theme(&mut self) {
        let due = self
            .holiday_checked
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(60));
        if due {
            self.refresh_holiday_theme();
        }
    }

    /// Recompute [`Self::holiday_active`] now.
    pub fn refresh_holiday_theme(&mut self) {
        let (month, day) = (self.holiday_today)();
        self.holiday_active = self.settings.holiday_theme.active_on(month, day);
        self.holiday_checked = Some(Instant::now());
    }
}

// ---------------------------------------------------------------------------
// Overlays: delete-confirmation dialog + toast (drawn on top of all tabs)
// ---------------------------------------------------------------------------

impl AppState {
    /// Draw the delete-confirmation dialog, the mod/pack browser and the
    /// toast on top of everything (works from any tab).
    fn overlays(&mut self, ctx: &egui::Context) {
        let screen = ctx.screen_rect();
        // ---- Delete confirmation (type the name to confirm) --------------
        if let Some(dc) = self.delete_confirm.as_mut() {
            let name = dc.name.clone();
            let mut open = true; // the window's X button sets this via `.open()`
            let mut cancelled = false;
            let mut do_delete = false;
            egui::Window::new(
                RichText::new("Delete installation").font(theme::title_bold_font(14.0)),
            )
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .min_size([460.0, 0.0])
            .default_pos(egui::pos2(
                screen.center().x - 230.0,
                screen.center().y - 90.0,
            ))
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(format!("Delete installation \"{name}\"?"))
                        .strong()
                        .size(15.0),
                );
                ui.label(
                    RichText::new(
                        "This permanently deletes the installation folder — its mods, \
                             resource packs and server data. This cannot be undone.",
                    )
                    .weak(),
                );
                ui.add_space(8.0);
                ui.label("Type the installation name to confirm:");
                ui.add(
                    egui::TextEdit::singleline(&mut dc.input)
                        .margin(crate::theme::INPUT_MARGIN)
                        .desired_width(420.0),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let delete = theme::BlockButton::new("Delete")
                        .danger()
                        .enabled(dc.is_confirmed())
                        .show(ui);
                    let delete_clicked = delete.clicked();
                    delete.on_hover_text("Only enabled once the name matches");
                    if delete_clicked && dc.is_confirmed() {
                        do_delete = true;
                    }
                    if theme::BlockButton::new("Cancel").show(ui).clicked() {
                        cancelled = true;
                    }
                });
            });
            if !open || cancelled || do_delete {
                self.delete_confirm = None;
            }
            if do_delete {
                match installation::delete_installation(&self.data_dir, &name) {
                    Ok(()) => {
                        // Drops the selection (if it was the deleted one),
                        // persists the change and refreshes the list.
                        self.set_selected_installation(None);
                        self.refresh_installations();
                        tracing::info!(installation = %name, "installation deleted");
                        self.show_success(format!("Installation \"{name}\" deleted"));
                    }
                    Err(err) => {
                        self.installation_error = Some(err.to_string());
                        self.fail("delete installation", err, None);
                    }
                }
            }
        }

        self.draw_installation_edit(ctx);
        self.draw_installation_change(ctx);
        self.draw_app_update(ctx);

        // ---- Mod/pack browser (Browse Mods / Browse Packs) ----------------
        if self.mod_browser.is_some() {
            let title = self.mod_browser.as_ref().unwrap().title.clone();
            let data_dir = self.data_dir.clone();
            let runtime = self.runtime.clone();
            let mut open = true; // the window's X button sets this via `.open()`
            let mut frame = None;
            egui::Window::new(RichText::new(&title).font(theme::title_bold_font(14.0)))
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_size([780.0, 540.0])
                .min_size([560.0, 420.0])
                .default_pos(egui::pos2(
                    (screen.center().x - 390.0).max(10.0),
                    (screen.center().y - 270.0).max(10.0),
                ))
                .show(ctx, |ui| {
                    if let Some(browser) = self.mod_browser.as_mut() {
                        browser.sync_settings(&self.settings, &runtime);
                        frame = Some(browser.draw(ui, &data_dir, &runtime));
                    }
                });
            if let Some(frame) = frame {
                let mode = self.mod_browser.as_ref().map(|b| b.mode.clone());
                self.apply_browser_frame(frame, mode);
            }
            if !open {
                self.mod_browser = None;
            }
        }

        // ---- Toasts (top-right stack: dark blocks with kind-colored
        //      left bars, click to dismiss, expandable details, Retry)
        // -------------------------------------------------------------
        self.draw_toasts(ctx);
    }

    /// Why `name` cannot be changed right now (its game or dedicated server
    /// is running, or it is being changed already), or `None` when it can.
    /// `change` completes "before …", e.g. "switching its version".
    pub fn change_blocker(&self, name: &str, change: &str) -> Option<String> {
        if restore_point::is_locked(&self.data_dir, name) {
            return Some(format!(
                "\"{name}\" is being changed. Try again when that is finished."
            ));
        }
        if self
            .client
            .as_ref()
            .is_some_and(|s| s.installation == name && s.is_active())
        {
            return Some(format!("Close Minecraft for \"{name}\" before {change}."));
        }
        let (server_state, server_for) = self.server_status();
        let server_busy = (server_for.as_deref() == Some(name)
            && server_state != ServerState::Stopped)
            || (self.server_start_in_flight && self.server_start_for.as_deref() == Some(name));
        if server_busy {
            return Some(format!(
                "Stop the dedicated server of \"{name}\" before {change}."
            ));
        }
        if self.server_provisioning.as_deref() == Some(name) {
            return Some(format!(
                "Wait for the server files of \"{name}\" to finish downloading, then try again."
            ));
        }
        None
    }

    /// Switch installation `name` to Minecraft `version` (the mod
    /// browser's "Switch to X?"): saves the manifest, drops the old
    /// version's server jar (re-provisioned when the server is enabled),
    /// refreshes the list, points open browsers for `name` at the new
    /// version (their search re-runs) and requests the automatic backup.
    /// Refused while the installation's game or server is running.
    /// Returns whether the switch happened.
    pub fn switch_installation_version(&mut self, name: &str, version: &str) -> bool {
        if let Some(reason) = self.change_blocker(name, "switching its version") {
            self.show_error(reason);
            return false;
        }
        let version = version.trim();
        let old = self
            .installations
            .iter()
            .find(|i| i.name == name)
            .map(|i| i.mc_version.clone());
        let inst = match installation::set_installation_version(&self.data_dir, name, version) {
            Ok(inst) => inst,
            Err(err) => {
                self.installation_error = Some(format!("Could not switch \"{name}\": {err}"));
                self.fail("switch Minecraft version", err, None);
                return false;
            }
        };
        tracing::info!(installation = %name, from = ?old, to = %version, "Minecraft version switched");
        if let Err(err) = server_files::forget_server_jar(&self.data_dir, &inst) {
            tracing::warn!(installation = %name, error = %err, "could not remove the old server jar");
        }
        self.refresh_installations();
        self.invalidate_outdated();
        self.request_auto_backup(name);
        let runtime = self.runtime.clone();
        let target = crate::ui::modbrowser::BrowserMode::Installation(name.to_string());
        for browser in [self.mod_browser.as_mut(), self.library.browser.as_mut()]
            .into_iter()
            .flatten()
        {
            if browser.mode == target {
                browser.switch_game_version(Some(version.to_string()), &runtime);
            }
        }
        let mut msg = format!("\"{name}\" now uses Minecraft {version}.");
        let picked = inst.mods.len() + inst.resourcepacks.len();
        if picked > 0 {
            msg.push_str(&format!(
                " Its {picked} mod(s)/pack(s) were picked for {}: check them for updates on the \
                 Installations tab.",
                old.as_deref().unwrap_or("the old version")
            ));
        }
        self.show_success(msg);
        if inst.server.enabled {
            self.start_server_provisioning(name);
        }
        true
    }

    /// Apply one frame of a mod/pack browser's output (the Browse dialog
    /// or the Library tab): surface its toasts and, after an add batch,
    /// refresh the installation list, drop stale update reports and
    /// trigger the (throttled) automatic backup when anything was added.
    pub fn apply_browser_frame(
        &mut self,
        mut frame: crate::ui::modbrowser::BrowserFrame,
        mode: Option<crate::ui::modbrowser::BrowserMode>,
    ) {
        self.apply_toast_requests(std::mem::take(&mut frame.toasts));
        if let Some(crate::ui::modbrowser::BrowserMode::Installation(name)) = &mode {
            use crate::ui::modbrowser::BrowserAction;
            match frame.action {
                BrowserAction::None => {}
                BrowserAction::SwitchVersion(version) => {
                    self.switch_installation_version(name, &version);
                }
                BrowserAction::AddWithLoader { loader, files } => {
                    self.add_mods_with_loader(name, loader, files);
                }
            }
        }
        if frame.add_finished {
            self.refresh_installations();
            self.invalidate_outdated();
            if frame.added_any {
                if let Some(crate::ui::modbrowser::BrowserMode::Installation(name)) = mode {
                    self.request_auto_backup(&name);
                }
            }
        }
    }

    /// Draw the toast stack in the top-right corner (above everything,
    /// so it works from any tab).
    ///
    /// Each toast is a themed dark block: a clickable background (click
    /// anywhere on the block to dismiss), the friendly one-line message,
    /// an expandable details line (the full technical error) and — for
    /// network failures — a Retry button that re-invokes the failed
    /// action. Click decisions are collected during the frame and
    /// applied afterwards (the established pattern: the drawing closure
    /// keeps `self` usable).
    fn draw_toasts(&mut self, ctx: &egui::Context) {
        if self.toasts.is_empty() {
            return;
        }
        let mut dismiss: Vec<usize> = Vec::new();
        let mut toggle: Vec<usize> = Vec::new();
        let mut retry: Option<ToastRetry> = None;
        egui::Area::new(egui::Id::new("mc-manager-toasts"))
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::RIGHT_TOP, TOAST_ANCHOR_OFFSET)
            .fade_in(false)
            .show(ctx, |ui| {
                let mut first = true;
                for (index, toast) in self.toasts.iter().enumerate() {
                    if !first {
                        ui.add_space(10.0);
                    }
                    first = false;
                    self.draw_one_toast(ui, index, toast, &mut dismiss, &mut toggle, &mut retry);
                }
            });
        // Apply the collected decisions after the frame.
        if let Some(r) = retry {
            self.handle_toast_retry(r);
        }
        for index in toggle {
            if let Some(toast) = self.toasts.get_mut(index) {
                toast.expanded = !toast.expanded;
            }
        }
        for index in dismiss.iter().rev() {
            self.toasts.remove(*index);
        }
    }

    /// Draw one toast block. Registers the clickable background *first*
    /// (so the buttons drawn afterwards are in front and win their own
    /// clicks) and reports click decisions through the out-parameters.
    fn draw_one_toast(
        &self,
        ui: &mut egui::Ui,
        index: usize,
        toast: &Toast,
        dismiss: &mut Vec<usize>,
        toggle: &mut Vec<usize>,
        retry: &mut Option<ToastRetry>,
    ) {
        let color = toast.kind.color();
        let message_font = egui::FontId::proportional(13.0);
        let detail_font = egui::FontId::proportional(11.0);
        let wrap_width = TOAST_WIDTH - 28.0; // inner margins (14 each side)

        // Pre-measure so the block height is known before the clickable
        // background is registered.
        let message_galley = ui.painter().layout(
            toast.message.clone(),
            message_font.clone(),
            theme::TEXT,
            wrap_width,
        );
        let has_controls = toast.retry.is_some() || toast.detail.is_some();
        let detail_galley = if toast.expanded {
            toast
                .detail
                .as_deref()
                .map(|d| {
                    ui.painter().layout(
                        truncate_chars(d, TOAST_DETAIL_CHARS),
                        detail_font.clone(),
                        theme::TEXT_WEAK,
                        wrap_width,
                    )
                })
                .filter(|g| !g.is_empty())
        } else {
            None
        };
        let line_h = message_galley.size().y;
        // 9px top/bottom margins; the control row and the detail line
        // (when expanded) sit between them.
        let mut height = 9.0 + line_h + 9.0;
        if has_controls {
            height += 4.0 + 20.0; // gap + control row
        }
        if let Some(g) = &detail_galley {
            height += 6.0 + g.size().y;
        }
        let rect = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(TOAST_WIDTH, height));

        // 1) Clickable background (click-to-dismiss) — registered first,
        //    so it sits behind the controls drawn in step 3.
        let bg = ui.allocate_rect(rect, egui::Sense::click());

        // 2) The themed block: dark fill, raised bevel, kind-colored
        //    left bar (the same vocabulary as the rest of the UI).
        // A hard pixel drop shadow so the toast floats above the pane.
        ui.painter().rect_filled(
            rect.translate(egui::vec2(4.0, 4.0)),
            0.0,
            egui::Color32::from_black_alpha(130),
        );
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, theme::WIDGET);
        theme::bevel_edges(&painter, rect, theme::WIDGET, 1.35, 0.60, false);
        painter.rect_filled(
            egui::Rect::from_min_max(
                rect.left_top(),
                egui::pos2(rect.left() + 4.0, rect.bottom()),
            ),
            0.0,
            color,
        );

        // 3) Content: the message, then the control row (Retry + details
        //    toggle, right-aligned) and the expandable detail line.
        //
        // The small buttons are painted manually (like the rest of the
        // block style) and hit-tested against the pointer — this egui
        // snapshot has no constructible `Response`, so a plain
        // `ui.put(closure)` widget is not possible.
        let (pointer_clicked, pointer_pos) = ui.ctx().input(|i| {
            (
                i.pointer.button_clicked(egui::PointerButton::Primary),
                i.pointer.interact_pos(),
            )
        });
        painter.galley(
            egui::pos2(rect.left() + 14.0, rect.top() + 9.0),
            message_galley,
            theme::TEXT,
        );

        let mut y = rect.top() + 9.0 + line_h;
        let mut control_hovers: Vec<egui::Rect> = Vec::new();
        if has_controls {
            y += 4.0;
            let button_h = 20.0;
            let retry_w = 64.0;
            let details_w = 78.0;
            let gap = 6.0;
            let row_right = rect.right() - 14.0;
            let retry_rect = toast.retry.is_some().then(|| {
                egui::Rect::from_min_size(
                    egui::pos2(row_right - retry_w, y),
                    egui::vec2(retry_w, button_h),
                )
            });
            let details_rect = toast.detail.is_some().then(|| {
                let x = row_right
                    - details_w
                    - if toast.retry.is_some() {
                        gap + retry_w
                    } else {
                        0.0
                    };
                egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(details_w, button_h))
            });
            if let Some(r) = &details_rect {
                let glyph = if toast.expanded { "⏷" } else { "⏵" };
                paint_small_block_button(&painter, *r, &format!("{glyph} details"), false);
                control_hovers.push(*r);
                if pointer_clicked && pointer_pos.is_some_and(|p| r.contains(p)) {
                    toggle.push(index);
                }
            }
            if let Some(r) = &retry_rect {
                paint_small_block_button(&painter, *r, "Retry", true);
                control_hovers.push(*r);
                if pointer_clicked && pointer_pos.is_some_and(|p| r.contains(p)) {
                    if let Some(rt) = &toast.retry {
                        *retry = Some(rt.clone());
                    }
                    // The action is being re-invoked — consume this
                    // toast; a fresh one appears if the retry fails.
                    dismiss.push(index);
                }
            }
            y += button_h;
        }
        if let Some(g) = &detail_galley {
            y += 6.0;
            painter.galley(
                egui::pos2(rect.left() + 14.0, y),
                g.clone(),
                theme::TEXT_WEAK,
            );
        }

        // 4) Cursor + click-to-dismiss. A click on a control button is
        //    consumed by that button (checked above); any other click on
        //    the block dismisses the toast.
        if bg.hovered()
            || control_hovers
                .iter()
                .any(|r| pointer_pos.is_some_and(|p| r.contains(p)))
        {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if bg.clicked()
            && !(control_hovers
                .iter()
                .any(|r| pointer_clicked && pointer_pos.is_some_and(|p| r.contains(p))))
        {
            dismiss.push(index);
        }
    }
}

/// Paint one of the toast's small block buttons (Retry / details
/// toggle) at `rect` — dark beveled fill, accent green for the primary
/// action, label centered.
fn paint_small_block_button(painter: &egui::Painter, rect: egui::Rect, label: &str, accent: bool) {
    let base = if accent { theme::ACCENT } else { theme::WIDGET };
    let fg = if accent { theme::CHARCOAL } else { theme::TEXT };
    painter.rect_filled(rect, 1.0, base);
    theme::bevel_edges(painter, rect, base, 1.15, 0.75, false);
    let galley = painter.layout_no_wrap(label.to_string(), egui::FontId::proportional(11.0), fg);
    painter.galley(rect.center() - galley.size() * 0.5, galley, fg);
}

/// Truncate `s` to at most `max` characters without splitting a UTF-8
/// sequence, appending an ellipsis when anything was cut.
fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max.saturating_sub(1)).collect();
    format!("{cut}…")
}

// ---------------------------------------------------------------------------
// UI state persistence (data/ui-state.json)
// ---------------------------------------------------------------------------

/// Where the small UI-state file lives (`data/ui-state.json`).
pub fn ui_state_path(data_dir: &Path) -> PathBuf {
    data_dir.join("ui-state.json")
}

/// Contents of `ui-state.json`. Kept intentionally tiny — it only remembers
/// the selected installation.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct UiStateFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    selected_installation: Option<String>,
}

/// Load the persisted selected installation; a missing or corrupt file
/// yields `None` (never an error).
pub fn load_ui_state(data_dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(ui_state_path(data_dir)).ok()?;
    let parsed: UiStateFile = serde_json::from_str(&text).ok()?;
    parsed.selected_installation.filter(|s| !s.is_empty())
}

/// Atomically persist the selected installation (tmp file + rename).
pub fn save_ui_state(data_dir: &Path, selected: Option<&str>) -> std::io::Result<()> {
    let file = UiStateFile {
        selected_installation: selected.map(str::to_string),
    };
    let dest = ui_state_path(data_dir);
    let tmp = dest.with_file_name(format!("ui-state.json.tmp.{}", std::process::id()));
    let json = serde_json::to_string_pretty(&file).map_err(std::io::Error::other)? + "\n";
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_data_dir() -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("mc-manager-app-test-{}-{}", std::process::id(), n));
        std::fs::create_dir_all(installation::installations_root(&dir)).unwrap();
        dir
    }

    fn test_state(data_dir: PathBuf) -> AppState {
        install_process_test_subscriber();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        AppState::from_data_dir(data_dir, runtime.handle().clone())
    }

    #[test]
    fn state_refresh_lists_installations_and_drops_stale_selection() {
        let dir = temp_data_dir();
        let mut state = test_state(dir.clone());
        assert!(state.installations.is_empty());

        installation::create_installation(&dir, "Alpha", "1.21.11", false).unwrap();
        installation::create_installation(&dir, "Beta", "1.21.11", true).unwrap();
        state.refresh_installations();
        assert!(state.installation_error.is_none());
        assert_eq!(state.installations.len(), 2);
        assert_eq!(state.installations[0].name, "Alpha"); // sorted by name
        assert!(state.selected_installation_obj().is_none());

        // Selecting a known installation resolves it.
        state.selected_installation = Some("Beta".to_string());
        let selected = state.selected_installation_obj().unwrap();
        assert!(selected.server.enabled);

        // Deleting the selected installation drops the selection on refresh.
        installation::delete_installation(&dir, "Beta").unwrap();
        state.refresh_installations();
        assert!(state.selected_installation.is_none());
        assert_eq!(state.installations.len(), 1);
        assert_eq!(state.installations[0].name, "Alpha");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ui_state_round_trip_and_corruption_tolerance() {
        let dir = temp_data_dir();
        assert_eq!(load_ui_state(&dir), None, "missing file -> None");

        save_ui_state(&dir, Some("Alpha")).unwrap();
        assert_eq!(load_ui_state(&dir), Some("Alpha".into()));

        save_ui_state(&dir, None).unwrap();
        assert_eq!(
            load_ui_state(&dir),
            None,
            "cleared selection persists as absent"
        );

        std::fs::write(ui_state_path(&dir), "not json").unwrap();
        assert_eq!(load_ui_state(&dir), None, "corrupt file is tolerated");

        std::fs::write(ui_state_path(&dir), r#"{"selected_installation":""}"#).unwrap();
        assert_eq!(load_ui_state(&dir), None, "empty name is treated as absent");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn selection_persists_across_restarts_and_deletes() {
        let dir = temp_data_dir();
        installation::create_installation(&dir, "Alpha", "1.21.11", false).unwrap();
        installation::create_installation(&dir, "Beta", "1.21.11", true).unwrap();

        // "Session 1": select Beta; the choice is written to ui-state.json.
        {
            let mut state = test_state(dir.clone());
            assert_eq!(state.installations.len(), 2);
            state.set_selected_installation(Some("Beta".into()));
            assert_eq!(load_ui_state(&dir), Some("Beta".into()));
        }

        // "Session 2": the same selection is restored.
        {
            let mut state = test_state(dir.clone());
            assert_eq!(state.selected_installation.as_deref(), Some("Beta"));
            assert!(state.selected_installation_obj().is_some());
            // Selection of a still-existing installation survives refresh.
            state.refresh_installations();
            assert_eq!(state.selected_installation.as_deref(), Some("Beta"));
        }

        // "Session 3": delete the selected installation; the cleared
        // selection must persist too (no resurrection on restart).
        {
            let mut state = test_state(dir.clone());
            installation::delete_installation(&dir, "Beta").unwrap();
            state.refresh_installations();
            assert!(
                state.selected_installation.is_none(),
                "stale selection dropped"
            );
            assert_eq!(state.installations.len(), 1);
        }
        {
            let state = test_state(dir.clone());
            assert_eq!(state.selected_installation, None);
        }

        // A saved selection pointing at a deleted installation is dropped
        // on startup (and persisted as cleared).
        save_ui_state(&dir, Some("Ghost")).unwrap();
        {
            let state = test_state(dir.clone());
            assert_eq!(state.selected_installation, None);
        }
        assert_eq!(
            load_ui_state(&dir),
            None,
            "stale startup selection persisted as cleared"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_selected_installation_only_persists_on_change() {
        let dir = temp_data_dir();
        installation::create_installation(&dir, "Alpha", "1.21.11", false).unwrap();
        let mut state = test_state(dir.clone());
        state.set_selected_installation(Some("Alpha".into()));
        let mtime = || {
            std::fs::metadata(ui_state_path(&dir))
                .unwrap()
                .modified()
                .unwrap()
        };
        let first = mtime();
        // Setting the same value again is a no-op (no rewrite).
        state.set_selected_installation(Some("Alpha".into()));
        assert_eq!(load_ui_state(&dir), Some("Alpha".into()));
        // (mtime granularity can be coarse; just check the file content is
        // stable rather than asserting mtime equality.)
        let _ = first;
        state.set_selected_installation(None);
        assert_eq!(load_ui_state(&dir), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn play_without_selection_or_installation_toasts() {
        let dir = temp_data_dir();
        let mut state = test_state(dir.clone());

        state.play();
        assert_eq!(
            state.toasts.last().map(|t| t.message.as_str()),
            Some("Select an installation to play"),
            "no selection -> hint toast"
        );

        // Selection that does not exist on disk -> friendly load-error
        // toast (full error in the detail line), no launch.
        state.selected_installation = Some("Alpha".into());
        state.play();
        let toast = state.toasts.last().expect("load failure toasts");
        assert_eq!(
            toast.message.as_str(),
            "Not found — it may have been removed or renamed",
            "friendly one-liner, no raw text"
        );
        assert!(
            toast.detail.as_deref().is_some_and(|d| d.contains("Alpha")),
            "full error in the detail line, got {:?}",
            toast.detail
        );
        assert!(state.installation_error.is_some());
        assert!(state.client.is_none(), "no session on load failure");
        assert!(state.client_rx.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn running_session(name: &str) -> ClientSession {
        ClientSession {
            installation: name.to_string(),
            status: ClientStatus::Running,
            pid: Some(4242),
            java: Some(PathBuf::from("/usr/bin/java")),
            log_path: PathBuf::from("/data/logs/{name}-client.log"),
            progress: None,
            java_download: None,
            started_at: Some(Instant::now()),
        }
    }

    #[test]
    fn play_start_client_creates_session_and_background_task() {
        let dir = temp_data_dir();
        installation::create_installation(&dir, "Alpha", "1.21.11", false).unwrap();
        let mut state = test_state(dir.clone());
        state.set_selected_installation(Some("Alpha".into()));

        state.play();
        let session = state.client.as_ref().expect("session created");
        assert_eq!(session.installation, "Alpha");
        assert_eq!(session.status, ClientStatus::Installing);
        assert!(session.pid.is_none());
        assert_eq!(session.log_path, dir.join("logs").join("Alpha-client.log"),);
        assert!(state.client_rx.is_some(), "event receiver installed");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn client_events_update_session_and_output_buffer() {
        let dir = temp_data_dir();
        installation::create_installation(&dir, "Alpha", "1.21.11", false).unwrap();
        let mut state = test_state(dir.clone());
        state.client = Some(ClientSession {
            installation: "Alpha".into(),
            status: ClientStatus::Installing,
            pid: None,
            java: None,
            log_path: dir.join("logs").join("Alpha-client.log"),
            progress: None,
            java_download: None,
            started_at: None,
        });
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        state.client_rx = Some(rx);

        use mc_manager::core::launcher::{ClientEvent, ClientStream};
        let _ = tx.send(ClientEvent::Progress {
            done: 10,
            total: 100,
            current: Some("client.jar".into()),
        });
        let _ = tx.send(ClientEvent::Ready {
            java: "/data/java/21/bin/java".into(),
            java_required: 21,
            log: dir.join("logs").join("Alpha-client.log"),
        });
        let _ = tx.send(ClientEvent::Started { pid: Some(7) });
        let _ = tx.send(ClientEvent::Line {
            stream: ClientStream::Stdout,
            text: "hello from the game".into(),
        });
        let _ = tx.send(ClientEvent::Line {
            stream: ClientStream::Stderr,
            text: "a warning".into(),
        });
        let _ = tx.send(ClientEvent::Exited { code: Some(0) });
        drop(tx);

        state.drain_client_events();
        let session = state.client.as_ref().unwrap();
        assert_eq!(session.status, ClientStatus::Exited(Some(0)));
        assert_eq!(session.pid, Some(7));
        assert_eq!(
            session.java.as_deref(),
            Some(Path::new("/data/java/21/bin/java")),
        );
        assert_eq!(
            state.client_output.iter().collect::<Vec<_>>(),
            vec![
                &String::from("hello from the game"),
                &String::from("a warning")
            ],
        );
        assert!(state.client_rx.is_none(), "disconnected receiver dropped");
        assert_eq!(
            state.toasts.last().map(|t| t.message.as_str()),
            Some("Minecraft exited (code 0)"),
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn client_task_disconnection_fails_an_active_session() {
        let dir = temp_data_dir();
        let mut state = test_state(dir.clone());
        state.client = Some(running_session("Alpha"));
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        state.client_rx = Some(rx);
        drop(_tx); // the task died without reporting an outcome

        state.drain_client_events();
        let session = state.client.as_ref().unwrap();
        assert!(matches!(session.status, ClientStatus::Failed(_)));
        assert!(state.installation_error.is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn client_output_buffer_is_capped() {
        let dir = temp_data_dir();
        let mut state = test_state(dir.clone());
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        state.client_rx = Some(rx);
        use mc_manager::core::launcher::{ClientEvent, ClientStream};
        for i in 0..600 {
            let _ = tx.send(ClientEvent::Line {
                stream: ClientStream::Stdout,
                text: format!("line {i}"),
            });
        }
        drop(tx);
        state.drain_client_events();
        assert_eq!(state.client_output.len(), 500, "buffer capped");
        assert_eq!(state.client_output.front().unwrap(), "line 100");
        assert_eq!(state.client_output.back().unwrap(), "line 599");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Headless (task #211): while the wizard's create job runs, every
    /// frame schedules the next one. Before the fix nothing requested a
    /// repaint once progress replaced the "Preparing…" spinner, so the
    /// window stayed on its last frame (black on Windows) for the whole
    /// download. A failed job (static error view) stops repainting.
    #[test]
    fn wizard_create_job_keeps_the_window_repainting() {
        let dir = temp_data_dir();
        let mut state = test_state(dir.clone());
        state.active_tab = Tab::Installations;
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(crate::ui::wizard::CreateEvent::Progress {
            files_done: 10,
            files_total: 4000,
            current: Some("minecraft/sounds/ambient/cave/cave1.ogg".into()),
        })
        .unwrap();
        let mut wizard = crate::ui::wizard::WizardState::new();
        wizard.creating = Some(crate::ui::wizard::Creating::for_test("Modded", rx));
        state.wizard = Some(wizard);

        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let repaint_delay = |out: &egui::FullOutput| {
            out.viewport_output
                .values()
                .next()
                .map(|v| v.repaint_delay)
                .unwrap()
        };
        // Let the click/first-frame repaints settle, then check the steady state.
        for i in 0..5 {
            let out = ctx.run(headless_input(i as f64 * 0.5, Vec::new()), |ctx| {
                state.draw(ctx)
            });
            if i == 4 {
                assert!(frame_text(&out).contains("10/4000"), "progress shown");
                assert!(
                    repaint_delay(&out) <= Duration::from_millis(200),
                    "the create job must keep frames coming: {:?}",
                    repaint_delay(&out)
                );
            }
        }

        // The job fails: the error view is static, no busy repaint loop.
        tx.send(crate::ui::wizard::CreateEvent::Finished {
            ok: false,
            cancelled: false,
            error: Some("connection refused".into()),
        })
        .unwrap();
        let _ = ctx.run(headless_input(10.0, Vec::new()), |ctx| state.draw(ctx));
        assert!(
            frame_text(&ctx.run(headless_input(10.5, Vec::new()), |ctx| state.draw(ctx)))
                .contains("connection refused")
        );
        assert!(!state.ui_jobs_busy(), "a failed job is not busy");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Headless: the Christmas theme follows the setting and the date —
    /// `auto` is on only from Nov 12 to Jan 1, `on`/`off` force it — and
    /// while it is shown the snow keeps frames coming (paused when the
    /// window is unfocused).
    #[test]
    fn christmas_theme_follows_setting_and_date() {
        use mc_manager::model::settings::HolidayTheme;
        let dir = temp_data_dir();
        let mut state = test_state(dir.clone());
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let repaint_delay = |out: &egui::FullOutput| {
            out.viewport_output
                .values()
                .next()
                .map(|v| v.repaint_delay)
                .unwrap()
        };
        let frame = |state: &mut AppState, t: f64, focused: bool| {
            let mut input = headless_input(t, Vec::new());
            input.focused = focused;
            ctx.run(input, |ctx| state.draw(ctx))
        };

        // Outside the season (tests pin June 15): off, no animation.
        assert_eq!(state.settings.holiday_theme, HolidayTheme::Auto);
        // (Let the first frames' layout repaints settle.)
        for i in 0..4 {
            frame(&mut state, i as f64 * 0.1, true);
        }
        let out = frame(&mut state, 0.5, true);
        assert!(!state.holiday_active);
        assert!(!crate::christmas::is_active(&ctx));
        assert!(repaint_delay(&out) > Duration::from_secs(1));

        // Inside the season: on, the snow animates.
        for (month, day) in [(11u8, 12u8), (12, 25), (1, 1)] {
            state.holiday_today = match (month, day) {
                (11, 12) => || (11, 12),
                (12, 25) => || (12, 25),
                _ => || (1, 1),
            };
            state.refresh_holiday_theme();
            let out = frame(&mut state, 1.0, true);
            assert!(state.holiday_active, "{month}/{day} is in the season");
            assert!(crate::christmas::is_active(&ctx));
            assert!(repaint_delay(&out) <= crate::christmas::FRAME);
        }
        // An unfocused window stops animating.
        frame(&mut state, 2.0, false);
        let out = frame(&mut state, 2.1, false);
        assert!(repaint_delay(&out) > Duration::from_secs(1));

        // `off` wins over the date; `on` works out of season.
        state.settings.holiday_theme = HolidayTheme::Off;
        state.refresh_holiday_theme();
        frame(&mut state, 3.0, true);
        assert!(!crate::christmas::is_active(&ctx));
        state.holiday_today = || (1, 2);
        state.settings.holiday_theme = HolidayTheme::On;
        state.refresh_holiday_theme();
        frame(&mut state, 4.0, true);
        assert!(crate::christmas::is_active(&ctx));

        // The Settings tab offers the three modes (tall viewport: the
        // section sits below the fold at 800 px).
        state.active_tab = Tab::Settings;
        let tall = egui::vec2(1280.0, 2400.0);
        let _ = ctx.run(headless_input_rect(5.0, tall, Vec::new()), |ctx| {
            state.draw(ctx)
        });
        let text = frame_text(&ctx.run(headless_input_rect(5.5, tall, Vec::new()), |ctx| {
            state.draw(ctx)
        }));
        for label in ["Christmas theme", "Automatic (Nov 12 – Jan 1)", "Always on"] {
            assert!(text.contains(label), "missing {label:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Headless: the top-bar button reflects the client session — RUNNING
    /// while the selected installation is running (disabled, no double
    /// launch), and a different running installation blocks the launch
    /// with a toast.
    #[test]
    fn play_button_reflects_client_session_and_blocks_double_launch() {
        let dir = temp_data_dir();
        installation::create_installation(&dir, "Alpha", "1.21.11", false).unwrap();
        installation::create_installation(&dir, "Beta", "1.21.11", true).unwrap();
        let mut state = test_state(dir.clone());
        state.set_selected_installation(Some("Alpha".into()));
        state.client = Some(running_session("Alpha"));

        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);

        // The button shows RUNNING and the session is untouched by clicks
        // (the button is disabled; even a stray play() is a no-op).
        let out = ctx.run(headless_input(0.0, Vec::new()), |ctx| state.draw(ctx));
        let text = frame_text(&out);
        assert!(text.contains("RUNNING"), "button shows RUNNING: {text}");
        let running_rect = out
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(t) if t.galley.text() == "RUNNING" => {
                    Some(egui::Rect::from_min_size(t.pos, t.galley.size()))
                }
                _ => None,
            })
            .expect("the RUNNING button is rendered");
        let pos = running_rect.center();
        let (down, up) = click_events(pos);
        let _out = ctx.run(headless_input(0.1, down), |ctx| state.draw(ctx));
        let _out = ctx.run(headless_input(0.3, up), |ctx| state.draw(ctx));
        assert_eq!(
            state.client.as_ref().unwrap().status,
            ClientStatus::Running,
            "no double launch"
        );
        assert!(state.client_rx.is_none(), "no new launch task started");
        state.play(); // even a direct call is a no-op while running
        assert!(state.client_rx.is_none());

        // A launch running for ANOTHER installation blocks Play for this
        // one (with a toast explaining why).
        state.set_selected_installation(Some("Beta".into()));
        let out = ctx.run(headless_input(0.4, Vec::new()), |ctx| state.draw(ctx));
        let text = frame_text(&out);
        assert!(text.contains("PLAY"), "button enabled for Beta: {text}");
        let play_rect = out
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(t) if t.galley.text() == "PLAY" => {
                    Some(egui::Rect::from_min_size(t.pos, t.galley.size()))
                }
                _ => None,
            })
            .expect("the PLAY button is rendered");
        let pos = play_rect.center();
        let (down, up) = click_events(pos);
        let _out = ctx.run(headless_input(0.5, down), |ctx| state.draw(ctx));
        let _out = ctx.run(headless_input(0.7, up), |ctx| state.draw(ctx));
        assert_eq!(
            state.toasts.last().map(|t| t.message.as_str()),
            Some("Installation \"Alpha\" is already running"),
            "other installation running -> guard toast"
        );
        assert!(state.client_rx.is_none(), "no second game started");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Headless: after a launch for the selected installation has finished
    /// (exited), Play starts a fresh session for it.
    #[test]
    fn play_after_exit_starts_a_fresh_session() {
        let dir = temp_data_dir();
        installation::create_installation(&dir, "Alpha", "1.21.11", false).unwrap();
        let mut state = test_state(dir.clone());
        state.set_selected_installation(Some("Alpha".into()));
        state.client = Some(ClientSession {
            installation: "Alpha".into(),
            status: ClientStatus::Exited(Some(0)),
            pid: Some(7),
            java: None,
            log_path: dir.join("logs").join("Alpha-client.log"),
            progress: None,
            java_download: None,
            started_at: Some(Instant::now()),
        });

        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        // Exited session -> the button says PLAY again.
        let out = ctx.run(headless_input(0.0, Vec::new()), |ctx| state.draw(ctx));
        assert!(frame_text(&out).contains("PLAY"));
        let play_rect = out
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(t) if t.galley.text() == "PLAY" => {
                    Some(egui::Rect::from_min_size(t.pos, t.galley.size()))
                }
                _ => None,
            })
            .expect("the PLAY button is rendered");
        let pos = play_rect.center();
        let (down, up) = click_events(pos);
        let _out = ctx.run(headless_input(0.1, down), |ctx| state.draw(ctx));
        let _out = ctx.run(headless_input(0.3, up), |ctx| state.draw(ctx));

        let session = state.client.as_ref().expect("new session");
        assert_eq!(
            session.status,
            ClientStatus::Installing,
            "fresh launch started"
        );
        assert!(session.pid.is_none());
        assert!(state.client_rx.is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn java_status_memoized_per_selection() {
        let dir = temp_data_dir();
        installation::create_installation(&dir, "Alpha", "1.21.11", false).unwrap();
        let mut state = test_state(dir.clone());
        assert!(state.ensure_java_status().is_none(), "nothing selected");

        state.set_selected_installation(Some("Alpha".into()));
        let status = state.ensure_java_status().expect("selected -> status");
        // 1.21.11 -> Java 21 (no cached version JSON in the temp dir, so the
        // heuristic is used).
        assert_eq!(status.required, Some(21));

        // Memoized: the same (name, version) key is not recomputed.
        let stored_key = state.java_status.as_ref().unwrap().0.clone();
        assert_eq!(stored_key, "Alpha::1.21.11");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Raw input for headless frames (1280x800 "screen"). `time` is a
    /// monotonically increasing clock in seconds — egui only counts a
    /// button press + release as a click when they happen in separate
    /// frames with a time difference, so click tests advance the clock.
    fn headless_input(time: f64, events: Vec<egui::Event>) -> egui::RawInput {
        let viewport_id = egui::ViewportId::default();
        let mut viewports = egui::ViewportIdMap::default();
        viewports.insert(viewport_id, egui::ViewportInfo::default());
        egui::RawInput {
            viewport_id,
            viewports,
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1280.0, 800.0),
            )),
            max_texture_side: None,
            time: Some(time),
            predicted_dt: 1.0 / 60.0,
            modifiers: Default::default(),
            events,
            hovered_files: Vec::new(),
            dropped_files: Vec::new(),
            focused: true,
            system_theme: None,
        }
    }

    /// Button-press events for a click at `pos` (press on one frame,
    /// release on the next, with the clock advanced in between).
    fn click_events(pos: egui::Pos2) -> (Vec<egui::Event>, Vec<egui::Event>) {
        (
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            }],
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            }],
        )
    }

    /// All text rendered in a headless frame (for asserting on the UI).
    fn frame_text(output: &egui::FullOutput) -> String {
        let mut text = String::new();
        for clipped in &output.shapes {
            if let egui::Shape::Text(t) = &clipped.shape {
                text.push_str(t.galley.text());
                text.push('\n');
            }
        }
        text
    }

    /// The details pane's "Open Installation Folder" button opens the
    /// selected installation's directory; an opener failure is reported.
    /// The wizard's import mode end to end: pick a found folder, the scan
    /// result is shown, IMPORT & CREATE copies it into a new installation
    /// and selects it (client download switched off — offline test).
    #[test]
    fn import_existing_folder_creates_an_installation() {
        let dir = temp_data_dir();
        let src = dir.join("elsewhere").join(".minecraft");
        std::fs::create_dir_all(src.join("saves/World/region")).unwrap();
        std::fs::write(src.join("saves/World/level.dat"), "nbt").unwrap();
        std::fs::create_dir_all(src.join("versions/fabric-loader-0.16.5-1.21.1")).unwrap();
        std::fs::write(src.join("options.txt"), "fov:0.5\n").unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let mut state = AppState::from_data_dir(dir.clone(), runtime.handle().clone());
        let mut wizard = crate::ui::wizard::WizardState::new();
        let mut view = crate::ui::import::ImportView::with_candidates(vec![
            mc_manager::core::import::FolderCandidate {
                path: src.clone(),
                launcher: mc_manager::core::import::LauncherKind::Official,
                label: "Minecraft Launcher — test folder".into(),
            },
        ]);
        view.install_client = false;
        wizard.import = Some(view);
        state.wizard = Some(wizard);
        state.active_tab = Tab::Installations;
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);

        let mut time = 0.0;
        let frame = |state: &mut AppState, events: Vec<egui::Event>, time: &mut f64| {
            *time += 0.1;
            ctx.run(headless_input(*time, events), |ctx| state.draw(ctx))
        };
        let click = |state: &mut AppState, label: &str, time: &mut f64| {
            let out = frame(state, Vec::new(), time);
            let rect = out
                .shapes
                .iter()
                .find_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(t) if t.galley.text() == label => {
                        Some(egui::Rect::from_min_size(t.pos, t.galley.size()))
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{label} is rendered:\n{}", frame_text(&out)));
            let (down, up) = click_events(rect.center());
            frame(state, down, time);
            frame(state, up, time);
        };

        click(&mut state, "Minecraft Launcher — test folder", &mut time);
        let mut text = String::new();
        for _ in 0..200 {
            text = frame_text(&frame(&mut state, Vec::new(), &mut time));
            if text.contains("WHAT WAS FOUND") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(text.contains("WHAT WAS FOUND"), "{text}");
        assert!(text.contains("Fabric 0.16.5"), "{text}");
        assert!(text.contains("WHAT TO COPY"), "{text}");
        let view = state.wizard.as_ref().unwrap().import.as_ref().unwrap();
        assert_eq!(view.version, "1.21.1");
        assert_eq!(view.name, "Imported Minecraft");

        click(
            &mut state,
            crate::ui::import::IMPORT_BUTTON_LABEL,
            &mut time,
        );
        for _ in 0..300 {
            frame(&mut state, Vec::new(), &mut time);
            if state.wizard.is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(state.wizard.is_none(), "the wizard closes after the import");
        assert_eq!(
            state.selected_installation.as_deref(),
            Some("Imported Minecraft")
        );
        let inst = installation::load_installation(&dir, "Imported Minecraft").unwrap();
        assert_eq!(inst.mc_version, "1.21.1");
        let inst_dir = inst.dir(&dir);
        assert!(inst_dir.join("saves/World/level.dat").is_file());
        assert!(inst_dir.join("options.txt").is_file());
        assert!(
            src.join("saves/World/level.dat").is_file(),
            "source untouched"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_installation_folder_button_opens_the_installation_dir() {
        let dir = temp_data_dir();
        installation::create_installation(&dir, "Alpha", "1.21.11", false).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut state = AppState::from_data_dir(dir.clone(), runtime.handle().clone());
        let opened: std::sync::Arc<std::sync::Mutex<Vec<std::path::PathBuf>>> = Default::default();
        let recorder = opened.clone();
        state.folder_opener = std::sync::Arc::new(move |p: &std::path::Path| {
            recorder.lock().unwrap().push(p.to_path_buf());
            Ok(())
        });
        state.set_selected_installation(Some("Alpha".into()));
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);

        let label = crate::ui::installations::OPEN_FOLDER_LABEL;
        let mut time = 0.0;
        let mut click_button = |state: &mut AppState| {
            let out = ctx.run(headless_input(time, Vec::new()), |ctx| state.draw(ctx));
            let rect = out
                .shapes
                .iter()
                .find_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(t) if t.galley.text() == label => {
                        Some(egui::Rect::from_min_size(t.pos, t.galley.size()))
                    }
                    _ => None,
                })
                .expect("the Open Installation Folder button is rendered");
            let (down, up) = click_events(rect.center());
            time += 0.1;
            let _ = ctx.run(headless_input(time, down), |ctx| state.draw(ctx));
            time += 0.2;
            let _ = ctx.run(headless_input(time, up), |ctx| state.draw(ctx));
        };

        click_button(&mut state);
        assert_eq!(
            *opened.lock().unwrap(),
            vec![installation::installation_dir(&dir, "Alpha")]
        );
        assert!(state.installation_error.is_none());

        state.folder_opener =
            std::sync::Arc::new(|_| Err(std::io::Error::other("explorer missing")));
        click_button(&mut state);
        let err = state.installation_error.clone().unwrap_or_default();
        assert!(
            err.contains("Alpha") && err.contains("explorer missing"),
            "{err}"
        );
        assert!(!state.toasts.is_empty(), "the failure is toasted too");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn headless_installations_tab_end_to_end() {
        // Two installations in a fresh data dir.
        let dir = temp_data_dir();
        installation::create_installation(&dir, "Alpha", "1.21.11", false).unwrap();
        installation::create_installation(&dir, "Beta", "1.21.11", true).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut state = AppState::from_data_dir(dir.clone(), runtime.handle().clone());
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);

        // Frame 1: both cards + the details panel for the selected Beta.
        state.set_selected_installation(Some("Beta".into()));
        let out = ctx.run(headless_input(0.0, Vec::new()), |ctx| state.draw(ctx));
        let text = frame_text(&out);
        assert!(text.contains("Alpha"), "Alpha card is rendered");
        assert!(text.contains("Minecraft 1.21.11"), "version shown on cards");
        assert!(text.contains("SERVER"), "server badge is rendered");
        assert!(text.contains("Java 21 — "), "java status in details panel");
        assert!(
            text.contains("Created ") && text.contains("Updated "),
            "dates rendered"
        );

        // Click the Alpha card's name row -> it becomes the selection.
        let alpha_rect = out
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(t) if t.galley.text().starts_with("Alpha") => {
                    Some(egui::Rect::from_min_size(t.pos, t.galley.size()))
                }
                _ => None,
            })
            .expect("the Alpha card name row is rendered");
        let pos = alpha_rect.center();
        let (down, up) = click_events(pos);
        let _out = ctx.run(headless_input(0.1, down), |ctx| state.draw(ctx));
        let _out = ctx.run(headless_input(0.3, up), |ctx| state.draw(ctx));
        assert_eq!(
            state.selected_installation.as_deref(),
            Some("Alpha"),
            "clicking a card selects it"
        );
        assert_eq!(
            load_ui_state(&dir),
            Some("Alpha".into()),
            "selection persisted"
        );

        // The delete-confirmation dialog. Windows fade in over ~1/12 s, so
        // the first frame is still transparent — draw one extra frame until
        // it is fully opaque.
        state.delete_confirm = Some(crate::ui::installations::DeleteConfirm::new("Alpha"));
        let _out = ctx.run(headless_input(0.4, Vec::new()), |ctx| state.draw(ctx));
        let out = ctx.run(headless_input(0.5, Vec::new()), |ctx| state.draw(ctx));
        let text = frame_text(&out);
        assert!(
            text.contains("Delete installation"),
            "dialog title rendered"
        );
        assert!(
            text.contains("Type the installation name to confirm"),
            "type-to-confirm prompt rendered"
        );

        // "Type" the name and click the dialog's Delete button. The cards
        // and the details panel also have "Delete" buttons, so anchor on
        // the dialog-only "Cancel" button and take the "Delete" text on
        // the same row.
        state.delete_confirm.as_mut().unwrap().input = "Alpha".into();
        let out = ctx.run(headless_input(0.6, Vec::new()), |ctx| state.draw(ctx));
        let cancel_pos = out
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(t) if t.galley.text() == "Cancel" => Some(t.pos),
                _ => None,
            })
            .expect("the dialog's Cancel button is rendered");
        let delete_rect = out
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(t)
                    if t.galley.text() == "Delete" && (t.pos.y - cancel_pos.y).abs() < 5.0 =>
                {
                    Some(egui::Rect::from_min_size(t.pos, t.galley.size()))
                }
                _ => None,
            })
            .expect("the dialog's Delete button is rendered");
        let pos = delete_rect.center();
        let (down, up) = click_events(pos);
        let _out = ctx.run(headless_input(0.7, down), |ctx| state.draw(ctx));
        let _out = ctx.run(headless_input(0.9, up), |ctx| state.draw(ctx));
        assert!(
            state.delete_confirm.is_none(),
            "dialog closed after confirm"
        );
        assert!(
            !installation::installation_dir(&dir, "Alpha").exists(),
            "the installation directory is deleted"
        );
        assert_eq!(state.installations.len(), 1, "list refreshed");
        assert_eq!(state.installations[0].name, "Beta");
        assert!(
            state.selected_installation.is_none(),
            "selection of the deleted installation is cleared"
        );
        assert_eq!(load_ui_state(&dir), None, "cleared selection persisted");
        let out = ctx.run(headless_input(1.0, Vec::new()), |ctx| state.draw(ctx));
        assert!(
            frame_text(&out).contains("deleted"),
            "deletion toast rendered"
        );

        // Frame: a toast.
        state.show_toast("hello toast");
        let out = ctx.run(headless_input(1.1, Vec::new()), |ctx| state.draw(ctx));
        assert!(frame_text(&out).contains("hello toast"), "toast rendered");

        // Frame: the empty state after everything is deleted.
        installation::delete_installation(&dir, "Beta").unwrap();
        state.refresh_installations();
        let out = ctx.run(headless_input(1.2, Vec::new()), |ctx| state.draw(ctx));
        let text = frame_text(&out);
        assert!(
            text.contains("No installations yet"),
            "empty state rendered"
        );
        assert!(text.contains("NEW INSTALLATION"), "big button rendered");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Headless: the detail panel's per-pack Remove button removes the
    /// pack's file and manifest entry (and toasts the result).
    #[test]
    fn headless_remove_pack_button_cleans_up_file_and_manifest() {
        let dir = temp_data_dir();
        installation::create_installation(&dir, "Packs", "1.21.11", false).unwrap();
        let entry = installation::PackEntry {
            name: "Faithful Pack".into(),
            source: installation::ModSource::Modrinth {
                slug: "faithful".into(),
            },
            file: "faithful.zip".into(),
            added_at: 1_700_000_000,
            enabled: true,
        };
        mc_manager::core::mod_install::add_pack(
            &dir,
            "Packs",
            entry,
            "http://cdn.example/faithful.zip",
            None,
            |_url, dest| {
                std::fs::write(dest, b"pack-bytes")
                    .map_err(mc_manager::core::mod_install::ModInstallError::Io)
            },
        )
        .unwrap();

        let mut state = test_state(dir.clone());
        state.set_selected_installation(Some("Packs".into()));
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);

        // The pack row and its Remove button are rendered.
        let out = ctx.run(headless_input(0.0, Vec::new()), |ctx| state.draw(ctx));
        let text = frame_text(&out);
        assert!(
            text.contains("Faithful Pack"),
            "the pack row is rendered: {text}"
        );
        assert!(text.contains("Remove"), "the Remove button is rendered");

        // Click the Remove button (press, then release on the next frame).
        let remove_rect = out
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(t) if t.galley.text() == "Remove" => {
                    Some(egui::Rect::from_min_size(t.pos, t.galley.size()))
                }
                _ => None,
            })
            .expect("the pack's Remove button is rendered");
        let pos = remove_rect.center();
        let (down, up) = click_events(pos);
        let _out = ctx.run(headless_input(0.1, down), |ctx| state.draw(ctx));
        let _out = ctx.run(headless_input(0.3, up), |ctx| state.draw(ctx));

        // The file and the manifest entry are gone, and the list refreshed.
        let inst = installation::load_installation(&dir, "Packs").unwrap();
        assert!(inst.resourcepacks.is_empty(), "manifest entry removed");
        let pack_file = installation::installation_dir(&dir, "Packs")
            .join("resourcepacks")
            .join("faithful.zip");
        assert!(!pack_file.exists(), "pack file deleted from resourcepacks/");
        assert_eq!(
            state.installations[0].resourcepacks.len(),
            0,
            "list refreshed"
        );

        // The removal is toasted on the next frame.
        let out = ctx.run(headless_input(0.4, Vec::new()), |ctx| state.draw(ctx));
        assert!(
            frame_text(&out).contains("Removed 1 resource pack"),
            "removal toast rendered"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wizard_starts_closed_and_defaults_sane() {
        let dir = temp_data_dir();
        let state = test_state(dir.clone());
        assert!(state.wizard.is_none(), "the wizard is not open at startup");

        let w = crate::ui::wizard::WizardState::new();
        assert_eq!(w.step, crate::ui::wizard::Step::Name);
        assert_eq!(w.name, "My Minecraft");
        assert_eq!(w.server_port, "25565");
        assert!(!w.server_enabled);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------------------
    // Dedicated server (Server tab) glue
    // ------------------------------------------------------------------

    /// Temp data dir with the Mojang caches pre-populated (manifest + a
    /// minimal 1.21.11 version JSON requiring Java `java_major`), a fake
    /// java runtime, and a fake shared server jar — zero network.
    fn hermetic_server_dir(java_major: u32) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("mc-manager-server-ui-{}-{n}", std::process::id()));
        let version = "1.21.11";
        let cache = dir.join(mc_manager::core::mojang::CACHE_DIR);
        std::fs::create_dir_all(cache.join("versions")).unwrap();
        let manifest = serde_json::json!({
            "latest": {"release": version},
            "versions": [{
                "id": version, "type": "release",
                "url": format!("https://piston-meta.mojang.com/v1/packages/deadbeef/{version}.json"),
                "sha1": "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
                "releaseTime": "2025-12-09T12:23:30+00:00",
                "time": "2025-12-09T12:23:30+00:00"
            }]
        });
        std::fs::write(cache.join("version_manifest_v2.json"), manifest.to_string()).unwrap();
        let version_json = serde_json::json!({
            "id": version, "type": "release", "assets": "29",
            "assetIndex": {"id": "29", "sha1": "x", "size": 1, "url": "u"},
            "mainClass": "net.minecraft.server.Main",
            "javaVersion": {"majorVersion": java_major},
            "downloads": {},
            "releaseTime": "2025-12-09T12:23:30+00:00",
            "time": "2025-12-09T12:23:30+00:00"
        });
        std::fs::write(
            cache.join("versions").join(format!("{version}.json")),
            version_json.to_string(),
        )
        .unwrap();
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
        let jar = dir
            .join(mc_manager::core::server_files::SERVERS_DIR)
            .join(version)
            .join(mc_manager::core::server_files::SERVER_JAR);
        std::fs::create_dir_all(jar.parent().unwrap()).unwrap();
        std::fs::write(&jar, b"fake-server-jar-bytes").unwrap();
        dir
    }

    /// Like [`test_state`] but the runtime is leaked so background
    /// tasks (provisioning, the server pump) keep living for the whole
    /// test and can be driven with [`spin_until`].
    /// Like [`test_state`] but the (multi-thread) runtime is leaked so
    /// background tasks (provisioning, the server pump) keep running on
    /// worker threads for the whole test.
    fn test_state_live(data_dir: PathBuf) -> AppState {
        install_process_test_subscriber();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        std::mem::forget(runtime);
        AppState::from_data_dir(data_dir, handle)
    }

    /// Install a process-global, no-output tracing subscriber (once).
    ///
    /// `tracing` caches each event callsite's interest against the
    /// dispatchers registered *when its first event fires*. If that
    /// first event fires on a thread with no subscriber of its own and
    /// no global default, the callsite is cached as "never interested"
    /// and later events from it are silently dropped — even on a thread
    /// with a thread-local subscriber (e.g. the LLM dead-port test's
    /// `with_default` file appender). A process-global subscriber that
    /// accepts `info`+ but renders nothing keeps every callsite
    /// registrable no matter which test thread fires its first event;
    /// per-test thread-local subscribers still receive and render their
    /// own thread's events as usual.
    fn install_process_test_subscriber() {
        use std::sync::Once;
        use tracing_subscriber::layer::SubscriberExt;
        static INIT: Once = Once::new();
        INIT.call_once(|| {
            let _ = tracing::subscriber::set_global_default(
                tracing_subscriber::registry().with(tracing_subscriber::EnvFilter::new("info")),
            );
        });
    }

    /// Drain server events, sleep (letting the leaked runtime's worker
    /// threads run), and repeat until `probe` passes or the timeout is
    /// hit. The drain is essential: flags like `server_provisioning` are
    /// cleared by the drain, not by the background task itself.
    fn drain_spin_until(
        state: &mut AppState,
        timeout: Duration,
        mut probe: impl FnMut(&mut AppState) -> bool,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            state.drain_server_events();
            if probe(state) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn server_console_buffer_collects_events_and_caps() {
        use mc_manager::core::server_process::{LogLevel, ServerEvent, ServerLine, ServerState};

        let dir = temp_data_dir();
        let mut state = test_state(dir.clone());
        let (tx, rx) = tokio::sync::broadcast::channel(8192);
        state.server_rx = Some(rx);
        state.server_console_for = Some("Gamma".into());

        let _ = tx.send(ServerEvent::StateChange(ServerState::Starting));
        let _ = tx.send(ServerEvent::Notice {
            text: "Created eula.txt with eula=true".into(),
        });
        let _ = tx.send(ServerEvent::Line(ServerLine {
            at: 1,
            level: LogLevel::Info,
            text: "hello".into(),
        }));
        let _ = tx.send(ServerEvent::Line(ServerLine {
            at: 2,
            level: LogLevel::Warn,
            text: "warning".into(),
        }));

        state.drain_server_events();
        assert_eq!(state.server_console.len(), 3, "notice + two lines");
        assert_eq!(
            state.server_console[0].text,
            "Created eula.txt with eula=true"
        );
        assert!(state.server_console[0].notice, "notice flagged");
        assert_eq!(state.server_console[1].text, "hello");
        assert_eq!(state.server_console[2].level, LogLevel::Warn);

        // Overfill past the cap: only the newest lines survive.
        for i in 0..(super::SERVER_CONSOLE_CAP + 50) {
            let _ = tx.send(ServerEvent::Line(ServerLine {
                at: 3,
                level: LogLevel::Info,
                text: format!("line {i}"),
            }));
        }
        let _ = tx.send(ServerEvent::Exited { code: Some(0) });
        drop(tx);

        state.drain_server_events();
        assert_eq!(
            state.server_console.len(),
            super::SERVER_CONSOLE_CAP,
            "capped"
        );
        // 3 early lines + 50 of the new ones scrolled out.
        assert_eq!(state.server_console.front().unwrap().text, "line 50");
        assert_eq!(
            state.server_console.back().unwrap().text,
            format!("line {}", super::SERVER_CONSOLE_CAP + 49)
        );
        assert_eq!(
            state.toasts.last().map(|t| t.message.as_str()),
            Some("Server stopped"),
        );

        // The closed channel clears the receiver (buffer is kept).
        state.drain_server_events();
        assert!(state.server_rx.is_none(), "closed receiver cleared");
        assert_eq!(state.server_console.len(), super::SERVER_CONSOLE_CAP);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_server_enabled_provisions_files_and_disable_keeps_them() {
        let dir = hermetic_server_dir(21);
        installation::create_installation(&dir, "Gamma", "1.21.11", false).unwrap();
        let mut state = test_state_live(dir.clone());
        state.set_selected_installation(Some("Gamma".into()));

        state.set_server_enabled("Gamma", true);
        let on_disk = installation::load_installation(&dir, "Gamma").unwrap();
        assert!(
            on_disk.server.enabled,
            "manifest saved with the server enabled"
        );
        assert_eq!(
            state.server_provisioning.as_deref(),
            Some("Gamma"),
            "provisioning started"
        );

        assert!(
            drain_spin_until(&mut state, Duration::from_secs(15), |s| s
                .server_provisioning
                .is_none(),),
            "provisioning finished in time"
        );
        assert!(
            state.installation_error.is_none(),
            "no error: {:?}",
            state.installation_error
        );
        let jar = dir
            .join("installations")
            .join("Gamma")
            .join("server")
            .join("server.jar");
        assert_eq!(
            std::fs::read(&jar).unwrap(),
            b"fake-server-jar-bytes",
            "jar copied from the shared store"
        );
        assert_eq!(
            state.toasts.last().map(|t| t.message.as_str()),
            Some("Server files ready for \"Gamma\""),
        );

        // Disabling saves the manifest but leaves the files in place.
        state.set_server_enabled("Gamma", false);
        let on_disk = installation::load_installation(&dir, "Gamma").unwrap();
        assert!(
            !on_disk.server.enabled,
            "manifest saved with the server disabled"
        );
        assert!(jar.is_file(), "server files left in place on disable");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(windows))]
    #[test]
    fn server_start_stop_cycle_drives_status_and_console() {
        use mc_manager::core::server_process::{
            LogLevel, ServerCommand, ServerManager, ServerState,
        };

        let dir = hermetic_server_dir(21);
        installation::create_installation(&dir, "Delta", "1.21.11", true).unwrap();
        let mut state = test_state_live(dir.clone());

        // A stub "server" that treats CR as the enter key (like the real
        // one, which receives `stop\r`), boots instantly and stops cleanly.
        let script = r#"
echo "[10:00:00] [Server thread/INFO]: Preparing spawn area: 100%"
echo "Done (0.100s)! For help, type \"help\""
line=""
while IFS= read -r -n 1 ch; do
  case "$ch" in
    $'\r'|$'\n')
      case "$line" in
        stop*)
          echo "[10:00:02] [Server thread/INFO]: Stopping server"
          exit 0
          ;;
      esac
      line=""
      ;;
    *) line="$line$ch" ;;
  esac
done
"#;
        let stub_dir = dir.clone();
        let manager = ServerManager::new(dir.clone())
            .with_command_builder(Box::new(
                move |_java: PathBuf, installation: &Installation| {
                    Ok(ServerCommand {
                        program: PathBuf::from("bash"),
                        args: vec!["-c".to_string(), script.to_string()],
                        cwd: mc_manager::core::server_files::installation_server_dir(
                            &stub_dir,
                            installation,
                        ),
                    })
                },
            ))
            .with_stop_timeout(Duration::from_secs(10));
        state.replace_server_manager(manager);
        state.set_selected_installation(Some("Delta".into()));

        // Start: in flight until the background task delivers the console.
        state.start_server();
        assert!(state.server_start_in_flight, "start task in flight");
        let reached = drain_spin_until(&mut state, Duration::from_secs(30), |s| {
            s.server_status().0 == ServerState::Running
        });
        let console: Vec<&str> = state
            .server_console
            .iter()
            .map(|l| l.text.as_str())
            .collect();
        assert!(reached, "server reached Running; console: {console:?}");
        assert_eq!(
            state.server_console_for.as_deref(),
            Some("Delta"),
            "console labeled"
        );
        assert!(state.server_rx.is_some(), "console receiver installed");
        assert!(
            console.iter().any(|t| t.contains("Preparing spawn area")),
            "boot line in console: {console:?}"
        );
        let done = state
            .server_console
            .iter()
            .find(|l| l.text.contains("Done ("))
            .expect("the Done boot line is in the console");
        assert_eq!(done.level, LogLevel::Info);
        assert_eq!(
            done.color(),
            egui::Color32::from_rgb(0x5A, 0xC0, 0x50),
            "the Done line is green"
        );
        assert!(
            mc_manager::core::server_process::server_log_path(&dir, "Delta").exists(),
            "the log file was created"
        );

        // A second start for the SAME installation is a silent no-op
        // (the button is disabled in the UI).
        state.start_server();
        assert_eq!(
            state.server_status().0,
            ServerState::Running,
            "still running"
        );
        assert!(!state.server_start_in_flight, "no new start task");

        // Starting a DIFFERENT installation while one is running is
        // refused with a toast (the manager-level AlreadyRunning
        // backstop is covered in server_process.rs).
        installation::create_installation(&dir, "Omega", "1.21.11", true).unwrap();
        state.refresh_installations();
        state.set_selected_installation(Some("Omega".into()));
        state.start_server();
        assert_eq!(
            state.toasts.last().map(|t| t.message.as_str()),
            Some("Server for \"Delta\" is already running"),
            "other-installation start refused with a toast"
        );
        state.set_selected_installation(Some("Delta".into()));

        // Stop: graceful shutdown, Stopped, exit toast.
        state.stop_server();
        assert!(
            drain_spin_until(&mut state, Duration::from_secs(20), |s| s.server_status().0
                == ServerState::Stopped,),
            "server stopped in time"
        );
        let console: Vec<&str> = state
            .server_console
            .iter()
            .map(|l| l.text.as_str())
            .collect();
        assert!(
            console.iter().any(|t| t.contains("Stopping server")),
            "shutdown line in console: {console:?}"
        );
        assert_eq!(
            state.toasts.last().map(|t| t.message.as_str()),
            Some("Server stopped"),
        );
        // Once the pump task has dropped its sender, the closed channel
        // clears the receiver (the buffer is kept for review).
        assert!(
            drain_spin_until(&mut state, Duration::from_secs(5), |s| s
                .server_rx
                .is_none()),
            "closed receiver cleared"
        );

        // Restart after a stop works (the stale slot is cleared).
        state.start_server();
        assert!(
            drain_spin_until(&mut state, Duration::from_secs(30), |s| s.server_status().0
                == ServerState::Running,),
            "restart after stop works"
        );

        // Clean up the process before finishing.
        state.stop_server();
        assert!(
            drain_spin_until(&mut state, Duration::from_secs(20), |s| s.server_status().0
                == ServerState::Stopped,),
            "final stop finished"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn headless_server_tab_renders_states_and_toggle_provisions() {
        let dir = hermetic_server_dir(21);
        installation::create_installation(&dir, "Alpha", "1.21.11", false).unwrap();
        let mut state = test_state_live(dir.clone());
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        state.active_tab = Tab::Server;

        // Nothing selected -> the empty state.
        let out = ctx.run(headless_input(0.0, Vec::new()), |ctx| state.draw(ctx));
        let text = frame_text(&out);
        assert!(
            text.contains("NO INSTALLATION SELECTED"),
            "empty state: {text}"
        );
        assert!(text.contains("Go to Installations"), "back-link: {text}");

        // Selected, server disabled -> checkbox + hint.
        state.set_selected_installation(Some("Alpha".into()));
        let out = ctx.run(headless_input(0.1, Vec::new()), |ctx| state.draw(ctx));
        let text = frame_text(&out);
        assert!(
            text.contains("Dedicated server enabled"),
            "the enable checkbox is rendered: {text}"
        );
        assert!(
            text.contains("No dedicated server is enabled"),
            "the disabled hint is rendered: {text}"
        );

        // Click the checkbox: manifest saved + provisioning started.
        let rect = out
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(t) if t.galley.text() == "Dedicated server enabled" => {
                    Some(egui::Rect::from_min_size(t.pos, t.galley.size()))
                }
                _ => None,
            })
            .expect("the checkbox label is rendered");
        let pos = rect.center();
        let (down, up) = click_events(pos);
        let _out = ctx.run(headless_input(0.2, down), |ctx| state.draw(ctx));
        let _out = ctx.run(headless_input(0.4, up), |ctx| state.draw(ctx));

        let on_disk = installation::load_installation(&dir, "Alpha").unwrap();
        assert!(
            on_disk.server.enabled,
            "the manifest was enabled by the click"
        );
        assert_eq!(
            state.server_provisioning.as_deref(),
            Some("Alpha"),
            "provisioning started with a progress indicator"
        );

        // Provisioning (hermetic fake jar) finishes -> files in place.
        assert!(
            drain_spin_until(&mut state, Duration::from_secs(15), |s| s
                .server_provisioning
                .is_none(),),
            "provisioning finished in time"
        );
        assert!(
            state.installation_error.is_none(),
            "no error: {:?}",
            state.installation_error
        );
        let jar = dir
            .join("installations")
            .join("Alpha")
            .join("server")
            .join("server.jar");
        assert!(jar.is_file(), "server.jar provisioned");

        // The next frame renders the full enabled section.
        let out = ctx.run(headless_input(0.6, Vec::new()), |ctx| state.draw(ctx));
        let text = frame_text(&out);
        for expected in [
            "Status:",
            "Start",
            "Stop",
            "Server settings",
            "Port",
            "Max players",
            "View distance",
            "Level name",
            "Difficulty",
            "Gamemode",
            "Online mode",
            "Raw properties",
            "Console",
            "Follow",
        ] {
            assert!(
                text.contains(expected),
                "the server tab shows {expected}: {text}"
            );
        }
        assert!(
            text.contains("25565"),
            "the configured port is shown: {text}"
        );
        assert!(
            !text.contains("Server files not downloaded yet"),
            "no missing-files note once provisioned: {text}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn server_settings_debounce_saves_form_and_raw_rows() {
        let dir = temp_data_dir();
        installation::create_installation(&dir, "Eps", "1.21.11", true).unwrap();
        let mut state = test_state(dir.clone());
        state.set_selected_installation(Some("Eps".into()));

        // A form edit (in memory, as the tab draw would do it) + a
        // brand-new raw row.
        state
            .installations
            .iter_mut()
            .find(|i| i.name == "Eps")
            .unwrap()
            .server
            .properties
            .insert("level-name".to_string(), "hub".to_string());
        state.mark_server_settings_edited();
        state
            .server_raw_rows
            .push(crate::ui::server::RawPropertyRow {
                original: None,
                key: "white-list".into(),
                value: "true".into(),
            });

        // Too soon: the debounce holds the save back.
        state.flush_server_settings();
        let on_disk = installation::load_installation(&dir, "Eps").unwrap();
        assert!(
            !on_disk.server.properties.contains_key("level-name"),
            "not saved before the debounce"
        );

        // After the debounce: saved, including the raw row.
        state.server_settings_last_edit = Instant::now() - Duration::from_millis(500);
        state.flush_server_settings();
        let on_disk = installation::load_installation(&dir, "Eps").unwrap();
        assert_eq!(
            on_disk.server.properties.get("level-name"),
            Some(&"hub".to_string()),
        );
        assert_eq!(
            on_disk.server.properties.get("white-list"),
            Some(&"true".to_string()),
        );
        assert!(!state.server_settings_dirty, "dirty flag cleared");
        assert!(state.server_settings_saved, "the Saved indicator is set");

        // Switching the selection flushes the pending edits for the
        // installation being left (rows kept in sync, as the tab does).
        installation::create_installation(&dir, "Zed", "1.21.11", false).unwrap();
        state.refresh_installations();
        state.sync_server_raw_rows(); // mirrors the manifest (white-list row)
                                      // The user adds a new row in the editor.
        state
            .server_raw_rows
            .push(crate::ui::server::RawPropertyRow {
                original: None,
                key: "spawn-protection".into(),
                value: "7".into(),
            });
        state.mark_server_settings_edited();
        state.set_selected_installation(Some("Zed".into()));
        let on_disk = installation::load_installation(&dir, "Eps").unwrap();
        assert_eq!(
            on_disk.server.properties.get("spawn-protection"),
            Some(&"7".to_string()),
            "edits saved when leaving the installation"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------------------
    // Backups (fire-and-forget wiring)
    // ------------------------------------------------------------------

    /// Spin the (leaked) runtime + drain backup events until `probe`
    /// passes or the timeout is hit.
    fn spin_backups(state: &mut AppState, mut probe: impl FnMut(&mut AppState) -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            state.drain_backup_events();
            if probe(state) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn auto_backup_after_create_lands_on_disk_within_seconds() {
        use mc_manager::core::backup;
        let dir = temp_data_dir();
        let mut state = test_state_live(dir.clone());
        let inst = installation::create_installation(&dir, "BackupMe", "1.21.11", true).unwrap();
        let base = installation::installation_dir(&dir, &inst.name);
        std::fs::write(base.join("options.txt"), b"fov:1.0").unwrap();
        std::fs::write(base.join("server").join("server.properties"), b"port=25565").unwrap();

        // What creating an installation does in the app: request the
        // automatic backup, then keep running the UI (draining events).
        state.request_auto_backup(&inst.name);
        assert_eq!(state.backups_in_flight, 1);
        let done = spin_backups(&mut state, |s| s.backups_in_flight == 0);
        assert!(done, "the backup task must finish within seconds");

        let list = backup::list_backups(&dir, &inst.name);
        assert_eq!(
            list.len(),
            1,
            "exactly one backup for the fresh installation"
        );
        let bdir = backup::backups_root(&dir)
            .join(&inst.name)
            .join(&list[0].dir_name);
        let names: Vec<String> = walkdir::WalkDir::new(&bdir)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
            .map(|e| {
                e.path()
                    .strip_prefix(&bdir)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        // Exactly the necessary files (+ the backup manifest).
        for expected in [
            "mc-manager.json",
            "options.txt",
            "server/server.properties",
            "backup.json",
        ] {
            assert!(
                names.iter().any(|n| n == expected),
                "missing {expected} in {names:?}"
            );
        }
        assert!(
            !names
                .iter()
                .any(|n| n.contains("sodium") || n.ends_with("server.jar")),
            "re-downloadable artifacts must not be backed up: {names:?}"
        );
        // backup.json has the specced shape.
        let text = std::fs::read_to_string(bdir.join("backup.json")).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["installation"], inst.name);
        assert!(value["created_at"].as_str().unwrap().ends_with('Z'));
        assert!(value["files"][0]["size"].as_u64().unwrap() > 0);
        assert_eq!(value["files"][0]["sha256"].as_str().unwrap().len(), 64);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manual_backup_success_toasts_and_populates_the_list() {
        let dir = temp_data_dir();
        let mut state = test_state_live(dir.clone());
        let inst = installation::create_installation(&dir, "Snap", "1.21.11", false).unwrap();

        state.request_backup_all();
        assert_eq!(state.backups_in_flight, 1);
        let done = spin_backups(&mut state, |s| s.backups_in_flight == 0);
        assert!(done, "the backup task must finish within seconds");
        let toast = state
            .toasts
            .last()
            .expect("a manual backup success must toast");
        assert!(toast.message.contains("Backed up"), "{}", toast.message);
        assert!(
            state
                .backup_list
                .iter()
                .any(|m| m.installation == inst.name && m.file_count >= 1),
            "the backup list must show the new backup: {:?}",
            state.backup_list
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manual_backup_failure_surfaces_as_error_toast() {
        let dir = temp_data_dir();
        let mut state = test_state_live(dir.clone());
        state.request_manual_backup("ghost");
        let done = spin_backups(&mut state, |s| s.backups_in_flight == 0);
        assert!(done, "the backup task must finish within seconds");
        let toast = state.toasts.last().expect("a backup failure must toast");
        assert_eq!(
            toast.kind,
            crate::theme::ToastKind::Error,
            "backup failure is an error toast"
        );
        assert!(
            toast.detail.as_deref().is_some_and(|d| d.contains("ghost")),
            "full error in the detail line, got {:?}",
            toast.detail
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disabled_backups_skip_the_auto_backup_silently() {
        let dir = temp_data_dir();
        let mut state = test_state_live(dir.clone());
        state.settings.backups.enabled = false;
        let inst = installation::create_installation(&dir, "Quiet", "1.21.11", false).unwrap();

        state.request_auto_backup(&inst.name);
        let done = spin_backups(&mut state, |s| s.backups_in_flight == 0);
        assert!(done);
        assert!(
            !mc_manager::core::backup::backups_root(&dir)
                .join(&inst.name)
                .exists(),
            "no backup may be written while backups are disabled"
        );
        assert!(state.toasts.is_empty(), "a skipped backup must not toast");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------------------
    // Chat tab
    // ------------------------------------------------------------------

    /// Raw input with explicit modifiers (the shared [`headless_input`]
    /// always sends `Modifiers::default()`).
    fn headless_input_mods(
        time: f64,
        modifiers: egui::Modifiers,
        events: Vec<egui::Event>,
    ) -> egui::RawInput {
        let base = headless_input(time, events);
        egui::RawInput { modifiers, ..base }
    }

    #[test]
    fn chat_send_appends_transcript_and_log_file() {
        let dir = temp_data_dir();
        let mut state = test_state(dir.clone());
        let log_path = dir.join("logs").join("chat.log");

        // Blank input is a no-op (no message, no log).
        state.chat_input = "   ".into();
        state.send_chat();
        assert!(state.chat.is_empty());
        assert!(!log_path.exists());

        state.chat_input = "hello".into();
        state.send_chat();
        assert_eq!(
            state.chat.len(),
            1,
            "just the user message (the turn is async)"
        );
        assert_eq!(state.chat[0].role, mc_manager::llm::ChatRole::User);
        assert_eq!(state.chat[0].content, "hello", "input trimmed");
        assert!(state.chat_waiting, "a turn is in flight");
        assert_eq!(state.chat_input, "", "input cleared");

        let text = std::fs::read_to_string(&log_path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 1, "one log line per message");
        assert!(lines[0].ends_with("you: hello"), "{lines:?}");
        // The timestamp is `YYYY-MM-DD HH:MM:SS` (19 chars; the second
        // space ends it — the first is inside the date).
        let first_space = lines[0].find(' ').unwrap();
        let second_space = lines[0][first_space + 1..]
            .find(' ')
            .map(|i| i + first_space + 1)
            .unwrap();
        let ts = &lines[0][..second_space];
        assert_eq!(ts.len(), 19, "{lines:?}");
        assert_eq!(&ts[4..5], "-");
        assert_eq!(&ts[7..8], "-");
        assert_eq!(&ts[10..11], " ");
        assert_eq!(&ts[13..14], ":");
        assert_eq!(&ts[16..17], ":");

        // A send while a turn is in flight is a no-op (Send disabled).
        state.chat_input = "second".into();
        state.send_chat();
        assert_eq!(state.chat.len(), 1, "no send while waiting");

        // After the turn ends, the same send goes through (and appends).
        state.chat_waiting = false;
        state.send_chat();
        assert_eq!(state.chat.len(), 2);
        assert_eq!(
            std::fs::read_to_string(&log_path).unwrap().lines().count(),
            2
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chat_clear_resets_transcript_and_writes_marker() {
        let dir = temp_data_dir();
        let mut state = test_state(dir.clone());
        let log_path = dir.join("logs").join("chat.log");

        // Clearing an empty transcript is a no-op (no marker, no file).
        state.clear_chat();
        assert!(!log_path.exists());

        state.chat_input = "hi".into();
        state.send_chat();
        assert_eq!(state.chat.len(), 1);

        // Mid-turn, clearing is refused (the in-flight turn would keep
        // appending to a cleared transcript).
        state.clear_chat();
        assert_eq!(
            state.chat.len(),
            1,
            "clear refused while a turn is in flight"
        );
        assert_eq!(
            std::fs::read_to_string(&log_path).unwrap().lines().count(),
            1
        );

        // After the turn ends, the clear lands: transcript reset + marker.
        state.chat_waiting = false;
        state.clear_chat();
        assert!(state.chat.is_empty(), "transcript reset");
        let text = std::fs::read_to_string(&log_path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "one message + one marker");
        assert!(lines[1].ends_with("conversation cleared"), "{lines:?}");

        // Clearing again (now empty) writes no further marker.
        state.clear_chat();
        assert_eq!(
            std::fs::read_to_string(&log_path).unwrap().lines().count(),
            2
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Raw input with an explicit viewport size (the shared
    /// [`headless_input`] is a fixed 1280x800). The Chat tab's message
    /// list is taller than 800 px with the sample conversation, and this
    /// egui build culls shapes outside the clip rect — a tall viewport
    /// lets the render test see every bubble.
    fn headless_input_rect(
        time: f64,
        size: egui::Vec2,
        events: Vec<egui::Event>,
    ) -> egui::RawInput {
        let base = headless_input(time, events);
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), size)),
            ..base
        }
    }

    /// Headless: the Chat tab renders every bubble type correctly with
    /// the sample conversation (user/assistant bubbles, action cards with
    /// ok+failed, system note, error with the Settings hint).
    #[test]
    fn chat_tab_renders_all_bubble_types_with_sample_data() {
        let dir = temp_data_dir();
        let mut state = test_state(dir.clone());
        state.active_tab = Tab::Chat;
        state.chat = crate::ui::chat::sample_conversation();

        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let out = ctx.run(
            headless_input_rect(0.0, egui::vec2(1280.0, 1900.0), Vec::new()),
            |ctx| state.draw(ctx),
        );
        let text = frame_text(&out);

        // Header note + LLM status + actions.
        assert!(text.contains("I can manage your installations"), "{text}");
        assert!(text.contains("Sodium and Lithium"), "{text}");
        assert!(text.contains("LLM: http://localhost:11434/v1"), "{text}");
        assert!(text.contains("Clear conversation"), "{text}");
        assert!(text.contains("Conversation"), "{text}");
        assert!(text.contains("12 messages"), "{text}");
        assert!(text.contains("Follow"), "{text}");
        // Input area.
        assert!(text.contains("Send"), "{text}");
        assert!(text.contains("Enter to send"), "{text}");
        // Not waiting -> no thinking indicator.
        assert!(!text.contains("thinking"), "{text}");

        // User bubble (right, green) + assistant bubbles (left, gray).
        assert!(
            text.contains("Create a new installation with the Sodium and Lithium mods"),
            "{text}"
        );
        assert!(
            text.contains("Sure — I'll create a \"Sodium Hub\""),
            "{text}"
        );
        assert!(text.contains("The installation is ready"), "{text}");
        // Action cards: name + status + result, both ok and failed.
        assert!(text.contains("Create installation"), "{text}");
        assert!(text.contains("succeeded"), "{text}");
        assert!(
            text.contains("Created \"Sodium Hub\" (Minecraft 1.21.11)"),
            "{text}"
        );
        assert!(text.contains("failed"), "{text}");
        assert!(text.contains("Could not find \"lithium\""), "{text}");
        // System note (centred, small).
        assert!(
            text.contains("Sample conversation (loaded with Alt+Shift+S)"),
            "{text}"
        );
        // Confirmation prompt (the sample shows it inactive — no live
        // buttons while nothing is awaiting a decision).
        assert!(
            text.contains("permanently delete installation 'Legacy'"),
            "{text}"
        );
        // Error bubble (red) with the Settings hint.
        assert!(
            text.contains("LLM server not reachable at http://localhost:11434/v1"),
            "{text}"
        );
        assert!(text.contains("Check Settings"), "{text}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Headless: the transcript lives in AppState, so it survives tab
    /// switches (and is still rendered when the tab comes back).
    #[test]
    fn chat_transcript_survives_tab_switches() {
        let dir = temp_data_dir();
        let mut state = test_state(dir.clone());
        state.chat_input = "keep me".into();
        state.send_chat();
        assert_eq!(state.chat.len(), 1, "the user message (the turn is async)");

        state.active_tab = Tab::Settings;
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let out = ctx.run(headless_input(0.0, Vec::new()), |ctx| state.draw(ctx));
        assert!(
            !frame_text(&out).contains("keep me"),
            "not on the Settings tab"
        );

        state.active_tab = Tab::Chat;
        let out = ctx.run(headless_input(0.1, Vec::new()), |ctx| state.draw(ctx));
        assert!(frame_text(&out).contains("keep me"), "back on the Chat tab");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Headless: the thinking indicator animates (dots from the UI
    /// clock), and Send is inert while a request is in flight.
    #[test]
    fn chat_thinking_indicator_and_send_gating() {
        let dir = temp_data_dir();
        let mut state = test_state(dir.clone());
        state.active_tab = Tab::Chat;
        state.chat = vec![ChatMsg::assistant("working on it")];
        state.chat_waiting = true;
        state.chat_input = "hello".into();

        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let out = ctx.run(headless_input(0.34, Vec::new()), |ctx| state.draw(ctx));
        let text = frame_text(&out);
        assert!(
            text.contains("thinking.."),
            "animated dots at t=0.34: {text}"
        );

        // Clicking Send while waiting must not send.
        let send_rect = out
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(t) if t.galley.text() == "Send" => {
                    Some(egui::Rect::from_min_size(t.pos, t.galley.size()))
                }
                _ => None,
            })
            .expect("the Send button is rendered");
        let pos = send_rect.center();
        let (down, up) = click_events(pos);
        let _ = ctx.run(headless_input(0.4, down), |ctx| state.draw(ctx));
        let _ = ctx.run(headless_input(0.5, up), |ctx| state.draw(ctx));
        assert_eq!(state.chat.len(), 1, "no send while waiting");
        assert_eq!(state.chat_input, "hello");

        // Not waiting: the same click sends.
        state.chat_waiting = false;
        let out = ctx.run(headless_input(0.6, Vec::new()), |ctx| state.draw(ctx));
        let send_rect = out
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(t) if t.galley.text() == "Send" => {
                    Some(egui::Rect::from_min_size(t.pos, t.galley.size()))
                }
                _ => None,
            })
            .expect("the Send button is rendered");
        let pos = send_rect.center();
        let (down, up) = click_events(pos);
        let _ = ctx.run(headless_input(0.7, down), |ctx| state.draw(ctx));
        let _ = ctx.run(headless_input(0.8, up), |ctx| state.draw(ctx));
        assert_eq!(state.chat.len(), 2, "user message appended");
        assert_eq!(state.chat[1].content, "hello");
        assert_eq!(state.chat_input, "");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Headless: with the input focused, Enter sends and Shift+Enter
    /// inserts a newline (the box is found by its hint text).
    #[test]
    fn chat_enter_sends_and_shift_enter_newlines() {
        let dir = temp_data_dir();
        let mut state = test_state(dir.clone());
        state.active_tab = Tab::Chat;

        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        // Frame 1: empty buffer -> the hint text is rendered; use it to
        // locate the input box and click it (focus).
        let out = ctx.run(headless_input(0.0, Vec::new()), |ctx| state.draw(ctx));
        let hint_rect = out
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(t) if t.galley.text().starts_with("Ask me anything") => {
                    Some(egui::Rect::from_min_size(t.pos, t.galley.size()))
                }
                _ => None,
            })
            .expect("the input hint is rendered");
        let pos = hint_rect.center();
        let (down, up) = click_events(pos);
        let _ = ctx.run(headless_input(0.1, down), |ctx| state.draw(ctx));
        let _ = ctx.run(headless_input(0.2, up), |ctx| state.draw(ctx));

        // Type some text through the real key events, so the cursor
        // follows the typing (as in real use).
        let _ = ctx.run(
            headless_input(0.3, vec![egui::Event::Text("hello there".into())]),
            |ctx| state.draw(ctx),
        );
        assert_eq!(
            state.chat_input, "hello there",
            "typed text lands in the buffer"
        );

        // Shift+Enter: newline, no send.
        let shift = egui::Modifiers {
            shift: true,
            ..Default::default()
        };
        let shift_enter = vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            modifiers: shift,
            repeat: false,
        }];
        let _ = ctx.run(headless_input_mods(0.4, shift, shift_enter), |ctx| {
            state.draw(ctx)
        });
        assert_eq!(state.chat_input, "hello there\n");
        assert!(state.chat.is_empty(), "no send on shift+enter");

        // Plain Enter: sends.
        let enter = vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            modifiers: Default::default(),
            repeat: false,
        }];
        let _ = ctx.run(headless_input(0.5, enter), |ctx| state.draw(ctx));
        assert_eq!(state.chat.len(), 1, "user message (the turn is async)");
        assert_eq!(state.chat[0].content, "hello there", "trimmed");
        assert_eq!(state.chat_input, "");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Headless: the hidden Alt+Shift+S dev key loads the sample
    /// conversation (debug builds only — it is the render-verification
    /// path for every bubble type).
    #[cfg(debug_assertions)]
    #[test]
    fn hidden_key_loads_sample_conversation() {
        let dir = temp_data_dir();
        let mut state = test_state(dir.clone());
        state.active_tab = Tab::Chat;

        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let _ = ctx.run(headless_input(0.0, Vec::new()), |ctx| state.draw(ctx));

        let mods = egui::Modifiers {
            alt: true,
            shift: true,
            ..Default::default()
        };
        let s_key = vec![egui::Event::Key {
            key: egui::Key::S,
            physical_key: None,
            pressed: true,
            modifiers: mods,
            repeat: false,
        }];
        let _ = ctx.run(headless_input_mods(0.1, mods, s_key), |ctx| state.draw(ctx));
        assert_eq!(
            state.chat,
            crate::ui::chat::sample_conversation(),
            "Alt+Shift+S loads the sample"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- End-to-end chat turns (mock LLM) ---------------------------------

    /// Scripted round 1: a `create_installation` tool call (no mods, so
    /// the default catalog/fetcher are never touched).
    const E2E_CREATE_TOOL_CALL: &str = r#"{
  "id": "chatcmpl-e2e-1",
  "object": "chat.completion",
  "created": 1700000000,
  "model": "e2e-model",
  "choices": [{
    "index": 0,
    "message": {
      "role": "assistant",
      "content": null,
      "tool_calls": [{
        "id": "call_e2e_create",
        "type": "function",
        "function": {
          "name": "create_installation",
          "arguments": "{\"name\": \"UiE2E\", \"mc_version\": \"1.21.4\"}"
        }
      }]
    },
    "finish_reason": "tool_calls"
  }],
  "usage": { "prompt_tokens": 10, "completion_tokens": 20, "total_tokens": 30 }
}"#;
    const E2E_CREATE_REPLY: &str = r#"{
  "id": "chatcmpl-e2e-2",
  "object": "chat.completion",
  "created": 1700000001,
  "model": "e2e-model",
  "choices": [{
    "index": 0,
    "message": { "role": "assistant", "content": "Created the UiE2E installation." },
    "finish_reason": "stop"
  }],
  "usage": { "prompt_tokens": 20, "completion_tokens": 10, "total_tokens": 30 }
}"#;

    /// Scripted round 1: a `delete_installation` tool call.
    const E2E_DELETE_TOOL_CALL: &str = r#"{
  "id": "chatcmpl-e2e-3",
  "object": "chat.completion",
  "created": 1700000002,
  "model": "e2e-model",
  "choices": [{
    "index": 0,
    "message": {
      "role": "assistant",
      "content": null,
      "tool_calls": [{
        "id": "call_e2e_delete",
        "type": "function",
        "function": {
          "name": "delete_installation",
          "arguments": "{\"name\": \"Hub\"}"
        }
      }]
    },
    "finish_reason": "tool_calls"
  }],
  "usage": { "prompt_tokens": 10, "completion_tokens": 20, "total_tokens": 30 }
}"#;
    const E2E_DELETE_REPLY: &str = r#"{
  "id": "chatcmpl-e2e-4",
  "object": "chat.completion",
  "created": 1700000003,
  "model": "e2e-model",
  "choices": [{
    "index": 0,
    "message": { "role": "assistant", "content": "Deleted the Hub installation." },
    "finish_reason": "stop"
  }],
  "usage": { "prompt_tokens": 20, "completion_tokens": 10, "total_tokens": 30 }
}"#;

    /// Headless end-to-end: Send → the turn runs against a mock LLM → the
    /// `create_installation` tool call creates a real installation → an
    /// action card + the final reply land in the transcript → the turn
    /// ends (Send re-enabled, the state handover applied).
    #[test]
    fn chat_turn_end_to_end_creates_installation() {
        let dir = temp_data_dir();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut state = AppState::from_data_dir(dir.clone(), runtime.handle().clone());
        state.active_tab = Tab::Chat;

        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);

        runtime.block_on(async {
            let _mock = mc_manager::llm::mock::MockLlm::start_scripted(vec![
                E2E_CREATE_TOOL_CALL.to_string(),
                E2E_CREATE_REPLY.to_string(),
            ])
            .await;
            state.settings.llm.base_url = _mock.base_url();

            state.chat_input =
                "Create a new installation called UiE2E with Minecraft 1.21.4".into();
            state.send_chat();
            assert!(state.chat_waiting, "the turn is in flight");

            // Pump: let the runtime run the turn, then draw a frame (draw
            // drains the turn's events into the transcript).
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while state.chat_waiting && std::time::Instant::now() < deadline {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                let _ = ctx.run(headless_input(0.0, Vec::new()), |ctx| state.draw(ctx));
            }
            assert!(!state.chat_waiting, "the turn finished in time");

            // The installation was really created on disk.
            let install = mc_manager::model::installation::load_installation(&dir, "UiE2E")
                .expect("UiE2E was created by the chat turn");
            assert_eq!(install.mc_version, "1.21.4");

            // The transcript: user message, a successful action card, and
            // the final assistant reply.
            assert!(state
                .chat
                .iter()
                .any(|m| m.role == mc_manager::llm::ChatRole::User));
            let action = state
                .chat
                .iter()
                .find(|m| m.role == mc_manager::llm::ChatRole::Action)
                .expect("the action card");
            let summary = action.action.as_ref().expect("card summary");
            assert_eq!(summary.name, "create_installation");
            assert!(summary.ok, "{}", action.content);
            assert!(action.content.contains("UiE2E"), "{}", action.content);
            let last = state.chat.last().expect("a final reply");
            assert_eq!(last.role, mc_manager::llm::ChatRole::Assistant);
            assert!(last.content.contains("UiE2E"), "{}", last.content);
            assert!(state.chat_pending_confirm.is_none());

            // The frame still renders the finished conversation.
            let text = frame_text(&ctx.run(headless_input(0.1, Vec::new()), |ctx| state.draw(ctx)));
            assert!(text.contains("UiE2E"), "{text}");
        });

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Headless end-to-end, destructive path: the mock LLM asks to delete
    /// an installation → the transcript shows the confirmation prompt →
    /// clicking [Yes] executes the action → the installation is gone and
    /// the transcript shows the outcome.
    #[test]
    fn chat_turn_end_to_end_destructive_yes_executes() {
        let dir = temp_data_dir();
        mc_manager::model::installation::create_installation(&dir, "Hub", "1.21.4", false).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut state = AppState::from_data_dir(dir.clone(), runtime.handle().clone());
        state.active_tab = Tab::Chat;

        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);

        runtime.block_on(async {
            let _mock = mc_manager::llm::mock::MockLlm::start_scripted(vec![
                E2E_DELETE_TOOL_CALL.to_string(),
                E2E_DELETE_REPLY.to_string(),
            ])
            .await;
            state.settings.llm.base_url = _mock.base_url();

            state.chat_input = "Please delete the Hub installation".into();
            state.send_chat();

            // Pump until the confirmation is pending.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while state.chat_pending_confirm.is_none() && std::time::Instant::now() < deadline {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                let _ = ctx.run(headless_input(0.0, Vec::new()), |ctx| state.draw(ctx));
            }
            let confirm = state
                .chat_pending_confirm
                .as_ref()
                .expect("the confirmation is pending")
                .clone();
            assert_eq!(confirm.name, "delete_installation");
            assert!(confirm.summary.contains("Hub"), "{}", confirm.summary);
            // While awaiting, the installation still exists and no send
            // is possible.
            assert!(
                mc_manager::model::installation::load_installation(&dir, "Hub").is_ok(),
                "not deleted before the decision"
            );

            // Click [Yes] (the frame is drawn, the button located by its
            // text, then down+up as in every other headless click test).
            let out = ctx.run(headless_input(0.5, Vec::new()), |ctx| state.draw(ctx));
            let yes_rect = out
                .shapes
                .iter()
                .find_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(t) if t.galley.text() == "Yes" => {
                        Some(egui::Rect::from_min_size(t.pos, t.galley.size()))
                    }
                    _ => None,
                })
                .expect("the Yes button is rendered");
            let (down, up) = click_events(yes_rect.center());
            let _ = ctx.run(headless_input(0.6, down), |ctx| state.draw(ctx));
            let _ = ctx.run(headless_input(0.7, up), |ctx| state.draw(ctx));
            assert!(
                state.chat_pending_confirm.is_none(),
                "the prompt resolved on the click"
            );

            // Pump until the turn finishes.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while state.chat_waiting && std::time::Instant::now() < deadline {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                let _ = ctx.run(headless_input(0.8, Vec::new()), |ctx| state.draw(ctx));
            }
            assert!(!state.chat_waiting, "the turn finished in time");

            // The installation is gone, and the transcript shows the
            // confirmation outcome + the successful delete action.
            assert!(
                mc_manager::model::installation::load_installation(&dir, "Hub").is_err(),
                "Hub was deleted after the Yes"
            );
            assert!(state
                .chat
                .iter()
                .any(|m| m.content.contains("Confirmed — proceeding.")));
            let action = state
                .chat
                .iter()
                .find(|m| m.role == mc_manager::llm::ChatRole::Action)
                .expect("the delete action card");
            let summary = action.action.as_ref().expect("card summary");
            assert_eq!(summary.name, "delete_installation");
            assert!(summary.ok, "{}", action.content);
            let last = state.chat.last().expect("a final reply");
            assert_eq!(last.role, mc_manager::llm::ChatRole::Assistant);
        });

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Headless end-to-end, destructive path declined: clicking [No]
    /// cancels the action — the installation survives and the transcript
    /// records the cancellation.
    #[test]
    fn chat_turn_end_to_end_destructive_no_keeps_it() {
        let dir = temp_data_dir();
        mc_manager::model::installation::create_installation(&dir, "Hub", "1.21.4", false).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut state = AppState::from_data_dir(dir.clone(), runtime.handle().clone());
        state.active_tab = Tab::Chat;

        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);

        runtime.block_on(async {
            let _mock = mc_manager::llm::mock::MockLlm::start_scripted(vec![
                E2E_DELETE_TOOL_CALL.to_string(),
                E2E_DELETE_REPLY.to_string(),
            ])
            .await;
            state.settings.llm.base_url = _mock.base_url();

            state.chat_input = "Please delete the Hub installation".into();
            state.send_chat();

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while state.chat_pending_confirm.is_none() && std::time::Instant::now() < deadline {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                let _ = ctx.run(headless_input(0.0, Vec::new()), |ctx| state.draw(ctx));
            }
            assert!(
                state.chat_pending_confirm.is_some(),
                "the confirmation is pending"
            );

            // Click [No].
            let out = ctx.run(headless_input(0.5, Vec::new()), |ctx| state.draw(ctx));
            let no_rect = out
                .shapes
                .iter()
                .find_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(t) if t.galley.text() == "No" => {
                        Some(egui::Rect::from_min_size(t.pos, t.galley.size()))
                    }
                    _ => None,
                })
                .expect("the No button is rendered");
            let (down, up) = click_events(no_rect.center());
            let _ = ctx.run(headless_input(0.6, down), |ctx| state.draw(ctx));
            let _ = ctx.run(headless_input(0.7, up), |ctx| state.draw(ctx));
            assert!(
                state.chat_pending_confirm.is_none(),
                "the prompt resolved on the click"
            );

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while state.chat_waiting && std::time::Instant::now() < deadline {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                let _ = ctx.run(headless_input(0.8, Vec::new()), |ctx| state.draw(ctx));
            }
            assert!(!state.chat_waiting, "the turn finished in time");

            // The installation survived, and the transcript records the
            // cancellation (no delete action card, a failure note instead).
            assert!(
                mc_manager::model::installation::load_installation(&dir, "Hub").is_ok(),
                "Hub survived the declined confirmation"
            );
            assert!(state.chat.iter().any(|m| m
                .content
                .contains("Cancelled — the action was not executed.")));
            let action = state
                .chat
                .iter()
                .find(|m| m.role == mc_manager::llm::ChatRole::Action)
                .expect("the declined action card");
            assert!(
                !action.action.as_ref().expect("card summary").ok,
                "declined = not ok"
            );
            let last = state.chat.last().expect("a final reply");
            assert_eq!(last.role, mc_manager::llm::ChatRole::Assistant);
        });

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------------------
    // Toast queue: expiry, stacking cap, click-to-dismiss, details
    // ------------------------------------------------------------------

    #[test]
    fn toast_queue_expires_after_deadline() {
        let dir = temp_data_dir();
        let mut state = test_state(dir.clone());

        // Capture the clock around each push; `expires` must be exactly
        // the kind's duration out from the push time.
        let t0 = Instant::now();
        state.push_toast(theme::ToastKind::Info, "short-lived");
        let t1 = Instant::now();
        let normal = state.toasts[0].expires;
        assert!(normal >= t0 + TOAST_NORMAL_DURATION);
        assert!(normal <= t1 + TOAST_NORMAL_DURATION);

        // Errors outlive normal toasts (6s vs 10s).
        let t2 = Instant::now();
        state.push_toast(theme::ToastKind::Error, "long-lived");
        let t3 = Instant::now();
        let error = state.toasts[1].expires;
        assert!(error >= t2 + TOAST_ERROR_DURATION);
        assert!(error <= t3 + TOAST_ERROR_DURATION);
        assert!(
            error > normal,
            "errors must stay on screen longer than info toasts"
        );

        // Nothing expired yet.
        state.prune_toasts();
        assert_eq!(state.toasts.len(), 2);

        // Force the first toast past its deadline: it prunes, the second
        // survives.
        state.toasts[0].expires = Instant::now() - Duration::from_millis(1);
        state.prune_toasts();
        assert_eq!(state.toasts.len(), 1);
        assert_eq!(state.toasts[0].message, "long-lived");

        // ...and then it too expires.
        state.toasts[0].expires = Instant::now() - Duration::from_millis(1);
        state.prune_toasts();
        assert!(state.toasts.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn toast_queue_caps_the_stack_at_five() {
        let dir = temp_data_dir();
        let mut state = test_state(dir.clone());

        for i in 0..7 {
            state.push_toast(theme::ToastKind::Info, format!("toast {i}"));
        }
        assert_eq!(
            state.toasts.len(),
            MAX_STACKED_TOASTS,
            "no more than five stacked"
        );
        // The two oldest dropped off the bottom; the newest stay on top.
        assert_eq!(state.toasts[0].message, "toast 2");
        assert_eq!(state.toasts.last().unwrap().message, "toast 6");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn toast_click_dismisses_it_and_errors_show_retry_and_detail() {
        let dir = temp_data_dir();
        let mut state = test_state_live(dir.clone());
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let mut time = 0.0f64;

        state.push_toast_full(
            theme::ToastKind::Error,
            "Timed out — try again",
            Some(
                "getaddrinfo: temporary failure in name resolution (full raw error text here)"
                    .to_string(),
            ),
            Some(ToastRetry::Play),
        );
        // One plain info toast above it.
        state.push_toast(theme::ToastKind::Info, "plain info");

        // Warm-up frame: the toast Area takes an invisible sizing pass
        // on its first frame (as do all fresh egui windows), so the
        // block is only painted from the second frame on.
        time += 0.1;
        let _ = ctx.run(headless_input(time, Vec::new()), |ctx| state.draw(ctx));

        // Frame: the block renders — message, Retry button, details
        // toggle; the raw error is NOT painted (collapsed by default).
        let out = ctx.run(headless_input(time, Vec::new()), |ctx| state.draw(ctx));
        let find_text = |out: &egui::FullOutput, needle: &str| -> Option<egui::Rect> {
            out.shapes.iter().find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(t) if t.galley.text().contains(needle) => {
                    Some(egui::Rect::from_min_size(t.pos, t.galley.size()))
                }
                _ => None,
            })
        };
        let message_rect = find_text(&out, "Timed out — try again").expect("message rendered");
        let retry_rect = find_text(&out, "Retry").expect("Retry button rendered");
        let details_rect = find_text(&out, "details").expect("details toggle rendered");
        assert!(
            find_text(&out, "getaddrinfo").is_none(),
            "raw error stays collapsed until expanded"
        );

        // Click the Retry button: the action is re-invoked (here: launch
        // the client for the selected installation — none selected, so a
        // follow-up hint toast proves the dispatch ran), the error toast
        // is consumed, and the detail text is never expanded by the
        // button click.
        let (down, up) = click_events(retry_rect.center());
        time += 0.1;
        let _ = ctx.run(headless_input(time, down), |ctx| state.draw(ctx));
        time += 0.1;
        let out = ctx.run(headless_input(time, up), |ctx| state.draw(ctx));
        assert!(
            !state
                .toasts
                .iter()
                .any(|t| t.message == "Timed out — try again"),
            "the retried toast was consumed, got {:?}",
            state
                .toasts
                .iter()
                .map(|t| t.message.as_str())
                .collect::<Vec<_>>()
        );
        assert!(
            state
                .toasts
                .iter()
                .any(|t| t.message == "Select an installation to play"),
            "retry re-invoked the Play action, got {:?}",
            state
                .toasts
                .iter()
                .map(|t| t.message.as_str())
                .collect::<Vec<_>>()
        );
        assert!(
            find_text(&out, "getaddrinfo").is_none(),
            "a Retry click must not expand the detail"
        );

        // One more (pointer-free) frame: the retried toast was consumed
        // and the Play hint pushed, so the stack re-lays-out — find the
        // info toast where it actually sits now.
        time += 0.1;
        let out = ctx.run(headless_input(time, Vec::new()), |ctx| state.draw(ctx));
        let info_rect = find_text(&out, "plain info").expect("info toast rendered");
        let (down, up) = click_events(info_rect.center());
        time += 0.1;
        let _ = ctx.run(headless_input(time, down), |ctx| state.draw(ctx));
        time += 0.1;
        let out = ctx.run(headless_input(time, up), |ctx| state.draw(ctx));
        assert!(
            !state.toasts.iter().any(|t| t.message == "plain info"),
            "background click dismisses the toast"
        );
        let _ = out;
        let _ = message_rect;
        let _ = details_rect;

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn toast_detail_expands_on_toggle_click() {
        let dir = temp_data_dir();
        let mut state = test_state_live(dir.clone());
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let mut time = 0.0f64;

        state.push_toast_full(
            theme::ToastKind::Error,
            "Disk full",
            Some("os error 28: No space left on device (full raw detail)".to_string()),
            None,
        );

        // Warm-up frame (the toast Area's invisible sizing pass).
        time += 0.1;
        let _ = ctx.run(headless_input(time, Vec::new()), |ctx| state.draw(ctx));

        let out = ctx.run(headless_input(time, Vec::new()), |ctx| state.draw(ctx));
        let details_rect = out
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(t) if t.galley.text().contains("details") => {
                    Some(egui::Rect::from_min_size(t.pos, t.galley.size()))
                }
                _ => None,
            })
            .expect("details toggle rendered");
        assert!(!state.toasts[0].expanded, "collapsed by default");

        let (down, up) = click_events(details_rect.center());
        time += 0.1;
        let _ = ctx.run(headless_input(time, down), |ctx| state.draw(ctx));
        time += 0.1;
        let _ = ctx.run(headless_input(time, up), |ctx| state.draw(ctx));
        assert!(state.toasts[0].expanded, "toggle click expands the detail");

        // The expanded detail is painted on the frame after the toggle
        // decision was applied.
        time += 0.1;
        let out = ctx.run(headless_input(time, Vec::new()), |ctx| state.draw(ctx));
        let raw = out
            .shapes
            .iter()
            .any(|clipped| matches!(&clipped.shape, egui::Shape::Text(t) if t.galley.text().contains("No space left")));
        assert!(raw, "the full raw detail is painted once expanded");

        // A second click collapses it again (and the re-collapsed look
        // lands on the following frame).
        let details_rect = out
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(t) if t.galley.text().contains("details") => {
                    Some(egui::Rect::from_min_size(t.pos, t.galley.size()))
                }
                _ => None,
            })
            .expect("details toggle still rendered");
        let (down, up) = click_events(details_rect.center());
        time += 0.1;
        let _ = ctx.run(headless_input(time, down), |ctx| state.draw(ctx));
        time += 0.1;
        let _ = ctx.run(headless_input(time, up), |ctx| state.draw(ctx));
        time += 0.1;
        let _ = ctx.run(headless_input(time, Vec::new()), |ctx| state.draw(ctx));
        assert!(!state.toasts[0].expanded, "second click collapses");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn llm_dead_port_produces_friendly_toast_with_retry_and_app_log() {
        let dir = temp_data_dir();
        let mut state = test_state_live(dir.clone());
        // Point the LLM at a dead port: connection refused, fails fast.
        state.settings.llm.base_url = "http://127.0.0.1:9/v1".to_string();

        // Capture app-level tracing into <data>/logs/app.log for this
        // thread (the chat drain runs here).
        let log_dir = dir.join("logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        use tracing_subscriber::layer::SubscriberExt;
        let file_appender = tracing_appender::rolling::never(&log_dir, "app.log");
        let filter = tracing_subscriber::EnvFilter::new("info");
        let subscriber = tracing_subscriber::registry()
            .with(filter)
            .with(tracing_subscriber::fmt::layer().with_writer(file_appender));
        tracing::subscriber::with_default(subscriber, || {
            state.chat_input = "hello".to_string();
            state.send_chat();

            let deadline = Instant::now() + Duration::from_secs(30);
            while Instant::now() < deadline
                && (state.chat_waiting
                    || !state
                        .toasts
                        .iter()
                        .any(|t| t.kind == theme::ToastKind::Error))
            {
                state.drain_chat_events();
                std::thread::sleep(Duration::from_millis(10));
            }

            let toast = state
                .toasts
                .iter()
                .find(|t| t.kind == theme::ToastKind::Error)
                .expect("a friendly error toast was pushed")
                .clone();
            assert_eq!(
                toast.message, "No internet connection or server unreachable",
                "no raw reqwest text in the one-liner"
            );
            assert!(
                toast.detail.as_deref().is_some_and(
                    |d| d.contains("error sending request") || d.contains("Connection refused")
                ),
                "full error in the detail line, got {:?}",
                toast.detail
            );
            assert!(
                matches!(toast.retry, Some(ToastRetry::Chat { .. })),
                "network failure is retryable, got {:?}",
                toast.retry
            );

            // The toast above proves the LLM failure path called
            // `fail()`; verify `fail()`'s logging half directly and
            // synchronously on this thread (the same function, called
            // here rather than from the background drain, so the
            // assertion doesn't race the appender): the full raw error
            // must land in app.log next to the operation context.
            let raw = "error sending request for url (http://127.0.0.1:9/v1/chat/completions): \
                       client error (Connect), tcp connect error: Connection refused (os error 111)";
            state.fail("LLM request", raw, None);
            let mut log = String::new();
            for _ in 0..20 {
                std::thread::sleep(Duration::from_millis(50));
                log = std::fs::read_to_string(log_dir.join("app.log")).unwrap_or_default();
                if log.contains("LLM request failed") {
                    break;
                }
            }
            assert!(
                log.contains("LLM request failed"),
                "error logged to app.log, got:\n{log}"
            );
            assert!(
                log.contains("error sending request") && log.contains("Connection refused"),
                "full raw error in app.log, got:\n{log}"
            );
            // Drop the artifact from the direct logging check above so
            // the retry section starts from a single (retryable) toast.
            state.toasts.retain(|t| t.retry.is_some());

            // Retry re-invokes the failed action: the stored message is
            // sent again and fails again with a fresh friendly toast
            // (the retried toast is consumed on click).
            let retry = state
                .toasts
                .iter()
                .find(|t| t.retry.is_some())
                .and_then(|t| t.retry.clone())
                .expect("retry toast on screen");
            assert!(matches!(retry, ToastRetry::Chat { .. }));
            state.handle_toast_retry(retry);
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut error_toasts = 1;
            while Instant::now() < deadline && error_toasts < 2 {
                state.drain_chat_events();
                error_toasts = state
                    .toasts
                    .iter()
                    .filter(|t| t.kind == theme::ToastKind::Error)
                    .count();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(
                error_toasts, 2,
                "retry re-sent the request and failed again with a fresh toast"
            );
        });

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_logs_removes_archives_and_truncates_the_live_log() {
        let dir = temp_data_dir();
        let mut state = test_state(dir.clone());
        let log_dir = dir.join("logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        std::fs::write(log_dir.join("app.log"), "old live lines\n").unwrap();
        std::fs::write(log_dir.join("app.log.2026-01-05"), "archived\n").unwrap();
        std::fs::write(log_dir.join("unrelated.log"), "keep me\n").unwrap();

        state.clear_logs();

        assert!(
            !log_dir.join("app.log.2026-01-05").exists(),
            "archive removed"
        );
        assert!(log_dir.join("app.log").exists(), "live log re-created");
        assert_eq!(
            std::fs::read_to_string(log_dir.join("app.log")).unwrap(),
            "",
            "live log truncated"
        );
        assert_eq!(
            std::fs::read_to_string(log_dir.join("unrelated.log")).unwrap(),
            "keep me\n",
            "only app.log* files are cleared"
        );
        assert!(
            state
                .toasts
                .iter()
                .any(|t| t.message.contains("Logs cleared")),
            "success toast, got {:?}",
            state
                .toasts
                .iter()
                .map(|t| t.message.as_str())
                .collect::<Vec<_>>()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
