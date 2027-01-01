//! Dedicated server process manager: start, console, stop.
//!
//! [`ServerManager`] runs **at most one** dedicated server process at a
//! time — starting a second one returns [`ServerProcessError::AlreadyRunning`],
//! naming the installation that is running.
//!
//! **Start** ([`ServerManager::start`]):
//! 1. Requires `server.enabled` on the installation.
//! 2. Auto-provisions the server files when missing
//!    ([`server_files::provision_server`], idempotent — no network when the
//!    jar is already in place).
//! 3. Writes `eula.txt` with `eula=true` when absent (sane default, see
//!    [`ensure_eula`]).
//! 4. Merges the installation's server options over the existing
//!    `server.properties` (pure merge: [`merge_server_properties`]).
//! 5. Resolves a Java runtime and spawns `java -Xmx2G -jar server.jar nogui`
//!    in the installation's `server/` directory with stdin + stdout piped.
//!
//! **Console**: every stdout/stderr line is tagged with its Mojang log level
//! (`[12:34:56] [Server thread/INFO]: ...`), timestamped, sent as
//! [`ServerEvent::Line`] over a [`tokio::sync::broadcast`] channel, and
//! appended to `data/logs/{name}-server.log`.
//!
//! **Stop** ([`ServerManager::stop`]): sends `stop\r` to the server's
//! stdin, waits up to [`DEFAULT_STOP_TIMEOUT`] for a clean shutdown, then
//! kills the process. The shutdown runs in the background — watch
//! [`ServerEvent::StateChange`] / [`ServerEvent::Exited`] or poll
//! [`ServerManager::status`].
//!
//! **State machine**: `Stopped → Starting → Running → Stopping → Stopped`,
//! driven by the pure function [`apply_transition`] (unit-tested).
//! `Running` is reached when the server prints its `Done (...)!` boot line.
//!
//! **Testability**: the spawned command comes from an injectable
//! [`CommandBuilder`] (see [`ServerManager::with_command_builder`]), so unit
//! tests fake the server with `sh -c` stubs.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::broadcast;

use super::java::{self, JavaError, JavaManager};
use super::loader;
use super::mojang::{MojangClient, MojangError};
use super::restore_point;
use super::server_files::{self, ServerFilesError};
use crate::model::installation::{self, Installation};

/// How long the stop sequence waits for a clean shutdown before killing.
pub const DEFAULT_STOP_TIMEOUT: Duration = Duration::from_secs(30);
/// Broadcast channel capacity for console events. A slow consumer simply
/// misses lines — the log file is the source of truth.
pub const EVENT_CHANNEL_CAPACITY: usize = 1024;
/// The file the vanilla dedicated server requires before it will boot.
pub const EULA_FILE: &str = "eula.txt";

// ---------------------------------------------------------------------------
// State machine
// ---------------------------------------------------------------------------

/// The lifecycle state of the server process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerState {
    /// No server process (or it has exited).
    Stopped,
    /// The process is spawned; the server has not printed its `Done` boot
    /// line yet.
    Starting,
    /// The server finished booting (the `Done (...)!` line was seen).
    Running,
    /// A stop was requested; the server is shutting down (or about to be
    /// killed).
    Stopping,
}

impl ServerState {
    /// Human-readable label for the UI.
    pub fn label(self) -> &'static str {
        match self {
            ServerState::Stopped => "Stopped",
            ServerState::Starting => "Starting…",
            ServerState::Running => "Running",
            ServerState::Stopping => "Stopping…",
        }
    }

    /// True while a process is (or is about to be) active.
    pub fn is_active(self) -> bool {
        matches!(
            self,
            ServerState::Starting | ServerState::Running | ServerState::Stopping
        )
    }
}

/// The events that drive the server state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerTransition {
    /// The process was spawned.
    Spawned,
    /// The server printed its `Done (...)!` boot line.
    Ready,
    /// `stop()` was called.
    StopRequested,
    /// The process exited.
    Exited,
}

/// The server state machine.
///
/// Returns `None` when the transition is not allowed (the current state is
/// kept; callers decide whether to log that). The allowed transitions:
///
/// ```text
///             Spawned              Ready
///    Stopped ────────► Starting ────────► Running
///      ▲                 │  ▲             │  ▲
///      │                 │  └StopRequested─┘  │
///      │                 │        │           │
///      └────Exited────────┴────────┴───────────┘
/// ```
pub fn apply_transition(current: ServerState, transition: ServerTransition) -> Option<ServerState> {
    match (current, transition) {
        (ServerState::Stopped, ServerTransition::Spawned) => Some(ServerState::Starting),
        (ServerState::Starting, ServerTransition::Ready) => Some(ServerState::Running),
        (ServerState::Starting | ServerState::Running, ServerTransition::StopRequested) => {
            Some(ServerState::Stopping)
        }
        (
            ServerState::Starting | ServerState::Running | ServerState::Stopping,
            ServerTransition::Exited,
        ) => Some(ServerState::Stopped),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Console log parsing
// ---------------------------------------------------------------------------

/// The log level parsed from a server output line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    /// `DEBUG` (or `TRACE`) level.
    Debug,
    /// `INFO` level — also the default for lines without a recognizable
    /// Mojang prefix (stack-trace continuations, plain noise).
    Info,
    /// `WARN` level.
    Warn,
    /// `ERROR` level.
    Error,
    /// `FATAL` level.
    Fatal,
}

impl LogLevel {
    /// The Mojang spelling, as printed in the server console.
    pub fn label(self) -> &'static str {
        match self {
            LogLevel::Debug => "DEBUG",
            LogLevel::Info => "INFO",
            LogLevel::Warn => "WARN",
            LogLevel::Error => "ERROR",
            LogLevel::Fatal => "FATAL",
        }
    }
}

/// Mojang console prefix, modern (`[12:34:56] [Server thread/INFO]: ...`)
/// and legacy (`12:34:56 [Server thread/INFO]: ...`); the level is the
/// `/LEVEL` part of the thread bracket.
static LOG_LEVEL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:\[[^\]]*\]|\d{1,2}:\d{2}:\d{2}(?:\.\d+)?)?\s*\[[^\]/]+/(TRACE|DEBUG|INFO|WARN|ERROR|FATAL)\]",
    )
    .expect("log level regex is valid")
});

/// The `Done (X.XXXs)!` line the server prints when boot is complete.
static READY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"Done \(\d+(?:\.\d+)?s\)!").expect("ready regex is valid"));

/// Parse the Mojang log level from a console line.
///
/// Lines without a recognizable prefix default to [`LogLevel::Info`];
/// `TRACE` is reported as [`LogLevel::Debug`].
pub fn parse_log_level(line: &str) -> LogLevel {
    let Some(matched) = LOG_LEVEL_RE.captures(line).and_then(|c| c.get(1)) else {
        return LogLevel::Info;
    };
    match matched.as_str() {
        "TRACE" | "DEBUG" => LogLevel::Debug,
        "INFO" => LogLevel::Info,
        "WARN" => LogLevel::Warn,
        "ERROR" => LogLevel::Error,
        "FATAL" => LogLevel::Fatal,
        _ => LogLevel::Info,
    }
}

/// True when the line is the server's boot-complete marker
/// (`Done (3.245s)! For help, type "help"`).
pub fn is_ready_line(line: &str) -> bool {
    READY_RE.is_match(line)
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

/// One console line with its capture time and parsed level.
#[derive(Debug, Clone)]
pub struct ServerLine {
    /// Unix seconds when the line was captured (for console timestamps).
    pub at: i64,
    /// The parsed Mojang log level.
    pub level: LogLevel,
    /// The line text (without the trailing newline).
    pub text: String,
}

/// Console events of a server, delivered over the
/// [`tokio::sync::broadcast`] channel returned by [`ServerManager::start`].
#[derive(Debug, Clone)]
pub enum ServerEvent {
    /// The process state changed (see [`ServerState`]).
    StateChange(ServerState),
    /// One stdout/stderr line from the server.
    Line(ServerLine),
    /// A manager notice (auto-provisioning, eula, properties merge, ...).
    Notice { text: String },
    /// The process exited (the state is already [`ServerState::Stopped`]).
    Exited { code: Option<i32> },
}

// ---------------------------------------------------------------------------
// Command building
// ---------------------------------------------------------------------------

/// A fully resolved server process command.
#[derive(Debug, Clone)]
pub struct ServerCommand {
    /// The executable to spawn (normally the `java` binary).
    pub program: PathBuf,
    /// Its arguments.
    pub args: Vec<String>,
    /// Working directory (normally the installation's `server/` dir).
    pub cwd: PathBuf,
}

/// Builds the process command for an installation.
///
/// `java` is the resolved Java executable; a test fake may ignore it
/// entirely and return an `sh -c` stub.
pub type CommandBuilder =
    Box<dyn Fn(PathBuf, &Installation) -> Result<ServerCommand, ServerProcessError> + Send + Sync>;

/// The default server command: `java -Xmx2G -jar server.jar nogui` (with the
/// installation's memory), run in its `server/` directory.
pub fn default_command(data_dir: &Path, java: &Path, installation: &Installation) -> ServerCommand {
    ServerCommand {
        program: java.to_path_buf(),
        args: vec![
            installation.max_heap_arg(),
            "-jar".to_string(),
            server_files::SERVER_JAR.to_string(),
            "nogui".to_string(),
        ],
        cwd: server_files::installation_server_dir(data_dir, installation),
    }
}

/// [`CommandBuilder`] for the real server: [`default_command`], or the
/// loader's own start arguments for a modded installation.
pub fn default_command_builder(data_dir: PathBuf) -> CommandBuilder {
    Box::new(move |java, installation| {
        let mut command = default_command(&data_dir, &java, installation);
        if installation.active_loader().is_some() {
            command.args =
                loader::server_arguments(&command.cwd, installation).ok_or_else(|| {
                    ServerProcessError::Command("the modded server is not installed".to_string())
                })?;
        }
        Ok(command)
    })
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors produced while managing a dedicated server process.
#[derive(Debug, Error)]
pub enum ServerProcessError {
    /// Another installation's server is already running (only one at a
    /// time).
    #[error("a server is already running for installation '{running}' — only one server can run at a time")]
    AlreadyRunning { running: String },
    /// The installation's worlds are being copied.
    #[error("'{name}' is being changed; try again when that is finished")]
    Busy { name: String },
    /// The installation has no dedicated server.
    #[error("the dedicated server is not enabled for installation '{name}'")]
    NotEnabled { name: String },
    /// The server files could not be provisioned.
    #[error("failed to provision server files for '{name}': {source}")]
    Provision {
        name: String,
        #[source]
        source: ServerFilesError,
    },
    /// Provisioning claimed success but no jar is available to run.
    #[error("no server jar available for '{name}' after provisioning")]
    NotProvisioned { name: String },
    /// The Minecraft version could not be loaded (no version JSON).
    #[error("Minecraft version {version} is not available: {source}")]
    Version {
        version: String,
        #[source]
        source: MojangError,
    },
    /// No suitable Java runtime could be found.
    #[error("java: {0}")]
    Java(#[from] JavaError),
    /// The command builder produced no command.
    #[error("server command: {0}")]
    Command(String),
    /// I/O failure.
    #[error("I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// The process could not be spawned.
    #[error("failed to start the server process: {0}")]
    Spawn(String),
    /// No active server to stop.
    #[error("there is no running server to stop")]
    NoServerRunning,
}

// ---------------------------------------------------------------------------
// Log path
// ---------------------------------------------------------------------------

/// Log file for the server console: `data/logs/{name}-server.log`.
pub fn server_log_path(data_dir: &Path, installation_name: &str) -> PathBuf {
    data_dir
        .join("logs")
        .join(format!("{installation_name}-server.log"))
}

// ---------------------------------------------------------------------------
// eula.txt
// ---------------------------------------------------------------------------

/// Write `eula.txt` with `eula=true` into `server_dir` **when absent**.
///
/// The vanilla dedicated server refuses to boot until `eula.txt` contains
/// `eula=true` (acceptance of Mojang's EULA). Creating a dedicated-server
/// installation is itself an explicit user act, so mc-manager's sane
/// default is to accept on first start instead of failing the boot with an
/// EULA error the user would have to decipher. An existing file — for
/// example one where the user deliberately wrote `eula=false` — is never
/// touched.
///
/// Returns `true` when a file was written, `false` when one already
/// existed. The write is atomic (temp file + rename).
pub fn ensure_eula(server_dir: &Path) -> std::io::Result<bool> {
    let path = server_dir.join(EULA_FILE);
    if path.exists() {
        return Ok(false);
    }
    std::fs::create_dir_all(server_dir)?;
    let tmp = server_dir.join(format!("{EULA_FILE}.tmp.{}", std::process::id()));
    std::fs::write(&tmp, "eula=true\n")?;
    if let Err(err) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(true)
}

// ---------------------------------------------------------------------------
// server.properties merging
// ---------------------------------------------------------------------------

/// Merge `overrides` into the text of an existing `server.properties`
/// file.
///
/// Pure function. Merge rules:
///
/// - Existing lines are kept in their original order: comments, blank
///   lines, and every key not in `overrides` are preserved verbatim.
/// - A line that sets a key present in `overrides` (matched
///   case-insensitively on the trimmed key of `key=value` lines — the form
///   the server writes) is rewritten in place as `key=value`. If a key
///   occurs multiple times, every occurrence is overridden.
/// - Keys in `overrides` that are not present in the file are appended at
///   the end, in sorted (deterministic) key order.
/// - The result ends with a single trailing newline (or is empty when
///   there is nothing to write).
pub fn merge_server_properties(existing: &str, overrides: &BTreeMap<String, String>) -> String {
    // Lower-cased key -> (original key, override value); properties keys
    // are case-insensitive, and overridden keys are rewritten with the
    // override's spelling (deterministic output).
    let values: BTreeMap<String, (&str, &str)> = overrides
        .iter()
        .map(|(key, value)| (key.to_ascii_lowercase(), (key.as_str(), value.as_str())))
        .collect();

    let mut pending: BTreeSet<String> = values.keys().cloned().collect();
    let mut out: Vec<String> = Vec::new();
    for line in existing.lines() {
        let mut overridden = false;
        if let Some((key_part, _)) = line.split_once('=') {
            let key = key_part.trim();
            let lower = key.to_ascii_lowercase();
            if let Some((key, value)) = values.get(&lower) {
                pending.remove(&lower);
                out.push(format!("{key}={value}"));
                overridden = true;
            }
        }
        if !overridden {
            out.push(line.to_string());
        }
    }
    for (key, value) in overrides {
        if pending.remove(&key.to_ascii_lowercase()) {
            out.push(format!("{}={value}", key.trim()));
        }
    }
    let mut text = out.join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    text
}

/// Merge the installation's server options into its
/// `server/server.properties` file on disk.
///
/// Read-modify-write with the pure semantics of
/// [`merge_server_properties`]; the write is atomic (temp file + rename).
/// Returns `true` when the file changed.
pub fn apply_server_properties(
    server_dir: &Path,
    installation: &Installation,
) -> std::io::Result<bool> {
    let path = server_dir.join(server_files::SERVER_PROPERTIES);
    let existing = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err),
    };
    let merged = merge_server_properties(&existing, &installation.server.properties);
    if merged == existing {
        return Ok(false);
    }
    std::fs::create_dir_all(server_dir)?;
    let tmp = server_dir.join(format!(
        "{}.tmp.{}",
        server_files::SERVER_PROPERTIES,
        std::process::id()
    ));
    std::fs::write(&tmp, merged)?;
    if let Err(err) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(true)
}

// ---------------------------------------------------------------------------
// ServerManager
// ---------------------------------------------------------------------------

/// One live (or recently live) server session.
struct ActiveServer {
    installation_name: String,
    state: Arc<Mutex<ServerState>>,
    stop_tx: tokio::sync::mpsc::UnboundedSender<()>,
}

/// Runs at most one dedicated server process.
///
/// Create one per application ([`ServerManager::new`]) and keep it in the
/// app state. Starting again after the process has exited works — a stale
/// slot from a finished process is cleared automatically. The process keeps
/// running as long as the tokio runtime lives, even if the manager or the
/// event receiver is dropped (the log file keeps growing in that case).
pub struct ServerManager {
    data_dir: PathBuf,
    command_builder: CommandBuilder,
    stop_timeout: Duration,
    current: Option<ActiveServer>,
}

impl ServerManager {
    /// A manager rooted at `data_dir` that spawns the real
    /// `java -Xmx2G -jar server.jar nogui` command.
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        let data_dir = data_dir.into();
        Self {
            command_builder: default_command_builder(data_dir.clone()),
            stop_timeout: DEFAULT_STOP_TIMEOUT,
            data_dir,
            current: None,
        }
    }

    /// Replace the command builder (tests fake the process with `sh -c`).
    pub fn with_command_builder(mut self, builder: CommandBuilder) -> Self {
        self.command_builder = builder;
        self
    }

    /// How long the stop sequence waits for a clean shutdown before killing
    /// (default [`DEFAULT_STOP_TIMEOUT`]).
    pub fn with_stop_timeout(mut self, timeout: Duration) -> Self {
        self.stop_timeout = timeout;
        self
    }

    /// The data directory this manager operates on.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// The current server state (`Stopped` when no server is known).
    pub fn status(&self) -> ServerState {
        self.current
            .as_ref()
            .map(|session| *session.state.lock().unwrap_or_else(|e| e.into_inner()))
            .unwrap_or(ServerState::Stopped)
    }

    /// The installation whose server is currently active, if any.
    pub fn running_installation(&self) -> Option<&str> {
        self.current.as_ref().and_then(|session| {
            let state = *session.state.lock().unwrap_or_else(|e| e.into_inner());
            state
                .is_active()
                .then_some(session.installation_name.as_str())
        })
    }

    /// Start the dedicated server of `installation`.
    ///
    /// Fails with [`ServerProcessError::AlreadyRunning`] (naming the
    /// running installation) when another server is active, and with
    /// [`ServerProcessError::NotEnabled`] when the installation has no
    /// dedicated server. Otherwise the server files are auto-provisioned
    /// when missing, `eula.txt` is ensured, the installation's server
    /// options are merged into `server.properties`, and
    /// `java -Xmx2G -jar server.jar nogui` is spawned in the
    /// installation's `server/` directory with stdin + stdout piped.
    ///
    /// Returns a receiver for the server's console events (state changes,
    /// timestamped output lines, notices, exit).
    pub async fn start(
        &mut self,
        installation: &Installation,
    ) -> Result<broadcast::Receiver<ServerEvent>, ServerProcessError> {
        // At most one server at a time.
        if let Some(session) = self.current.as_ref() {
            let state = *session.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.is_active() {
                return Err(ServerProcessError::AlreadyRunning {
                    running: session.installation_name.clone(),
                });
            }
            // A stale slot from an already-exited process: clear it.
            self.current = None;
        }

        if !installation.server.enabled {
            return Err(ServerProcessError::NotEnabled {
                name: installation.name.clone(),
            });
        }

        if restore_point::is_locked(&self.data_dir, &installation.name) {
            return Err(ServerProcessError::Busy {
                name: installation.name.clone(),
            });
        }

        let server_dir = server_files::installation_server_dir(&self.data_dir, installation);

        // 1. Auto-provision (idempotent; skips the network when the jar is
        //    already in place).
        let was_ready = matches!(
            server_files::server_status(&self.data_dir, installation),
            server_files::ServerStatus::Ready { .. }
        );
        let status = server_files::provision_server(&self.data_dir, installation)
            .await
            .map_err(|source| ServerProcessError::Provision {
                name: installation.name.clone(),
                source,
            })?;
        if !matches!(status, server_files::ServerStatus::Ready { .. }) {
            return Err(ServerProcessError::NotProvisioned {
                name: installation.name.clone(),
            });
        }

        let mut notices: Vec<String> = Vec::new();
        if !was_ready {
            notices.push(format!(
                "Auto-provisioned the dedicated server files for version {}",
                installation.mc_version
            ));
        }

        if installation.active_loader().is_some() {
            let missing =
                server_files::sync_server_mods(&self.data_dir, installation).map_err(|source| {
                    ServerProcessError::Io {
                        path: server_dir.join("mods"),
                        source,
                    }
                })?;
            if !missing.is_empty() {
                notices.push(format!(
                    "Not on the server, because their files are missing: {}",
                    missing.join(", ")
                ));
            }
        }

        // 2. The EULA (sane default; see ensure_eula).
        let eula_path = server_dir.join(EULA_FILE);
        if ensure_eula(&server_dir).map_err(|source| ServerProcessError::Io {
            path: eula_path,
            source,
        })? {
            notices.push(format!(
                "Created {EULA_FILE} with eula=true (Minecraft requires it to boot)"
            ));
        }

        // 3. Merge the installation's server options into server.properties.
        let properties_path = server_dir.join(server_files::SERVER_PROPERTIES);
        if apply_server_properties(&server_dir, installation).map_err(|source| {
            ServerProcessError::Io {
                path: properties_path,
                source,
            }
        })? {
            notices.push(
                "Merged the installation's server options into server.properties".to_string(),
            );
        }

        // 4. Java (required major from the version JSON).
        let manifest = MojangClient::new(&self.data_dir)
            .version(&installation.mc_version, false)
            .await
            .map_err(|source| ServerProcessError::Version {
                version: installation.mc_version.clone(),
                source,
            })?;
        let required = java::required_major_for(&manifest.java_version);
        let java_path = JavaManager::new(&self.data_dir).find_java(required).await?;

        // 5. The command to spawn (injectable).
        let command = (self.command_builder)(java_path.clone(), installation)?;

        // 6. Spawn with stdin + stdout piped, then detach the pump task.
        let (event_tx, event_rx) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let (stop_tx, stop_rx) = tokio::sync::mpsc::unbounded_channel();
        let log_path = server_log_path(&self.data_dir, &installation.name);

        let mut process = tokio::process::Command::new(&command.program);
        // No console window next to the server on Windows (output is piped
        // into the Server tab).
        #[cfg(windows)]
        process.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let child = process
            .args(&command.args)
            .current_dir(&command.cwd)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|err| {
                ServerProcessError::Spawn(format!("{}: {err}", command.program.display()))
            })?;

        let state = Arc::new(Mutex::new(ServerState::Stopped));
        {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            // Stopped -> Starting, applied synchronously so that
            // status()/stop() are correct even before the pump task
            // (spawned below) gets scheduled.
            if let Some(next) = apply_transition(*guard, ServerTransition::Spawned) {
                *guard = next;
            }
        }
        self.current = Some(ActiveServer {
            installation_name: installation.name.clone(),
            state: state.clone(),
            stop_tx,
        });

        tracing::info!(
            installation = %installation.name,
            program = %command.program.display(),
            cwd = %command.cwd.display(),
            "server process started"
        );

        tokio::task::spawn(pump_server(
            child,
            command,
            log_path,
            notices,
            state,
            event_tx,
            stop_rx,
            self.stop_timeout,
        ));

        Ok(event_rx)
    }

    /// Stop the running server.
    ///
    /// Sends `stop\r` to the server's stdin and lets it shut down on its
    /// own; if it has not exited within the stop timeout (default 30s) the
    /// process is killed. This returns immediately — the shutdown proceeds
    /// in the background; watch [`ServerEvent::StateChange`] /
    /// [`ServerEvent::Exited`] or poll [`ServerManager::status`]. Calling
    /// it while already stopping is a no-op.
    pub fn stop(&self) -> Result<(), ServerProcessError> {
        let Some(session) = self.current.as_ref() else {
            return Err(ServerProcessError::NoServerRunning);
        };
        let state = *session.state.lock().unwrap_or_else(|e| e.into_inner());
        match state {
            ServerState::Stopped => Err(ServerProcessError::NoServerRunning),
            ServerState::Stopping => Ok(()), // already shutting down
            ServerState::Starting | ServerState::Running => {
                let _ = session.stop_tx.send(());
                tracing::info!(
                    installation = %session.installation_name,
                    "server stop requested"
                );
                Ok(())
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The pump task
// ---------------------------------------------------------------------------

/// Apply a transition to the shared session state and broadcast the change.
fn transition(
    state: &Arc<Mutex<ServerState>>,
    event_tx: &broadcast::Sender<ServerEvent>,
    t: ServerTransition,
) {
    let next = {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        match apply_transition(*guard, t) {
            Some(next) => {
                *guard = next;
                next
            }
            None => {
                tracing::warn!(?t, current = ?*guard, "ignoring an invalid server state transition");
                return;
            }
        }
    };
    let _ = event_tx.send(ServerEvent::StateChange(next));
}

/// Read one line from an optional reader (pending forever when the stream
/// handle was never present — the call sites guard against that).
async fn read_opt<R>(reader: Option<&mut BufReader<R>>, buf: &mut String) -> std::io::Result<usize>
where
    R: tokio::io::AsyncRead + Unpin,
{
    match reader {
        Some(reader) => reader.read_line(buf).await,
        None => std::future::pending().await,
    }
}

/// Handle one read: append the line to the log, emit the console event.
/// Returns `(stream_stays_open, line_was_the_done_boot_marker)`.
fn handle_read(
    result: std::io::Result<usize>,
    buf: &mut String,
    log: &mut Option<std::fs::File>,
    event_tx: &broadcast::Sender<ServerEvent>,
) -> (bool, bool) {
    match result {
        Ok(0) => (false, false),
        Ok(_) => {
            let text = buf.trim_end_matches(['\n', '\r']).to_string();
            buf.clear();
            if let Some(file) = log.as_mut() {
                let _ = writeln!(file, "{text}");
                let _ = file.flush();
            }
            let _ = event_tx.send(ServerEvent::Line(ServerLine {
                at: installation::now_secs(),
                level: parse_log_level(&text),
                text: text.clone(),
            }));
            (true, is_ready_line(&text))
        }
        Err(read_err) => {
            tracing::warn!(
                ?read_err,
                "reading the server output failed; closing the stream"
            );
            (false, false)
        }
    }
}

/// Spawned per [`ServerManager::start`]: applies the state machine,
/// streams the console to the log file + event channel, and performs the
/// stop sequence (`stop\r` → timeout → kill) when requested.
#[allow(clippy::too_many_arguments)]
async fn pump_server(
    mut child: tokio::process::Child,
    command: ServerCommand,
    log_path: PathBuf,
    notices: Vec<String>,
    state: Arc<Mutex<ServerState>>,
    event_tx: broadcast::Sender<ServerEvent>,
    mut stop_rx: tokio::sync::mpsc::UnboundedReceiver<()>,
    stop_timeout: Duration,
) {
    // The state flips to Starting synchronously (in start(), right after
    // the spawn) so status()/stop() are consistent before this task runs;
    // announce it to the console here.
    let _ = event_tx.send(ServerEvent::StateChange(ServerState::Starting));
    for notice in notices {
        let _ = event_tx.send(ServerEvent::Notice { text: notice });
    }

    // The log file (append; a session header like the client launcher).
    // The data/logs/ dir may not exist yet.
    if let Some(parent) = log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut log: Option<std::fs::File> = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .ok();
    if let Some(file) = log.as_mut() {
        let now = installation::now_secs();
        let command_line = format!("{} {}", command.program.display(), command.args.join(" "));
        let _ = writeln!(file, "\n=== mc-manager server session (t={now}) ===");
        let _ = writeln!(file, "cwd: {}", command.cwd.display());
        let _ = writeln!(file, "{command_line}");
        let _ = file.flush();
    }

    let mut stdin = child.stdin.take();
    let mut out = child.stdout.take().map(BufReader::new);
    let mut err = child.stderr.take().map(BufReader::new);
    let mut out_open = out.is_some();
    let mut err_open = err.is_some();
    let mut out_buf = String::new();
    let mut err_buf = String::new();
    let mut stopping = false;
    let mut killed = false;
    let mut stop_deadline: Option<Instant> = None;

    loop {
        if !out_open && !err_open {
            break;
        }
        // The kill deadline once stopping (a far-future instant otherwise).
        let deadline = match (stopping, stop_deadline) {
            (true, Some(d)) => d,
            _ => Instant::now() + Duration::from_secs(24 * 60 * 60),
        };

        tokio::select! {
            biased;

            _ = stop_rx.recv(), if !stopping => {
                stopping = true;
                stop_deadline = Some(Instant::now() + stop_timeout);
                transition(&state, &event_tx, ServerTransition::StopRequested);
                if let Some(stdin) = stdin.as_mut() {
                    let _ = stdin.write_all(b"stop\r").await;
                    let _ = stdin.flush().await;
                }
            }

            _ = tokio::time::sleep_until(deadline.into()), if stopping && !killed => {
                killed = true;
                tracing::warn!("server did not stop within the timeout; killing the process");
                let _ = child.kill().await;
            }

            r = read_opt(out.as_mut(), &mut out_buf), if out_open => {
                let (open, ready) = handle_read(r, &mut out_buf, &mut log, &event_tx);
                out_open = open;
                if ready {
                    transition(&state, &event_tx, ServerTransition::Ready);
                }
            }

            r = read_opt(err.as_mut(), &mut err_buf), if err_open => {
                let (open, ready) = handle_read(r, &mut err_buf, &mut log, &event_tx);
                err_open = open;
                if ready {
                    transition(&state, &event_tx, ServerTransition::Ready);
                }
            }
        }
    }

    // Reap the process. While stopping, the kill deadline is enforced here
    // too (covers streams that EOFed before the deadline was reached).
    let wait_result = if stopping {
        let remaining = stop_deadline
            .map(|d| d.saturating_duration_since(Instant::now()))
            .unwrap_or(Duration::ZERO);
        match tokio::time::timeout(remaining, child.wait()).await {
            Ok(res) => res,
            Err(_) => {
                let _ = child.kill().await;
                child.wait().await
            }
        }
    } else {
        child.wait().await
    };
    let code = match wait_result {
        Ok(status) => status.code(),
        Err(wait_err) => {
            tracing::warn!(?wait_err, "waiting for the server process failed");
            None
        }
    };

    transition(&state, &event_tx, ServerTransition::Exited);
    let _ = event_tx.send(ServerEvent::Exited { code });
    tracing::info!(?code, "server process exited");
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::mojang;
    use crate::model::installation::{create_installation, load_installation, save_installation};
    use std::time::{SystemTime, UNIX_EPOCH};

    const VERSION: &str = "1.21.11";

    fn temp_dir(name: &str) -> PathBuf {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mc-manager-server-process-{name}-{n}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn cleanup(dir: &Path) {
        let _ = std::fs::remove_dir_all(dir);
    }

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    // -- state machine --------------------------------------------------------

    #[test]
    fn state_machine_allows_only_the_lifecycle_path() {
        // The valid transitions.
        assert_eq!(
            apply_transition(ServerState::Stopped, ServerTransition::Spawned),
            Some(ServerState::Starting)
        );
        assert_eq!(
            apply_transition(ServerState::Starting, ServerTransition::Ready),
            Some(ServerState::Running)
        );
        assert_eq!(
            apply_transition(ServerState::Starting, ServerTransition::StopRequested),
            Some(ServerState::Stopping)
        );
        assert_eq!(
            apply_transition(ServerState::Running, ServerTransition::StopRequested),
            Some(ServerState::Stopping)
        );
        assert_eq!(
            apply_transition(ServerState::Starting, ServerTransition::Exited),
            Some(ServerState::Stopped)
        );
        assert_eq!(
            apply_transition(ServerState::Running, ServerTransition::Exited),
            Some(ServerState::Stopped)
        );
        assert_eq!(
            apply_transition(ServerState::Stopping, ServerTransition::Exited),
            Some(ServerState::Stopped)
        );

        // And every one of the remaining 16 combinations is rejected.
        let valid = [
            (ServerState::Stopped, ServerTransition::Spawned),
            (ServerState::Starting, ServerTransition::Ready),
            (ServerState::Starting, ServerTransition::StopRequested),
            (ServerState::Running, ServerTransition::StopRequested),
            (ServerState::Starting, ServerTransition::Exited),
            (ServerState::Running, ServerTransition::Exited),
            (ServerState::Stopping, ServerTransition::Exited),
        ];
        for from in [
            ServerState::Stopped,
            ServerState::Starting,
            ServerState::Running,
            ServerState::Stopping,
        ] {
            for t in [
                ServerTransition::Spawned,
                ServerTransition::Ready,
                ServerTransition::StopRequested,
                ServerTransition::Exited,
            ] {
                let is_valid = valid.iter().any(|(f, v)| *f == from && *v == t);
                let result = apply_transition(from, t);
                assert_eq!(
                    result.is_some(),
                    is_valid,
                    "transition {from:?} + {t:?} -> {result:?}"
                );
            }
        }
    }

    // -- properties merge -----------------------------------------------------

    #[test]
    fn merge_keeps_existing_keys_and_overrides_in_place() {
        let existing = "# comment\nserver-port=25565\nlevel-name=world\nmax-players=10\nmotd=Hello\nuser-key=keep-me\n";
        let merged = merge_server_properties(
            existing,
            &map(&[
                ("server-port", "27015"),
                ("max-players", "5"),
                ("brand-new", "v1"),
            ]),
        );
        let lines: Vec<&str> = merged.lines().collect();
        assert_eq!(
            lines,
            [
                "# comment",
                "server-port=27015",
                "level-name=world",
                "max-players=5",
                "motd=Hello",
                "user-key=keep-me",
                "brand-new=v1",
            ]
        );
        assert!(merged.ends_with('\n'));
    }

    #[test]
    fn merge_is_case_insensitive_on_keys() {
        let existing = "Server-Port=25565\nLEVEL-NAME=world\n";
        let merged = merge_server_properties(existing, &map(&[("server-port", "27015")]));
        let lines: Vec<&str> = merged.lines().collect();
        assert_eq!(lines, ["server-port=27015", "LEVEL-NAME=world"]);
    }

    #[test]
    fn merge_overrides_every_occurrence_of_a_key() {
        let existing = "max-players=10\nlevel-name=world\nmax-players=42\n";
        let merged = merge_server_properties(existing, &map(&[("max-players", "5")]));
        let lines: Vec<&str> = merged.lines().collect();
        assert_eq!(
            lines,
            ["max-players=5", "level-name=world", "max-players=5"]
        );
    }

    #[test]
    fn merge_preserves_comments_blank_lines_and_oddities() {
        let existing = "\n# a comment\nlevel-name=world\nnot a key line\n\nmotd=Hi = there\n";
        let merged = merge_server_properties(existing, &map(&[("level-name", "hub")]));
        let lines: Vec<&str> = merged.lines().collect();
        assert_eq!(
            lines,
            [
                "",
                "# a comment",
                "level-name=hub",
                "not a key line",
                "",
                "motd=Hi = there"
            ]
        );
    }

    #[test]
    fn merge_appends_new_keys_sorted_and_is_idempotent() {
        let overrides = map(&[("zeta", "1"), ("alpha", "2"), ("server-port", "25565")]);
        let first = merge_server_properties("", &overrides);
        assert_eq!(first, "alpha=2\nserver-port=25565\nzeta=1\n");
        assert_eq!(merge_server_properties(&first, &overrides), first);
    }

    #[test]
    fn merge_normalizes_trailing_newline_and_key_whitespace() {
        let merged = merge_server_properties("level-name=world", &map(&[("  extra-key  ", "v")]));
        assert_eq!(merged, "level-name=world\nextra-key=v\n");
    }

    #[test]
    fn merge_empty_inputs_give_empty_output() {
        assert_eq!(merge_server_properties("", &BTreeMap::new()), "");
        assert_eq!(
            merge_server_properties("only-comments\n", &BTreeMap::new()),
            "only-comments\n"
        );
    }

    #[test]
    fn apply_server_properties_merges_into_the_file_and_is_idempotent() {
        let dir = temp_dir("apply-props");
        let server_dir = dir.join("server");
        std::fs::create_dir_all(&server_dir).unwrap();
        std::fs::write(
            server_dir.join(server_files::SERVER_PROPERTIES),
            "server-port=25565\nlevel-name=world\n",
        )
        .unwrap();

        let mut inst = create_installation(&dir, "MergeMe", VERSION, true).unwrap();
        inst.server
            .properties
            .insert("server-port".into(), "27015".into());
        inst.server
            .properties
            .insert("spawn-protection".into(), "0".into());

        assert!(apply_server_properties(&server_dir, &inst).unwrap());
        let text =
            std::fs::read_to_string(server_dir.join(server_files::SERVER_PROPERTIES)).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines,
            [
                "server-port=27015",
                "level-name=world",
                "spawn-protection=0"
            ]
        );

        // Second call: no change, mtime untouched.
        let props = server_dir.join(server_files::SERVER_PROPERTIES);
        let before = std::fs::metadata(&props).unwrap().modified().unwrap();
        assert!(!apply_server_properties(&server_dir, &inst).unwrap());
        assert_eq!(
            std::fs::metadata(&props).unwrap().modified().unwrap(),
            before
        );
        // No temp litter.
        let leftovers: Vec<String> = std::fs::read_dir(&server_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        cleanup(&dir);
    }

    #[test]
    fn ensure_eula_writes_only_when_absent() {
        let dir = temp_dir("eula");
        let server_dir = dir.join("server");
        assert!(ensure_eula(&server_dir).unwrap());
        assert_eq!(
            std::fs::read_to_string(server_dir.join(EULA_FILE)).unwrap(),
            "eula=true\n"
        );
        assert!(!ensure_eula(&server_dir).unwrap());

        // A user-written file (eula=false) is never touched.
        let user = server_dir.join(EULA_FILE);
        std::fs::write(&user, "eula=false\n").unwrap();
        assert!(!ensure_eula(&server_dir).unwrap());
        assert_eq!(std::fs::read_to_string(&user).unwrap(), "eula=false\n");
        cleanup(&dir);
    }

    // -- console parsing ------------------------------------------------------

    #[test]
    fn parse_log_level_recognizes_mojang_prefixes() {
        assert_eq!(
            parse_log_level(
                "[16:49:37] [Server thread/INFO]: Starting Minecraft server version 1.21.11"
            ),
            LogLevel::Info
        );
        assert_eq!(
            parse_log_level(
                "[16:49:37] [Server thread/WARN]: Can't keep up! Is the CPU overloaded?"
            ),
            LogLevel::Warn
        );
        assert_eq!(
            parse_log_level(
                "[16:49:37] [Server thread/ERROR]: Exception in thread \"Server thread\""
            ),
            LogLevel::Error
        );
        assert_eq!(
            parse_log_level("[16:49:37.123] [Server thread/FATAL]: Unrecoverable error"),
            LogLevel::Fatal
        );
        assert_eq!(
            parse_log_level("[16:49:37] [Server thread/DEBUG]: some debug output"),
            LogLevel::Debug
        );
        assert_eq!(
            parse_log_level("[16:49:37] [Worker-Main-1/TRACE]: trace output"),
            LogLevel::Debug
        );
        // Legacy (pre-1.13) format without the timestamp brackets.
        assert_eq!(
            parse_log_level("16:49:37 [Server thread/INFO]: legacy line"),
            LogLevel::Info
        );
        assert_eq!(
            parse_log_level("16:49:37 [Server thread/ERROR]: legacy error"),
            LogLevel::Error
        );
        // No timestamp at all.
        assert_eq!(
            parse_log_level("[Server thread/INFO]: bare thread bracket"),
            LogLevel::Info
        );
    }

    #[test]
    fn parse_log_level_defaults_to_info_for_plain_lines() {
        assert_eq!(
            parse_log_level("    at net.minecraft.server.Main.main(Main.java:111)"),
            LogLevel::Info
        );
        assert_eq!(
            parse_log_level("[16:49:37] [Server thread/INFO]: a player said ERROR"),
            LogLevel::Info
        );
        assert_eq!(
            parse_log_level("[16:49:37] [Server thread/INFO]"),
            LogLevel::Info
        );
        assert_eq!(parse_log_level(""), LogLevel::Info);
    }

    #[test]
    fn is_ready_line_matches_the_done_boot_marker() {
        assert!(is_ready_line(
            "[16:49:37] [Server thread/INFO]: Done (3.245s)! For help, type \"help\""
        ));
        assert!(is_ready_line(
            "16:49:37 [Server thread/INFO]: Done (12.000s)! For help, type \"help\" (\"help\" for a list of commands)."
        ));
        assert!(is_ready_line("[16:49:37] [Server thread/INFO]: Done (2s)!"));
        assert!(!is_ready_line(
            "[16:49:37] [Server thread/INFO]: Stopping server"
        ));
        assert!(!is_ready_line(
            "[16:49:37] [Server thread/INFO]: Done (3.245s) without bang"
        ));
        assert!(!is_ready_line(
            "[16:49:37] [Server thread/INFO]: player Done talking"
        ));
    }

    #[test]
    fn default_command_is_java_xmx2g_jar_nogui() {
        let dir = temp_dir("default-cmd");
        let inst = create_installation(&dir, "Cmd", VERSION, true).unwrap();
        let java = dir
            .join("java")
            .join("21")
            .join("jdk")
            .join("bin")
            .join("java");
        let cmd = default_command(&dir, &java, &inst);
        assert_eq!(cmd.program, java);
        assert_eq!(cmd.args, ["-Xmx2G", "-jar", "server.jar", "nogui"]);
        let mut more = inst.clone();
        more.memory_gb = Some(6);
        assert_eq!(default_command(&dir, &java, &more).args[0], "-Xmx6G");
        assert_eq!(
            cmd.cwd,
            dir.join("installations").join("Cmd").join("server")
        );
        cleanup(&dir);
    }

    #[test]
    fn server_log_path_lives_in_the_data_logs_dir() {
        let dir = PathBuf::from("/data");
        assert_eq!(
            server_log_path(&dir, "My Srv"),
            PathBuf::from("/data/logs/My Srv-server.log")
        );
    }

    // -- hermetic process tests (fake java + cached JSON + sh stubs) ----------

    /// Temp data dir with the Mojang caches pre-populated (manifest + a
    /// minimal version JSON requiring Java `java_major`), a fake java
    /// runtime, and a fake shared server jar — zero network.
    fn hermetic_data_dir(java_major: u32) -> PathBuf {
        let dir = temp_dir("hermetic");
        let cache = dir.join(mojang::CACHE_DIR);
        std::fs::create_dir_all(cache.join("versions")).unwrap();
        let manifest = serde_json::json!({
            "latest": {"release": VERSION},
            "versions": [{
                "id": VERSION, "type": "release",
                "url": format!("https://piston-meta.mojang.com/v1/packages/deadbeef/{VERSION}.json"),
                "sha1": "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
                "releaseTime": "2025-12-09T12:23:30+00:00",
                "time": "2025-12-09T12:23:30+00:00"
            }]
        });
        std::fs::write(cache.join("version_manifest_v2.json"), manifest.to_string()).unwrap();
        let version_json = serde_json::json!({
            "id": VERSION, "type": "release", "assets": "29",
            "assetIndex": {"id": "29", "sha1": "x", "size": 1, "url": "u"},
            "mainClass": "net.minecraft.server.Main",
            "javaVersion": {"majorVersion": java_major},
            "downloads": {},
            "releaseTime": "2025-12-09T12:23:30+00:00",
            "time": "2025-12-09T12:23:30+00:00"
        });
        std::fs::write(
            cache.join("versions").join(format!("{VERSION}.json")),
            version_json.to_string(),
        )
        .unwrap();
        // A fake java runtime: installed_runtimes only checks bin/java exists.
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
        // A fake shared server jar (so provisioning needs no network).
        let jar = dir
            .join(server_files::SERVERS_DIR)
            .join(VERSION)
            .join(server_files::SERVER_JAR);
        std::fs::create_dir_all(jar.parent().unwrap()).unwrap();
        std::fs::write(&jar, b"fake-server-jar-bytes").unwrap();
        dir
    }

    /// An `sh -c` stub "server" run in the installation's server/ dir.
    #[cfg(not(windows))]
    fn stub_builder(data_dir: PathBuf, script: String) -> CommandBuilder {
        Box::new(move |_java: PathBuf, installation: &Installation| {
            Ok(ServerCommand {
                program: PathBuf::from("/bin/sh"),
                args: vec!["-c".to_string(), script.clone()],
                cwd: server_files::installation_server_dir(&data_dir, installation),
            })
        })
    }

    /// Drain the receiver until `predicate` passes (or the timeout).
    async fn collect_until(
        rx: &mut broadcast::Receiver<ServerEvent>,
        timeout: Duration,
        predicate: impl Fn(&[ServerEvent]) -> bool,
    ) -> Vec<ServerEvent> {
        use tokio::sync::broadcast::error::TryRecvError;
        let deadline = Instant::now() + timeout;
        let mut events = Vec::new();
        loop {
            match rx.try_recv() {
                Ok(event) => {
                    events.push(event);
                    if predicate(&events) {
                        return events;
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Lagged(n)) => {
                    tracing::warn!(missed = n, "test missed console events");
                }
                Err(TryRecvError::Closed) => break,
            }
            if Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        events
    }

    fn lines_of(events: &[ServerEvent]) -> Vec<ServerLine> {
        events
            .iter()
            .filter_map(|e| match e {
                ServerEvent::Line(line) => Some(line.clone()),
                _ => None,
            })
            .collect()
    }

    fn states_of(events: &[ServerEvent]) -> Vec<ServerState> {
        events
            .iter()
            .filter_map(|e| match e {
                ServerEvent::StateChange(state) => Some(*state),
                _ => None,
            })
            .collect()
    }

    fn exit_code_of(events: &[ServerEvent]) -> Option<i32> {
        events.iter().find_map(|e| match e {
            ServerEvent::Exited { code } => *code,
            _ => None,
        })
    }

    fn notices_of(events: &[ServerEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|e| match e {
                ServerEvent::Notice { text } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn start_boots_streams_the_console_and_stops_on_exit() {
        let data_dir = hermetic_data_dir(21);
        let mut inst = create_installation(&data_dir, "BootTest", VERSION, true).unwrap();
        inst.server
            .properties
            .insert("server-port".into(), "27999".into());
        save_installation(&data_dir, &mut inst).unwrap();
        let inst = load_installation(&data_dir, "BootTest").unwrap();

        let script = r#"
echo "[10:00:00] [Server thread/INFO]: Starting Minecraft server version 1.21.11"
echo "[10:00:01] [Server thread/WARN]: Can't keep up! Is the CPU overloaded?"
echo "[10:00:01] [Server thread/INFO]: Done (1.000s)! For help, type \"help\""
echo "[10:00:02] [Server thread/INFO]: Stopping server"
pwd > .mcm-cwd-check
exit 0
"#;
        let mut manager = ServerManager::new(data_dir.clone())
            .with_command_builder(stub_builder(data_dir.clone(), script.to_string()));
        assert_eq!(manager.status(), ServerState::Stopped);

        let mut rx = manager.start(&inst).await.unwrap();

        let events = collect_until(&mut rx, Duration::from_secs(20), |events| {
            events
                .iter()
                .any(|e| matches!(e, ServerEvent::Exited { .. }))
        })
        .await;

        // The state machine ran the full path: Starting → Running → Stopped.
        let states = states_of(&events);
        assert!(states.starts_with(&[ServerState::Starting]), "{states:?}");
        assert!(states.contains(&ServerState::Running), "{states:?}");
        assert_eq!(*states.last().unwrap(), ServerState::Stopped, "{states:?}");

        // The console lines arrived tagged + timestamped.
        let lines = lines_of(&events);
        assert!(
            lines
                .iter()
                .any(|l| l.level == LogLevel::Info && l.text.contains("Starting Minecraft server")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.level == LogLevel::Warn && l.text.contains("Can't keep up")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.text.contains("Done (1.000s)")),
            "{lines:?}"
        );
        assert!(lines.iter().all(|l| l.at > 0), "{lines:?}");

        // Notices: auto-provision + eula (a fresh installation).
        let notices = notices_of(&events);
        assert!(
            notices.iter().any(|n| n.contains("Auto-provisioned")),
            "{notices:?}"
        );
        assert!(
            notices.iter().any(|n| n.contains("eula=true")),
            "{notices:?}"
        );

        // eula.txt was written; the properties merged; the process ran in
        // the installation's server/ dir; the jar was copied over.
        let server_dir = server_files::installation_server_dir(&data_dir, &inst);
        assert_eq!(
            std::fs::read_to_string(server_dir.join(EULA_FILE)).unwrap(),
            "eula=true\n"
        );
        let props =
            std::fs::read_to_string(server_dir.join(server_files::SERVER_PROPERTIES)).unwrap();
        assert!(props.contains("server-port=27999"), "{props}");
        let cwd_check = std::fs::read_to_string(server_dir.join(".mcm-cwd-check")).unwrap();
        assert_eq!(cwd_check.trim(), server_dir.to_str().unwrap());
        assert!(server_dir.join(server_files::SERVER_JAR).is_file());

        // The log file captured the session header + every line.
        let log_text = std::fs::read_to_string(server_log_path(&data_dir, "BootTest")).unwrap();
        assert!(
            log_text.contains("=== mc-manager server session"),
            "{log_text}"
        );
        assert!(
            log_text.contains("Starting Minecraft server version 1.21.11"),
            "{log_text}"
        );
        assert!(log_text.contains("Can't keep up"), "{log_text}");

        // Exit code 0 reported; the manager is free again.
        assert_eq!(exit_code_of(&events), Some(0));
        assert_eq!(manager.status(), ServerState::Stopped);
        assert_eq!(manager.running_installation(), None);

        cleanup(&data_dir);
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn starting_a_second_server_names_the_running_one() {
        let data_dir = hermetic_data_dir(21);
        create_installation(&data_dir, "First", VERSION, true).unwrap();
        create_installation(&data_dir, "Second", VERSION, true).unwrap();
        let first = load_installation(&data_dir, "First").unwrap();
        let second = load_installation(&data_dir, "Second").unwrap();

        // Boots (Done line), then ignores stdin forever.
        let script = r#"
echo "[10:00:00] [Server thread/INFO]: Done (0.100s)! For help, type \"help\""
exec sleep 60
"#;
        let mut manager = ServerManager::new(data_dir.clone())
            .with_command_builder(stub_builder(data_dir.clone(), script.to_string()))
            .with_stop_timeout(Duration::from_secs(1));

        let mut rx = manager.start(&first).await.unwrap();
        let events = collect_until(&mut rx, Duration::from_secs(20), |events| {
            events
                .iter()
                .any(|e| matches!(e, ServerEvent::StateChange(ServerState::Running)))
        })
        .await;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ServerEvent::StateChange(ServerState::Running))),
            "{events:?}"
        );
        assert_eq!(manager.status(), ServerState::Running);
        assert_eq!(manager.running_installation(), Some("First"));

        // A second server is rejected, naming the running installation —
        // both for another installation and for the running one itself.
        match manager.start(&second).await {
            Err(ServerProcessError::AlreadyRunning { running }) => assert_eq!(running, "First"),
            other => panic!("expected AlreadyRunning, got {other:?}"),
        }
        assert!(matches!(
            manager.start(&first).await,
            Err(ServerProcessError::AlreadyRunning { running }) if running == "First"
        ));

        // Stopping the first server: the stub ignores stdin, so it is
        // killed after the 1s stop timeout.
        let started = Instant::now();
        manager.stop().unwrap();
        let events = collect_until(&mut rx, Duration::from_secs(15), |events| {
            events
                .iter()
                .any(|e| matches!(e, ServerEvent::Exited { .. }))
        })
        .await;
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(900),
            "killed before the stop timeout elapsed: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(10),
            "the kill took too long: {elapsed:?}"
        );
        assert_eq!(
            exit_code_of(&events),
            None,
            "a killed process has no exit code"
        );
        assert_eq!(manager.status(), ServerState::Stopped);

        // And once it is gone, starting works again (the stale slot is
        // cleared automatically).
        let rx2 = manager
            .start(&second)
            .await
            .expect("restart after exit must succeed");
        manager.stop().unwrap();
        let mut rx2 = rx2;
        let _ = collect_until(&mut rx2, Duration::from_secs(15), |events| {
            events
                .iter()
                .any(|e| matches!(e, ServerEvent::Exited { .. }))
        })
        .await;

        cleanup(&data_dir);
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn stop_sends_the_stop_command_and_waits_for_a_clean_exit() {
        let data_dir = hermetic_data_dir(21);
        let inst = create_installation(&data_dir, "Graceful", VERSION, true).unwrap();

        // A "server" whose console treats CR as the enter key (like the
        // real server, which receives `stop\r`): reads stdin one character
        // at a time, echoes every command, and shuts down cleanly on
        // `stop`. (bash, because POSIX `read` needs a full newline — and
        // no `tr` in the middle, whose stdio buffer would hold the line
        // back while the pipe stays open.)
        let script = r#"
echo "[10:00:00] [Server thread/INFO]: Done (0.100s)! For help, type \"help\""
line=""
while IFS= read -r -n 1 ch; do
  case "$ch" in
    $'\r'|$'\n')
      echo "received: $line"
      case "$line" in
        stop*)
          echo "[10:00:02] [Server thread/INFO]: Stopping server"
          echo "[10:00:03] [Server thread/INFO]: Stopping owned sessions"
          exit 0
          ;;
      esac
      line=""
      ;;
    *) line="$line$ch" ;;
  esac
done
"#;
        let builder_dir = data_dir.clone();
        let mut manager = ServerManager::new(data_dir.clone())
            .with_command_builder(Box::new(
                move |_java: PathBuf, installation: &Installation| {
                    Ok(ServerCommand {
                        program: PathBuf::from("bash"),
                        args: vec!["-c".to_string(), script.to_string()],
                        cwd: server_files::installation_server_dir(&builder_dir, installation),
                    })
                },
            ))
            .with_stop_timeout(Duration::from_secs(10));

        let mut rx = manager.start(&inst).await.unwrap();
        let _ = collect_until(&mut rx, Duration::from_secs(20), |events| {
            events
                .iter()
                .any(|e| matches!(e, ServerEvent::StateChange(ServerState::Running)))
        })
        .await;

        let started = Instant::now();
        manager.stop().unwrap();
        // While in progress, stop() is a no-op.
        manager.stop().unwrap();
        let events = collect_until(&mut rx, Duration::from_secs(15), |events| {
            events
                .iter()
                .any(|e| matches!(e, ServerEvent::Exited { .. }))
        })
        .await;
        let elapsed = started.elapsed();

        // The server received the stop command on stdin and exited on its
        // own (code 0, long before the 10s kill deadline).
        let lines = lines_of(&events);
        assert!(
            lines.iter().any(|l| l.text.contains("received: stop")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.text.contains("Stopping server")),
            "{lines:?}"
        );
        assert_eq!(
            exit_code_of(&events),
            Some(0),
            "graceful stop must exit cleanly"
        );
        assert!(
            elapsed < Duration::from_secs(9),
            "the kill deadline fired: {elapsed:?}"
        );
        assert_eq!(manager.status(), ServerState::Stopped);

        // After the exit, stop() reports that nothing is running.
        assert!(matches!(
            manager.stop(),
            Err(ServerProcessError::NoServerRunning)
        ));

        cleanup(&data_dir);
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn stop_timeout_kills_a_slow_exiting_process() {
        let data_dir = hermetic_data_dir(21);
        let inst = create_installation(&data_dir, "SlowExit", VERSION, true).unwrap();

        // A "server" that never prints Done and ignores stdin entirely.
        let script = "exec sleep 30".to_string();
        let mut manager = ServerManager::new(data_dir.clone())
            .with_command_builder(stub_builder(data_dir.clone(), script))
            .with_stop_timeout(Duration::from_secs(1));

        let mut rx = manager.start(&inst).await.unwrap();
        let _ = collect_until(&mut rx, Duration::from_secs(10), |events| {
            events
                .iter()
                .any(|e| matches!(e, ServerEvent::StateChange(ServerState::Starting)))
        })
        .await;
        assert_eq!(manager.status(), ServerState::Starting);

        let started = Instant::now();
        manager.stop().unwrap();
        let events = collect_until(&mut rx, Duration::from_secs(15), |events| {
            events
                .iter()
                .any(|e| matches!(e, ServerEvent::Exited { .. }))
        })
        .await;
        let elapsed = started.elapsed();

        // The kill happened at (not before, not long after) the 1s timeout.
        assert!(
            elapsed >= Duration::from_millis(900),
            "killed before the stop timeout: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(8),
            "waited far past the stop timeout: {elapsed:?}"
        );
        // Stopping was announced, and the killed process has no exit code.
        let states = states_of(&events);
        assert!(states.contains(&ServerState::Stopping), "{states:?}");
        assert_eq!(exit_code_of(&events), None);
        assert_eq!(manager.status(), ServerState::Stopped);

        cleanup(&data_dir);
    }

    #[tokio::test]
    async fn start_fails_without_side_effects_when_server_disabled() {
        let data_dir = hermetic_data_dir(21);
        let inst = create_installation(&data_dir, "NoServer", VERSION, false).unwrap();
        let mut manager = ServerManager::new(data_dir.clone());
        match manager.start(&inst).await {
            Err(ServerProcessError::NotEnabled { name }) => assert_eq!(name, "NoServer"),
            other => panic!("expected NotEnabled, got {other:?}"),
        }
        // No provisioning, no eula, nothing.
        assert!(!inst.dir(&data_dir).join("server").exists());
        assert_eq!(manager.status(), ServerState::Stopped);
        cleanup(&data_dir);
    }
}
