//! The built-in assistant: a small local model run by llama.cpp's
//! `llama-server`, both downloaded on request into `data/llm/`.
//!
//! - **Model**: Gemma 4 E4B instruct, `Q4_K_M` quantization from
//!   `unsloth/gemma-4-E4B-it-GGUF` (about 5 GB). It fits an 8 GB graphics
//!   card such as a GTX 1080 with room for the context.
//! - **Runtime**: the Vulkan build of `llama-server` for Linux and Windows.
//!   Vulkan runs on NVIDIA (Pascal included, which CUDA 13 dropped), AMD
//!   and Intel cards; without a usable card it falls back to the CPU.
//!
//! Both downloads are pinned to one release and verified by SHA-256.
//!
//! The server only ever listens on `127.0.0.1`, behind a random API key
//! made for each start, so other programs and web pages cannot use it. It
//! runs with llama.cpp's own agent tools and web UI off: the model can only
//! reach the app's actions ([`crate::llm::tools`]) through the chat.
//!
//! [`LocalLlm`] starts the server when the chat needs it and kills it when
//! told to, or when it is dropped (the app closing).

use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use thiserror::Error;

use crate::core::archive::{self, ArchiveError, ArchiveKind};
use crate::core::download::{self, DownloadError, Expected};

/// Shown to the user.
pub const MODEL_LABEL: &str = "Gemma 4 E4B";
/// The model name sent with each request (`llama-server` serves one model).
pub const MODEL_NAME: &str = "gemma-4-E4B-it";
const MODEL_FILE: &str = "gemma-4-E4B-it-Q4_K_M.gguf";
/// Pinned to a commit of the model repository, so the file cannot change.
const MODEL_URL: &str = "https://huggingface.co/unsloth/gemma-4-E4B-it-GGUF/resolve/bfc15c382204943c3a8fff0c750b94ae2364d7a3/gemma-4-E4B-it-Q4_K_M.gguf";
const MODEL_SHA256: &str = "85a896a047553e842f25297ee5b031d64ff30147d9c4af17b1e4b394cd1fab87";
const MODEL_SIZE: u64 = 4_977_171_584;

/// The llama.cpp release the runtime comes from.
const RUNTIME_RELEASE: &str = "b13598";

/// Below the data directory.
pub const LLM_DIR: &str = "llm";
/// The server's output, for when it does not start.
pub const SERVER_LOG: &str = "llm-server.log";

/// Prompt context in tokens: the system prompt, the tool list and the
/// recent conversation. `--fit` lowers it when the card has less memory.
const CONTEXT_TOKENS: &str = "16384";
/// Loading the model can take a while from a slow disk.
const START_TIMEOUT: Duration = Duration::from_secs(180);
const HEALTH_INTERVAL: Duration = Duration::from_millis(250);

/// A downloadable `llama-server` build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimePackage {
    pub name: &'static str,
    pub sha256: &'static str,
    pub size: u64,
}

impl RuntimePackage {
    fn url(&self) -> String {
        format!(
            "https://github.com/ggml-org/llama.cpp/releases/download/{RUNTIME_RELEASE}/{}",
            self.name
        )
    }
}

/// The runtime for this computer, or `None` where there is no build.
pub fn runtime_package() -> Option<RuntimePackage> {
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some(RuntimePackage {
            name: "llama-b13598-bin-ubuntu-vulkan-x64.tar.gz",
            sha256: "5ef7bdaf358989e046cb9260bb35b4b2f0afcecf0e85b1a8b3cab0d3feb54843",
            size: 29_466_124,
        })
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Some(RuntimePackage {
            name: "llama-b13598-bin-win-vulkan-x64.zip",
            sha256: "affdf5a87f6bf6cc6ace883b0c848b80b85fc5303aa399fe3834906fee840fa6",
            size: 31_131_509,
        })
    } else {
        None
    }
}

/// Why the built-in assistant could not be installed or started.
#[derive(Debug, Error)]
pub enum LocalLlmError {
    #[error(
        "the built-in assistant is not available for this computer (only 64-bit Windows and Linux)"
    )]
    Unsupported,
    #[error("the built-in assistant is not downloaded yet")]
    NotInstalled,
    #[error(transparent)]
    Download(#[from] DownloadError),
    #[error(transparent)]
    Archive(#[from] ArchiveError),
    #[error("the downloaded runtime has no llama-server program")]
    NoServer,
    #[error("I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("the built-in assistant stopped while starting: {log}")]
    Exited { log: String },
    #[error("the built-in assistant did not get ready within {} seconds", .0.as_secs())]
    StartTimeout(Duration),
    #[error("the built-in assistant was stopped")]
    Stopped,
    #[error("the built-in assistant is running; stop it first")]
    Running,
}

fn io_at(path: &Path) -> impl Fn(io::Error) -> LocalLlmError + '_ {
    move |source| LocalLlmError::Io {
        path: path.to_path_buf(),
        source,
    }
}

fn llm_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(LLM_DIR)
}

fn model_path(data_dir: &Path) -> PathBuf {
    llm_dir(data_dir).join("models").join(MODEL_FILE)
}

fn runtime_dir(data_dir: &Path) -> PathBuf {
    runtime_root(data_dir).join(RUNTIME_RELEASE)
}

fn server_exe_name() -> &'static str {
    if cfg!(windows) {
        "llama-server.exe"
    } else {
        "llama-server"
    }
}

/// The `llama-server` program in an unpacked runtime: at the top on
/// Windows, in a `llama-<release>/` folder on Linux.
fn find_server(dir: &Path) -> Option<PathBuf> {
    let direct = dir.join(server_exe_name());
    if direct.is_file() {
        return Some(direct);
    }
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path().join(server_exe_name()))
        .find(|path| path.is_file())
}

/// Whether the model and the runtime are both on disk.
pub fn is_installed(data_dir: &Path) -> bool {
    model_path(data_dir).is_file() && find_server(&runtime_dir(data_dir)).is_some()
}

/// The bytes still to download (0 once installed).
pub fn download_size(data_dir: &Path) -> u64 {
    let runtime = match runtime_package() {
        Some(package) if find_server(&runtime_dir(data_dir)).is_none() => package.size,
        _ => 0,
    };
    let model = if model_path(data_dir).is_file() {
        0
    } else {
        let part = download::part_path(&model_path(data_dir));
        MODEL_SIZE.saturating_sub(fs::metadata(part).map(|m| m.len()).unwrap_or(0))
    };
    runtime + model
}

/// Install progress: bytes done of the whole download (runtime + model).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstallProgress {
    pub done: u64,
    pub total: u64,
}

/// Download and unpack whatever is missing. An interrupted model download
/// continues where it stopped the next time.
pub async fn install(
    data_dir: &Path,
    http: &reqwest::Client,
    progress: &(dyn Fn(InstallProgress) + Send + Sync),
    cancel: &AtomicBool,
) -> Result<(), LocalLlmError> {
    let package = runtime_package().ok_or(LocalLlmError::Unsupported)?;
    let runtime_needed = find_server(&runtime_dir(data_dir)).is_none();
    let runtime_total = if runtime_needed { package.size } else { 0 };
    let total = runtime_total + MODEL_SIZE;
    if runtime_needed {
        let report = |done, _| progress(InstallProgress { done, total });
        install_runtime(data_dir, http, package, &report, cancel).await?;
    }
    let model = model_path(data_dir);
    if !model.is_file() {
        let report = |done, _| {
            progress(InstallProgress {
                done: runtime_total + done,
                total,
            })
        };
        let expected = Expected {
            sha256: MODEL_SHA256,
            size: MODEL_SIZE,
        };
        download::download_verified(http, MODEL_URL, &model, expected, &report, cancel).await?;
    }
    progress(InstallProgress { done: total, total });
    Ok(())
}

async fn install_runtime(
    data_dir: &Path,
    http: &reqwest::Client,
    package: RuntimePackage,
    progress: &(dyn Fn(u64, u64) + Send + Sync),
    cancel: &AtomicBool,
) -> Result<(), LocalLlmError> {
    let expected = Expected {
        sha256: package.sha256,
        size: package.size,
    };
    let archive_path = runtime_archive(data_dir, package);
    download::download_verified(
        http,
        &package.url(),
        &archive_path,
        expected,
        progress,
        cancel,
    )
    .await?;
    let dir = data_dir.to_path_buf();
    tokio::task::spawn_blocking(move || unpack_runtime(&dir, package))
        .await
        .map_err(|err| io_at(&archive_path)(io::Error::other(err)))?
}

/// Where the runtime archive is downloaded to.
fn runtime_archive(data_dir: &Path, package: RuntimePackage) -> PathBuf {
    runtime_root(data_dir).join(package.name)
}

fn runtime_root(data_dir: &Path) -> PathBuf {
    llm_dir(data_dir).join("runtime")
}

/// Unpack the downloaded runtime archive into place, then delete the
/// archive and runtimes of other releases.
fn unpack_runtime(data_dir: &Path, package: RuntimePackage) -> Result<(), LocalLlmError> {
    let target = runtime_dir(data_dir);
    let archive_path = runtime_archive(data_dir, package);
    let kind = ArchiveKind::from_name(package.name).unwrap_or(ArchiveKind::Zip);
    let staging = target.with_extension("part");
    remove_dir(&staging)?;
    let unpacked = archive::extract(&archive_path, &staging, kind)
        .map_err(LocalLlmError::from)
        .and_then(|()| find_server(&staging).ok_or(LocalLlmError::NoServer))
        .and_then(|_| {
            remove_dir(&target)?;
            crate::core::java::rename_with_retry(&staging, &target).map_err(io_at(&target))
        });
    if let Err(err) = unpacked {
        let _ = remove_dir(&staging);
        return Err(err);
    }
    remove_file(&archive_path);
    remove_other_runtimes(&runtime_root(data_dir));
    Ok(())
}

/// Older releases of the runtime, left by an earlier version of the app.
fn remove_other_runtimes(parent: &Path) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() && entry.file_name() != RUNTIME_RELEASE {
            if let Err(err) = fs::remove_dir_all(&path) {
                tracing::warn!(path = %path.display(), error = %err, "could not remove an old runtime");
            }
        }
    }
}

fn remove_dir(dir: &Path) -> Result<(), LocalLlmError> {
    match fs::remove_dir_all(dir) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(io_at(dir)(err)),
        _ => Ok(()),
    }
}

fn remove_file(path: &Path) {
    if let Err(err) = fs::remove_file(path) {
        tracing::warn!(path = %path.display(), error = %err, "could not remove a download");
    }
}

/// Delete the downloaded model and runtime.
pub fn uninstall(data_dir: &Path) -> Result<(), LocalLlmError> {
    remove_dir(&llm_dir(data_dir))
}

/// Where a running server answers, and the key it wants.
#[derive(Clone, PartialEq, Eq)]
pub struct Connection {
    /// The OpenAI-compatible root, e.g. `http://127.0.0.1:43123/v1`.
    pub base_url: String,
    pub api_key: String,
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

/// How to start the server.
#[derive(Debug, Clone)]
struct Launch {
    program: PathBuf,
    args: Vec<OsString>,
    /// Without the `/v1` suffix.
    root_url: String,
    api_key: String,
}

/// The `llama-server` command line. Kept in one place so the safety-relevant
/// flags are easy to check: loopback only, an API key, no web UI, no
/// built-in tools, no network.
fn llama_server_launch(
    data_dir: &Path,
    port: u16,
    api_key: String,
) -> Result<Launch, LocalLlmError> {
    let program = find_server(&runtime_dir(data_dir)).ok_or(LocalLlmError::NotInstalled)?;
    let model = model_path(data_dir);
    if !model.is_file() {
        return Err(LocalLlmError::NotInstalled);
    }
    let port = port.to_string();
    let mut args: Vec<OsString> = vec!["--model".into(), model.into_os_string()];
    for arg in [
        "--host",
        "127.0.0.1",
        "--port",
        &port,
        "--api-key",
        &api_key,
        "--ctx-size",
        CONTEXT_TOKENS,
        "--gpu-layers",
        "auto",
        "--fit",
        "on",
        "--parallel",
        "1",
        "--jinja",
        "--no-webui",
        "--no-mmproj",
        "--offline",
    ] {
        args.push(arg.into());
    }
    Ok(Launch {
        program,
        args,
        root_url: format!("http://127.0.0.1:{port}"),
        api_key,
    })
}

/// A free loopback port (released again right away; the server binds it).
fn free_port() -> io::Result<u16> {
    Ok(std::net::TcpListener::bind(("127.0.0.1", 0))?
        .local_addr()?
        .port())
}

/// 128 random bits as hex, from the standard library's randomly keyed
/// hasher: good enough to keep other local programs out.
fn random_key() -> String {
    use std::hash::{BuildHasher, Hasher};
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    (0..2u8)
        .map(|i| {
            let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
            hasher.write_u128(nanos);
            hasher.write_u32(std::process::id());
            hasher.write_u8(i);
            format!("{:016x}", hasher.finish())
        })
        .collect()
}

/// A started server process. Killed when dropped.
struct Running {
    child: Child,
    connection: Connection,
    /// Tells this start apart from a later one.
    id: u64,
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Err(err) = self.child.kill() {
            if err.kind() != io::ErrorKind::InvalidInput {
                tracing::warn!(error = %err, "could not stop the built-in assistant");
            }
        }
        let _ = self.child.wait();
        tracing::info!("built-in assistant stopped");
    }
}

/// How [`LocalLlm`] starts its server.
#[derive(Debug, Clone)]
enum Launcher {
    LlamaServer,
    /// A stand-in (tests).
    Program(Launch),
}

/// The built-in assistant's server: started on demand, at most one at a
/// time, stopped on [`Self::stop`] or drop.
#[derive(Debug)]
pub struct LocalLlm {
    data_dir: PathBuf,
    launcher: Launcher,
    /// One start at a time.
    starting: tokio::sync::Mutex<()>,
    running: Mutex<Option<Running>>,
    next_id: Mutex<u64>,
    http: reqwest::Client,
}

impl std::fmt::Debug for Running {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Running")
            .field("pid", &self.child.id())
            .field("connection", &self.connection)
            .finish()
    }
}

impl LocalLlm {
    pub fn new(data_dir: PathBuf) -> Self {
        Self::with_launcher(data_dir, Launcher::LlamaServer)
    }

    /// Start `program` with `args` instead of `llama-server`, expecting it
    /// to answer at `root_url` (without `/v1`). Tests use a stand-in.
    pub fn with_program(
        data_dir: PathBuf,
        program: PathBuf,
        args: Vec<OsString>,
        root_url: String,
        api_key: String,
    ) -> Self {
        let launch = Launch {
            program,
            args,
            root_url,
            api_key,
        };
        Self::with_launcher(data_dir, Launcher::Program(launch))
    }

    fn with_launcher(data_dir: PathBuf, launcher: Launcher) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .expect("reqwest client builder should succeed with default configuration");
        Self {
            data_dir,
            launcher,
            starting: tokio::sync::Mutex::new(()),
            running: Mutex::new(None),
            next_id: Mutex::new(0),
            http,
        }
    }

    fn running(&self) -> MutexGuard<'_, Option<Running>> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether a server process is up (it may still be loading the model).
    pub fn is_running(&self) -> bool {
        let mut running = self.running();
        let exited = match running.as_mut() {
            Some(server) => !matches!(server.child.try_wait(), Ok(None)),
            None => return false,
        };
        if exited {
            *running = None;
        }
        !exited
    }

    /// Whether a start is in progress (the model is loading).
    pub fn is_starting(&self) -> bool {
        self.starting.try_lock().is_err()
    }

    /// Kill the server. Returns whether one was running.
    pub fn stop(&self) -> bool {
        // Dropping it outside the lock: killing waits for the process.
        let server = self.running().take();
        server.is_some()
    }

    /// The running server's connection, starting it first when needed.
    /// Waits until the model is loaded.
    pub async fn ensure_running(&self) -> Result<Connection, LocalLlmError> {
        let _starting = self.starting.lock().await;
        if self.is_running() {
            if let Some(server) = self.running().as_ref() {
                return Ok(server.connection.clone());
            }
        }
        let launch = match &self.launcher {
            Launcher::LlamaServer => {
                let port = free_port().map_err(io_at(Path::new("127.0.0.1")))?;
                llama_server_launch(&self.data_dir, port, random_key())?
            }
            Launcher::Program(launch) => launch.clone(),
        };
        let id = self.spawn(&launch)?;
        match self.wait_ready(&launch, id).await {
            Ok(connection) => Ok(connection),
            Err(err) => {
                self.stop_start(id);
                Err(err)
            }
        }
    }

    fn spawn(&self, launch: &Launch) -> Result<u64, LocalLlmError> {
        let log_path = self.data_dir.join("logs").join(SERVER_LOG);
        if let Some(parent) = log_path.parent() {
            fs::create_dir_all(parent).map_err(io_at(parent))?;
        }
        let log = fs::File::create(&log_path).map_err(io_at(&log_path))?;
        let log_err = log.try_clone().map_err(io_at(&log_path))?;
        let mut command = Command::new(&launch.program);
        command
            .args(&launch.args)
            .stdin(Stdio::null())
            .stdout(log)
            .stderr(log_err);
        // The runtime's libraries sit next to the program.
        if let Some(dir) = launch
            .program
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
        {
            command.current_dir(dir);
        }
        // Settings from the environment must not switch on llama.cpp's
        // agent tools, its web UI or downloads.
        for (key, _) in std::env::vars_os() {
            let name = key.to_string_lossy();
            if name.starts_with("LLAMA_ARG_") || name.starts_with("HF_") {
                command.env_remove(&key);
            }
        }
        crate::core::java::hide_console_window(&mut command);
        let child = command.spawn().map_err(io_at(&launch.program))?;
        tracing::info!(pid = child.id(), url = %launch.root_url, "built-in assistant starting");
        let id = {
            let mut next = self.next_id.lock().unwrap_or_else(|e| e.into_inner());
            *next += 1;
            *next
        };
        let connection = Connection {
            base_url: format!("{}/v1", launch.root_url),
            api_key: launch.api_key.clone(),
        };
        *self.running() = Some(Running {
            child,
            connection,
            id,
        });
        Ok(id)
    }

    /// Stop the server of start `id`, unless a later start replaced it.
    fn stop_start(&self, id: u64) {
        let mut running = self.running();
        if running.as_ref().is_some_and(|server| server.id == id) {
            let server = running.take();
            drop(running);
            drop(server);
        }
    }

    async fn wait_ready(&self, launch: &Launch, id: u64) -> Result<Connection, LocalLlmError> {
        let deadline = Instant::now() + START_TIMEOUT;
        let health = format!("{}/health", launch.root_url);
        loop {
            {
                let mut running = self.running();
                let Some(server) = running.as_mut().filter(|s| s.id == id) else {
                    return Err(LocalLlmError::Stopped);
                };
                if !matches!(server.child.try_wait(), Ok(None)) {
                    drop(running);
                    return Err(LocalLlmError::Exited {
                        log: self.log_tail(),
                    });
                }
            }
            let ready = self
                .http
                .get(&health)
                .send()
                .await
                .is_ok_and(|response| response.status().is_success());
            if ready {
                let running = self.running();
                let server = running
                    .as_ref()
                    .filter(|s| s.id == id)
                    .ok_or(LocalLlmError::Stopped)?;
                tracing::info!("built-in assistant ready");
                return Ok(server.connection.clone());
            }
            if Instant::now() >= deadline {
                return Err(LocalLlmError::StartTimeout(START_TIMEOUT));
            }
            tokio::time::sleep(HEALTH_INTERVAL).await;
        }
    }

    /// The end of the server's log: why it stopped.
    fn log_tail(&self) -> String {
        let path = self.data_dir.join("logs").join(SERVER_LOG);
        let tail = read_tail(&path, 2048).unwrap_or_default();
        let lines: Vec<&str> = tail.lines().filter(|l| !l.trim().is_empty()).collect();
        let last = &lines[lines.len().saturating_sub(6)..];
        if last.is_empty() {
            format!("no output (see {})", path.display())
        } else {
            last.join(" | ")
        }
    }
}

fn read_tail(path: &Path, max: u64) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let len = file.metadata()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(max)))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::llm::mock::MockLlm;
    use std::io::Write;
    use std::net::TcpListener;

    fn temp_dir(tag: &str) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mc-manager-local-llm-{tag}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fake_install(data: &Path) {
        let server = runtime_dir(data).join("llama-b1").join(server_exe_name());
        fs::create_dir_all(server.parent().unwrap()).unwrap();
        fs::write(&server, "").unwrap();
        let model = model_path(data);
        fs::create_dir_all(model.parent().unwrap()).unwrap();
        fs::write(&model, "").unwrap();
    }

    #[test]
    fn the_server_command_is_locked_down() {
        let data = temp_dir("launch");
        assert!(matches!(
            llama_server_launch(&data, 1234, "k".into()),
            Err(LocalLlmError::NotInstalled)
        ));
        fake_install(&data);
        let launch = llama_server_launch(&data, 1234, "secret".into()).unwrap();
        let args: Vec<String> = launch
            .args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let value = |flag: &str| {
            let at = args.iter().position(|a| a == flag).unwrap();
            args[at + 1].clone()
        };
        assert_eq!(value("--host"), "127.0.0.1");
        assert_eq!(value("--port"), "1234");
        assert_eq!(value("--api-key"), "secret");
        assert_eq!(value("--model"), model_path(&data).to_string_lossy());
        for flag in ["--no-webui", "--offline", "--jinja", "--no-mmproj"] {
            assert!(args.iter().any(|a| a == flag), "{flag} missing");
        }
        assert!(!args.iter().any(|a| a == "--tools"), "no built-in tools");
        assert_eq!(launch.root_url, "http://127.0.0.1:1234");
        assert!(launch.program.ends_with(server_exe_name()));
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn installed_state_and_remaining_download() {
        let data = temp_dir("installed");
        assert!(!is_installed(&data));
        if let Some(package) = runtime_package() {
            assert_eq!(download_size(&data), package.size + MODEL_SIZE);
            let part = download::part_path(&model_path(&data));
            fs::create_dir_all(part.parent().unwrap()).unwrap();
            fs::write(&part, vec![0u8; 100]).unwrap();
            assert_eq!(download_size(&data), package.size + MODEL_SIZE - 100);
        }
        fake_install(&data);
        assert!(is_installed(&data));
        assert_eq!(download_size(&data), 0);
        uninstall(&data).unwrap();
        assert!(!is_installed(&data));
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn the_server_is_found_at_the_top_or_one_folder_down() {
        let data = temp_dir("find");
        let flat = data.join("flat");
        fs::create_dir_all(&flat).unwrap();
        fs::write(flat.join(server_exe_name()), "").unwrap();
        assert_eq!(find_server(&flat), Some(flat.join(server_exe_name())));
        assert_eq!(find_server(&data.join("missing")), None);
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn api_keys_are_long_and_differ() {
        let (a, b) = (random_key(), random_key());
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    /// A long-running stand-in answering at a mock server's address.
    #[cfg(unix)]
    fn sleeper(data: &Path, rt: &tokio::runtime::Runtime) -> (LocalLlm, MockLlm) {
        let mock = rt.block_on(MockLlm::start(200, "ok"));
        let root = mock.base_url().trim_end_matches("/v1").to_string();
        let llm = LocalLlm::with_program(
            data.to_path_buf(),
            PathBuf::from("sleep"),
            vec!["30".into()],
            root,
            "key".into(),
        );
        (llm, mock)
    }

    #[cfg(unix)]
    #[test]
    fn starts_once_reuses_the_server_and_stops_it() {
        let data = temp_dir("start");
        let rt = runtime();
        let (llm, _mock) = sleeper(&data, &rt);
        assert!(!llm.is_starting());
        let first = rt.block_on(llm.ensure_running()).unwrap();
        assert!(first.base_url.ends_with("/v1"));
        assert_eq!(first.api_key, "key");
        assert!(llm.is_running());
        let pid = llm.running().as_ref().unwrap().child.id();
        let again = rt.block_on(llm.ensure_running()).unwrap();
        assert_eq!(again, first);
        assert_eq!(
            llm.running().as_ref().unwrap().child.id(),
            pid,
            "no second start"
        );
        assert!(llm.stop());
        assert!(!llm.is_running());
        assert!(!llm.stop(), "nothing left to stop");
        let _ = fs::remove_dir_all(&data);
    }

    #[cfg(unix)]
    #[test]
    fn dropping_kills_the_server() {
        let data = temp_dir("drop");
        let rt = runtime();
        let (llm, _mock) = sleeper(&data, &rt);
        rt.block_on(llm.ensure_running()).unwrap();
        let pid = llm.running().as_ref().unwrap().child.id();
        drop(llm);
        let alive = Path::new(&format!("/proc/{pid}")).exists()
            && !fs::read_to_string(format!("/proc/{pid}/stat"))
                .unwrap_or_default()
                .contains(") Z ");
        assert!(!alive, "the server process must be gone");
        let _ = fs::remove_dir_all(&data);
    }

    #[cfg(unix)]
    #[test]
    fn a_server_that_exits_reports_its_log() {
        let data = temp_dir("exits");
        let llm = LocalLlm::with_program(
            data.clone(),
            PathBuf::from("sh"),
            vec![
                "-c".into(),
                "echo 'out of device memory' >&2; exit 1".into(),
            ],
            "http://127.0.0.1:9".into(),
            "key".into(),
        );
        let err = runtime().block_on(llm.ensure_running()).unwrap_err();
        match err {
            LocalLlmError::Exited { log } => assert!(log.contains("out of device memory"), "{log}"),
            other => panic!("unexpected: {other}"),
        }
        assert!(!llm.is_running());
        let _ = fs::remove_dir_all(&data);
    }

    #[cfg(unix)]
    #[test]
    fn stopping_during_the_start_ends_it() {
        let data = temp_dir("stop-start");
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let root = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        let llm = std::sync::Arc::new(LocalLlm::with_program(
            data.clone(),
            PathBuf::from("sleep"),
            vec!["30".into()],
            root,
            "key".into(),
        ));
        let stopper = std::sync::Arc::clone(&llm);
        let handle = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !stopper.is_running() {
                assert!(Instant::now() < deadline, "never started");
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(stopper.is_starting());
            stopper.stop();
        });
        let err = runtime().block_on(llm.ensure_running()).unwrap_err();
        handle.join().unwrap();
        assert!(matches!(err, LocalLlmError::Stopped), "{err}");
        assert!(!llm.is_running());
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn a_runtime_without_the_server_program_is_refused() {
        let data = temp_dir("no-server");
        let package = RuntimePackage {
            name: "llama-empty.zip",
            sha256: "",
            size: 0,
        };
        let archive_path = runtime_archive(&data, package);
        fs::create_dir_all(archive_path.parent().unwrap()).unwrap();
        {
            let mut zip = zip::ZipWriter::new(fs::File::create(&archive_path).unwrap());
            zip.start_file("README.md", zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(b"nothing to run").unwrap();
            zip.finish().unwrap();
        }
        let err = unpack_runtime(&data, package).unwrap_err();
        assert!(matches!(err, LocalLlmError::NoServer), "{err}");
        assert!(!runtime_dir(&data).exists());
        assert!(!runtime_dir(&data).with_extension("part").exists());
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn starting_without_the_download_is_an_error() {
        let data = temp_dir("missing");
        let llm = LocalLlm::new(data.clone());
        let err = runtime().block_on(llm.ensure_running()).unwrap_err();
        assert!(matches!(err, LocalLlmError::NotInstalled), "{err}");
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn the_runtime_is_installed_from_a_verified_archive() {
        let data = temp_dir("runtime");
        let archive_path = data.join("src.tar.gz");
        {
            let gz = flate2::write::GzEncoder::new(
                fs::File::create(&archive_path).unwrap(),
                flate2::Compression::fast(),
            );
            let mut tar = tar::Builder::new(gz);
            let mut header = tar::Header::new_gnu();
            header.set_size(2);
            header.set_mode(0o755);
            tar.append_data(
                &mut header,
                format!("llama-b1/{}", server_exe_name()),
                &b"#!"[..],
            )
            .unwrap();
            tar.into_inner().unwrap().finish().unwrap();
        }
        let bytes = fs::read(&archive_path).unwrap();
        let sha = {
            use sha2::Digest;
            format!("{:x}", sha2::Sha256::digest(&bytes))
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                let _ = stream.write_all(&bytes);
            }
        });
        let name: &'static str = "llama-test.tar.gz";
        let package = RuntimePackage {
            name,
            sha256: Box::leak(sha.into_boxed_str()),
            size: fs::metadata(&archive_path).unwrap().len(),
        };
        // `install_runtime` downloads from GitHub; the test server stands in
        // for that step.
        let rt = runtime();
        let parent = runtime_root(&data);
        fs::create_dir_all(parent.join("b0-old")).unwrap();
        rt.block_on(async {
            let url = format!("http://{addr}/{name}");
            let expected = Expected {
                sha256: package.sha256,
                size: package.size,
            };
            download::download_verified(
                &reqwest::Client::new(),
                &url,
                &runtime_archive(&data, package),
                expected,
                &|_, _| {},
                &AtomicBool::new(false),
            )
            .await
            .unwrap();
        });
        unpack_runtime(&data, package).unwrap();
        assert!(find_server(&runtime_dir(&data)).is_some());
        assert!(!parent.join(name).exists(), "the archive is removed");
        assert!(!parent.join("b0-old").exists(), "old runtimes are removed");
        let _ = fs::remove_dir_all(&data);
    }
}
