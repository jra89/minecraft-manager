//! Game client launcher: builds the exact `java` command line for an
//! installation and runs the game as a supervised process.
//!
//! Everything a Play click needs:
//!
//! 1. [`build_launch_command`] — resolves the version JSON, ensures all
//!    client files exist (running [`client_install::ClientInstaller`] when
//!    anything is missing), resolves a Java runtime, and produces the full
//!    argument list ([`LaunchPlan`]). The installation directory itself is
//!    the game directory (self-contained installations); shared files
//!    (libraries, assets, natives) live in the data dir.
//! 2. [`run_client`] — the end-to-end Play flow for the UI: ensure files
//!    (with progress), resolve Java, write/merge `options.txt`, spawn the
//!    process with piped output, pump stdout/stderr into
//!    `data/logs/{name}-client.log` and into a recent-output buffer, and
//!    report the process lifecycle via [`ClientEvent`]s.
//!
//! Offline ("legacy") authentication is used: the player name is the
//! sanitized installation name, the UUID is a deterministic v4-style UUID
//! derived from the name, and the access/client tokens are `0`.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use thiserror::Error;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc::UnboundedSender;

use super::client_install::{self, ClientInstaller, InstallOptions, InstallProgress, RuleContext};
use super::java::{self, JavaDownloadProgress, JavaError, JavaManager, JavaProgressFn};
use super::loader::{LoaderError, Loaders};
use super::mojang::{self, MojangClient, MojangError, VersionManifest};
use super::restore_point;
use crate::model::installation::{Installation, Player};
use crate::mods::catalog::loader_label;

/// Launcher brand passed to the game (`-Dminecraft.launcher.brand`).
pub const LAUNCHER_NAME: &str = "mc-manager";
/// JVM option for the directories native libraries are loaded from.
const LIBRARY_PATH_ARG: &str = "-Djava.library.path=";
/// Directory inside `data/natives` for [`LaunchContext::natives_work_dir`].
const NATIVES_WORK_DIR: &str = "unpacked";
/// Default resolution used when a version asks for
/// `${resolution_width}`/`${resolution_height}` (only reached when the
/// `has_custom_resolution` feature would be set).
pub const DEFAULT_RESOLUTION: (u32, u32) = (1280, 720);

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors produced while preparing or starting a client launch.
#[derive(Debug, Error)]
pub enum LauncherError {
    /// The version could not be loaded (manifest, network or cache).
    #[error("Minecraft version {version} is not available: {source}")]
    Version {
        version: String,
        #[source]
        source: MojangError,
    },
    /// The client files could not be installed.
    #[error("client files could not be installed: {0}")]
    Install(#[from] super::client_install::ClientInstallError),
    /// No suitable Java runtime could be found.
    #[error("java: {0}")]
    Java(#[from] JavaError),
    /// The installation's worlds are being copied.
    #[error("'{0}' is being changed; try again when that is finished")]
    Busy(String),
    /// The mod loader could not be installed.
    #[error("mod loader: {0}")]
    Loader(#[from] LoaderError),
    /// The version JSON contains neither `arguments` nor
    /// `minecraftArguments` (nothing to build a command line from).
    #[error("the version JSON has no usable argument lists: {0}")]
    InvalidArguments(String),
    /// An argument references a `${variable}` the launcher does not know.
    #[error("unknown launch variable '${name}' in {arg}")]
    UnknownVariable { name: String, arg: String },
    /// I/O failure (options.txt, log file, ...).
    #[error("I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// The game process could not be spawned.
    #[error("failed to start the game process: {0}")]
    Spawn(String),
    /// The spawned process lost its stdout/stderr handles.
    #[error("the client process has no readable output handles")]
    NoOutput,
}

// ---------------------------------------------------------------------------
// Launch plan
// ---------------------------------------------------------------------------

/// A fully resolved client launch: the exact command line to run.
///
/// The command is `java_path args...` executed with `cwd` as working
/// directory. `args` is the complete list — JVM options first, then the
/// game's main class, then the game arguments — so the plan can be joined
/// with spaces for display or logged verbatim.
#[derive(Debug, Clone)]
pub struct LaunchPlan {
    /// Path of the `java` executable to use.
    pub java_path: PathBuf,
    /// Full argument vector (JVM args, main class, game args).
    pub args: Vec<String>,
    /// Working directory (the installation directory itself).
    pub cwd: PathBuf,
    /// Minimum Java major version the game requires.
    pub java_required: u32,
    /// Problems found while preparing the launch (e.g. a classpath entry
    /// still missing after the client install ran). A non-empty list means
    /// the game will very likely fail; the UI should surface these.
    pub warnings: Vec<String>,
}

/// Everything that varies per launch (per installation / per user) and is
/// substituted into the version JSON's argument templates.
#[derive(Debug, Clone)]
pub struct LaunchContext {
    /// The installation directory; the game writes its own files here.
    pub game_dir: PathBuf,
    /// Shared asset store (`data/assets`).
    pub assets_root: PathBuf,
    /// Offline player name (sanitized installation name).
    pub player_name: String,
    /// Deterministic v4-style offline UUID for the installation.
    pub uuid: String,
    /// The `-Xmx` argument (ignored when the version JSON already sets one).
    pub max_heap_arg: String,
    /// Classpath entries (library jars + client jar), in order.
    pub classpath: Vec<PathBuf>,
    /// Extracted natives directories (one per native artifact), all put on
    /// `-Djava.library.path`.
    pub natives: Vec<PathBuf>,
    /// The one directory for `${natives_directory}`, where JNA, LWJGL and
    /// Netty unpack libraries while the game runs. Never a list: Windows
    /// cannot create a path with `;` and `C:` inside.
    pub natives_work_dir: PathBuf,
    /// Root of the libraries a mod loader looks up itself
    /// (`${library_directory}`).
    pub libraries_dir: PathBuf,
    /// OS/feature context for rule evaluation in the argument lists.
    pub rules: RuleContext,
    /// Value for `${version_type}` (normally the version's kind).
    pub version_type: String,
}

// ---------------------------------------------------------------------------
// Offline identity
// ---------------------------------------------------------------------------

/// Who `installation` is played as: the chosen player, else one made up from
/// its name.
pub fn player_of(installation: &Installation) -> Player {
    installation.player.clone().unwrap_or_else(|| Player {
        name: offline_player_name(&installation.name),
        uuid: offline_uuid(&installation.name),
    })
}

/// Derive an offline player name from the installation name.
///
/// Minecraft usernames allow 3-16 characters of `[A-Za-z0-9_]`. Invalid
/// characters (spaces, dashes, ...) become `_`; the result is truncated to
/// 16 characters; a result shorter than 3 characters is padded with `01`;
/// an empty result falls back to `"Player"`.
pub fn offline_player_name(name: &str) -> String {
    let sanitized: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let truncated: String = sanitized.chars().take(16).collect();
    // A name made only of invalid characters becomes only underscores —
    // treat it as empty rather than launching as "____".
    if !truncated.chars().any(|c| c.is_ascii_alphanumeric()) {
        return "Player".to_string();
    }
    if truncated.len() < 3 {
        format!("{truncated}01")
    } else {
        truncated
    }
}

/// Derive a *deterministic* v4-style UUID from the installation name.
///
/// SHA-256 of the name provides the 16 bytes; the version nibble is forced
/// to `4` and the variant to RFC 4122's `10xx`, so the result looks like a
/// random v4 UUID but is stable across launches and machines — the same
/// installation always gets the same (fake) identity.
pub fn offline_uuid(name: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(name.as_bytes());
    let mut b = [0u8; 16];
    b.copy_from_slice(&digest[..16]);
    b[6] = (b[6] & 0x0F) | 0x40; // version 4
    b[8] = (b[8] & 0x3F) | 0x80; // variant 10
    let h = |i: usize| format!("{:02x}", b[i]);
    format!(
        "{}{}{}{}-{}{}-{}{}-{}{}-{}{}{}{}{}{}",
        h(0),
        h(1),
        h(2),
        h(3),
        h(4),
        h(5),
        h(6),
        h(7),
        h(8),
        h(9),
        h(10),
        h(11),
        h(12),
        h(13),
        h(14),
        h(15)
    )
}

// ---------------------------------------------------------------------------
// Classpath / natives
// ---------------------------------------------------------------------------

/// Path separator used to join classpath / `java.library.path` entries.
pub fn classpath_separator() -> &'static str {
    if cfg!(windows) {
        ";"
    } else {
        ":"
    }
}

/// Join paths with the platform classpath separator.
pub fn join_paths(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(classpath_separator())
}

/// The classpath for a version: every rule-applicable library jar (native
/// archives excluded) at its maven path under `data/libraries`, followed by
/// the client jar.
pub fn build_classpath(
    version: &VersionManifest,
    data_dir: &Path,
    rules: &RuleContext,
) -> Vec<PathBuf> {
    let mut classpath = Vec::new();
    for library in &version.libraries {
        if !client_install::evaluate_rules(library.rules.as_ref(), rules) {
            continue;
        }
        // Compliance-level-1 native archives (`...:natives-linux`) are
        // extracted for `java.library.path`, not loaded on the classpath.
        if client_install::native_plan_from_entry(library).is_some() {
            continue;
        }
        match mojang::library_artifact_rel_path(library) {
            Ok(rel) => classpath.push(data_dir.join(mojang::LIBRARIES_DIR).join(rel)),
            Err(err) => {
                tracing::warn!(
                    library = %library.name,
                    error = %err,
                    "skipping library with unresolvable artifact path"
                );
            }
        }
    }
    // The client jar last (its main class is launched from it).
    classpath.push(
        data_dir
            .join(mojang::LIBRARIES_DIR)
            .join(client_install::client_jar_rel_path(&version.id)),
    );
    classpath
}

/// Which of the given paths do not exist on disk yet.
pub fn missing_files(paths: &[PathBuf]) -> Vec<PathBuf> {
    paths.iter().filter(|p| !p.exists()).cloned().collect()
}

// ---------------------------------------------------------------------------
// Argument building (pure)
// ---------------------------------------------------------------------------

fn variable_re() -> &'static regex::Regex {
    static RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}").unwrap());
    &RE
}

/// The full set of `${...}` variables the launcher substitutes.
fn build_substitutions(version: &VersionManifest, ctx: &LaunchContext) -> BTreeMap<String, String> {
    let mut v = BTreeMap::new();
    v.insert("auth_player_name".into(), ctx.player_name.clone());
    v.insert("version_name".into(), version.id.clone());
    v.insert("game_directory".into(), ctx.game_dir.display().to_string());
    v.insert("assets_root".into(), ctx.assets_root.display().to_string());
    v.insert("assets_index_name".into(), version.asset_index.id.clone());
    v.insert("game_assets".into(), version.assets.clone());
    v.insert("auth_uuid".into(), ctx.uuid.clone());
    v.insert("auth_access_token".into(), "0".into());
    v.insert("auth_client_token".into(), "0".into());
    v.insert("clientid".into(), "0".into());
    v.insert("auth_xuid".into(), "0".into());
    v.insert("user_type".into(), "legacy".into());
    v.insert("version_type".into(), ctx.version_type.clone());
    v.insert("resolution_width".into(), DEFAULT_RESOLUTION.0.to_string());
    v.insert("resolution_height".into(), DEFAULT_RESOLUTION.1.to_string());
    v.insert("classpath".into(), join_paths(&ctx.classpath));
    v.insert(
        "natives_directory".into(),
        ctx.natives_work_dir.display().to_string(),
    );
    v.insert(
        "library_directory".into(),
        ctx.libraries_dir.display().to_string(),
    );
    v.insert("classpath_separator".into(), classpath_separator().into());
    v.insert("launcher_name".into(), LAUNCHER_NAME.into());
    v.insert("launcher_version".into(), env!("CARGO_PKG_VERSION").into());
    // Quick-play placeholders: the corresponding rule features are off, so
    // these are normally never substituted, but the variables must exist.
    v.insert("quickPlayPath".into(), String::new());
    v.insert("quickPlaySingleplayer".into(), String::new());
    v.insert("quickPlayMultiplayer".into(), String::new());
    v.insert("quickPlayRealms".into(), String::new());
    v
}

/// Replace every `${variable}` in `text`; fails on an unknown variable
/// rather than leaking a literal `${...}` into the command line.
fn substitute(text: &str, vars: &BTreeMap<String, String>) -> Result<String, LauncherError> {
    let re = variable_re();
    for caps in re.captures_iter(text) {
        let name = &caps[1];
        if !vars.contains_key(name) {
            return Err(LauncherError::UnknownVariable {
                name: name.to_string(),
                arg: text.to_string(),
            });
        }
    }
    Ok(re
        .replace_all(text, |caps: &regex::Captures| vars[&caps[1]].clone())
        .into_owned())
}

/// Expand one argument list entry (string or `{rules, value}` object) into
/// concrete, substituted strings.
fn expand_argument_entry(
    entry: &serde_json::Value,
    rules: &RuleContext,
    vars: &BTreeMap<String, String>,
) -> Result<Vec<String>, LauncherError> {
    match entry {
        serde_json::Value::String(s) => Ok(vec![substitute(s, vars)?]),
        serde_json::Value::Object(map) => {
            let rules_value = map.get("rules").ok_or_else(|| {
                LauncherError::InvalidArguments("argument object without rules".into())
            })?;
            let value = map.get("value").ok_or_else(|| {
                LauncherError::InvalidArguments("argument object without value".into())
            })?;
            if !client_install::evaluate_rules(Some(rules_value), rules) {
                return Ok(Vec::new());
            }
            match value {
                serde_json::Value::String(s) => Ok(vec![substitute(s, vars)?]),
                serde_json::Value::Array(items) => {
                    let mut out = Vec::new();
                    for item in items {
                        let s = item.as_str().ok_or_else(|| {
                            LauncherError::InvalidArguments(
                                "argument value list contains a non-string".into(),
                            )
                        })?;
                        out.push(substitute(s, vars)?);
                    }
                    Ok(out)
                }
                other => Err(LauncherError::InvalidArguments(format!(
                    "argument value has unsupported type: {other}"
                ))),
            }
        }
        other => {
            tracing::warn!(?other, "skipping malformed argument entry");
            Ok(Vec::new())
        }
    }
}

fn expand_argument_list(
    list: Option<&serde_json::Value>,
    rules: &RuleContext,
    vars: &BTreeMap<String, String>,
) -> Result<Vec<String>, LauncherError> {
    let Some(list) = list else {
        return Ok(Vec::new());
    };
    let items = list.as_array().ok_or_else(|| {
        LauncherError::InvalidArguments("argument list is not a JSON array".into())
    })?;
    let mut out = Vec::new();
    for entry in items {
        out.extend(expand_argument_entry(entry, rules, vars)?);
    }
    Ok(out)
}

/// Build the JVM arguments and the game arguments for a version.
///
/// For 1.13+ (the `arguments` object with `jvm`/`game` lists) the lists are
/// expanded with rule evaluation and variable substitution, and a
/// `-Xmx` argument is prepended when the version does not set one
/// itself. For pre-1.13 (`minecraftArguments` string) a conventional JVM
/// argument list is synthesized.
///
/// The returned tuple does **not** include the main class; the launcher
/// inserts `version.main_class` between the two lists.
pub fn build_arguments(
    version: &VersionManifest,
    ctx: &LaunchContext,
) -> Result<(Vec<String>, Vec<String>), LauncherError> {
    let vars = build_substitutions(version, ctx);

    // 1.13+ argument lists.
    if let Some(obj) = version.arguments.as_object() {
        if obj.contains_key("game") || obj.contains_key("jvm") {
            let mut jvm = expand_argument_list(obj.get("jvm"), &ctx.rules, &vars)?;
            // The only option that takes a list of directories.
            for arg in &mut jvm {
                if let Some(path) = arg.strip_prefix(LIBRARY_PATH_ARG) {
                    let mut dirs = ctx.natives.clone();
                    dirs.push(PathBuf::from(path));
                    *arg = format!("{LIBRARY_PATH_ARG}{}", join_paths(&dirs));
                }
            }
            if !jvm.iter().any(|a| a.starts_with("-Xmx")) {
                jvm.insert(0, ctx.max_heap_arg.clone());
            }
            let game = expand_argument_list(obj.get("game"), &ctx.rules, &vars)?;
            return Ok((jvm, game));
        }
    }

    // Pre-1.13: a single `minecraftArguments` string.
    let mc_arguments = version.minecraft_arguments.as_ref().ok_or_else(|| {
        LauncherError::InvalidArguments(
            "no `arguments` (1.13+) and no `minecraftArguments` (pre-1.13)".into(),
        )
    })?;
    let jvm = vec![
        ctx.max_heap_arg.clone(),
        format!("{LIBRARY_PATH_ARG}{}", join_paths(&ctx.natives)),
        "-cp".into(),
        join_paths(&ctx.classpath),
    ];
    let mut game = Vec::new();
    for word in mc_arguments.split_whitespace() {
        game.push(substitute(word, &vars)?);
    }
    Ok((jvm, game))
}

// ---------------------------------------------------------------------------
// options.txt
// ---------------------------------------------------------------------------

/// Keys that are guaranteed to exist in `options.txt`, with their defaults.
const OPTIONS_DEFAULTS: [(&str, &str); 2] = [("last_server", ""), ("gamemode", "Survival")];

/// Write/merge `options.txt` in the game directory on first launch.
///
/// - file missing → create it with the defaults (`last_server:` empty and
///   `gamemode:Survival`);
/// - file present → keep every existing line (user choices win) and append
///   only the default keys that are absent.
///
/// Existing values are never overwritten. The file is written atomically.
pub fn ensure_options_txt(game_dir: &Path) -> std::io::Result<()> {
    let path = game_dir.join("options.txt");
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let mut lines: Vec<String> = existing.lines().map(|l| l.to_string()).collect();
    let mut changed = false;
    for (key, value) in OPTIONS_DEFAULTS {
        let present = lines
            .iter()
            .any(|line| line.split_once(':').is_some_and(|(k, _)| k == key));
        if !present {
            lines.push(format!("{key}:{value}"));
            changed = true;
        }
    }
    if !changed {
        return Ok(());
    }
    let text = lines.join("\n") + "\n";
    let tmp = path.with_file_name(format!("options.txt.tmp.{}", std::process::id()));
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &path)
}

// ---------------------------------------------------------------------------
// Command construction
// ---------------------------------------------------------------------------

/// Build the full launch plan for an installation.
///
/// - loads the version JSON (cached or fetched),
/// - builds the classpath and ensures every listed file exists — running
///   the client installer when anything is missing (reporting files that
///   are still missing afterwards in [`LaunchPlan::warnings`]),
/// - resolves a Java runtime via [`JavaManager::find_java`] (which may
///   download a Temurin JDK when auto-download is enabled),
/// - builds the argument lists with offline authentication.
pub async fn build_launch_command(
    data_dir: &Path,
    installation: &Installation,
) -> Result<LaunchPlan, LauncherError> {
    build_launch_command_inner(data_dir, installation, |_| {}, None).await
}

/// Like [`build_launch_command`], but reports client-install progress
/// (only used when files are actually missing).
pub async fn build_launch_command_with_progress(
    data_dir: &Path,
    installation: &Installation,
    on_progress: impl FnMut(InstallProgress) + Send + 'static,
) -> Result<LaunchPlan, LauncherError> {
    build_launch_command_inner(data_dir, installation, on_progress, None).await
}

/// Call a progress callback shared by several install steps.
fn report(callback: &Mutex<impl FnMut(InstallProgress)>, progress: InstallProgress) {
    (callback.lock().unwrap_or_else(|e| e.into_inner()))(progress);
}

async fn build_launch_command_inner(
    data_dir: &Path,
    installation: &Installation,
    on_progress: impl FnMut(InstallProgress) + Send + 'static,
    java_progress: Option<Arc<JavaProgressFn>>,
) -> Result<LaunchPlan, LauncherError> {
    if restore_point::is_locked(data_dir, &installation.name) {
        return Err(LauncherError::Busy(installation.name.clone()));
    }

    // 1. Version JSON (cache first; the wizard already fetched it).
    let client = MojangClient::new(data_dir);
    let mut version = client
        .version(&installation.mc_version, false)
        .await
        .map_err(|source| LauncherError::Version {
            version: installation.mc_version.clone(),
            source,
        })?;
    let java_required = java::required_major_for(&version.java_version);

    // 2. Game dir (self-contained installation directory).
    let game_dir = installation.dir(data_dir);
    if let Err(err) = std::fs::create_dir_all(&game_dir) {
        return Err(LauncherError::Io {
            path: game_dir.clone(),
            source: err,
        });
    }

    // 3. Classpath and native libraries.
    let rules = RuleContext::current();
    let mut classpath = build_classpath(&version, data_dir, &rules);
    let natives = client_install::native_dirs(&version, data_dir, &rules);
    let required = [classpath.as_slice(), natives.as_slice()].concat();
    let natives_work_dir = data_dir
        .join(client_install::NATIVES_DIR)
        .join(NATIVES_WORK_DIR);
    if let Err(source) = std::fs::create_dir_all(&natives_work_dir) {
        return Err(LauncherError::Io {
            path: natives_work_dir,
            source,
        });
    }

    let on_progress = Arc::new(Mutex::new(on_progress));

    // 4. Ensure all of them exist (install when missing).
    let missing = missing_files(&required);
    if !missing.is_empty() {
        tracing::info!(
            version = %version.id,
            missing = missing.len(),
            "client files missing; running the client installer"
        );
        let install_progress = Arc::clone(&on_progress);
        let mut options = InstallOptions {
            progress: Some(Box::new(move |progress| {
                report(&install_progress, progress);
            })),
            ..Default::default()
        };
        ClientInstaller::for_data_dir(data_dir)
            .install(&version.id, &mut options)
            .await?;
    }
    let warnings = missing_files(&required)
        .into_iter()
        .map(|p| format!("client file still missing after install: {}", p.display()))
        .collect::<Vec<_>>();

    // 5. The client reads the asset index document from
    //    `{assets_root}/indexes/{id}.json` at startup; the installer
    //    downloads the asset *objects* but not the document, so make sure
    //    it is present (the parsed cache is enough — no refetch needed).
    let assets_root = data_dir.join(mojang::ASSETS_DIR);
    let index_file = assets_root
        .join("indexes")
        .join(format!("{}.json", version.asset_index.id));
    if !index_file.exists() {
        let index = client
            .asset_index(&version.asset_index, false)
            .await
            .map_err(|source| LauncherError::Version {
                version: version.id.clone(),
                source,
            })?;
        if let Some(parent) = index_file.parent() {
            if let Err(err) = std::fs::create_dir_all(parent) {
                return Err(LauncherError::Io {
                    path: parent.to_path_buf(),
                    source: err,
                });
            }
        }
        let text = serde_json::to_string(&index).map_err(|source| LauncherError::Io {
            path: index_file.clone(),
            source: std::io::Error::other(source),
        })?;
        if let Err(err) = std::fs::write(&index_file, text) {
            return Err(LauncherError::Io {
                path: index_file,
                source: err,
            });
        }
    }

    // 6. Java runtime (the shared managed runtime; downloaded on first use).
    let java_path = JavaManager::new(data_dir)
        .find_java_with_progress(java_required, java_progress.as_deref())
        .await?;

    // 7. The mod loader, installed on first use.
    let mut libraries_dir = data_dir.join(mojang::LIBRARIES_DIR);
    if let Some(kind) = installation.active_loader() {
        report(
            &on_progress,
            InstallProgress {
                files_done: 0,
                files_total: 1,
                current_name: Some(loader_label(kind).to_string()),
            },
        );
        let client = Loaders::new(data_dir)
            .ensure_client(installation, &java_path)
            .await?;
        let client_jar = client_install::client_jar_rel_path(&version.id);
        let client_jar = client_jar.rsplit('/').next().unwrap_or(&client_jar);
        client.apply_to(&mut version, client_jar)?;
        classpath = client.classpath()?;
        classpath.extend(build_classpath(&version, data_dir, &rules));
        libraries_dir = client.libraries_dir;
    }

    // 8. Argument lists with offline identity.
    let player = player_of(installation);
    let ctx = LaunchContext {
        game_dir: game_dir.clone(),
        assets_root,
        player_name: player.name,
        uuid: player.uuid,
        max_heap_arg: installation.max_heap_arg(),
        classpath,
        natives,
        natives_work_dir,
        libraries_dir,
        rules,
        version_type: version.kind.clone(),
    };
    let (jvm, game) = build_arguments(&version, &ctx)?;
    let mut args = jvm;
    args.push(version.main_class.clone());
    args.extend(game);

    tracing::info!(
        version = %version.id,
        installation = %installation.name,
        java = %java_path.display(),
        required = java_required,
        args = args.len(),
        warnings = warnings.len(),
        "launch plan ready"
    );
    Ok(LaunchPlan {
        java_path,
        args,
        cwd: game_dir,
        java_required,
        warnings,
    })
}

// ---------------------------------------------------------------------------
// Running the client
// ---------------------------------------------------------------------------

/// Which stream a client output line came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientStream {
    Stdout,
    Stderr,
}

/// Lifecycle events of a Play launch, delivered over an unbounded channel
/// to the UI (see [`run_client`]).
#[derive(Debug, Clone)]
pub enum ClientEvent {
    /// Client-file install/verification progress (only when files were
    /// missing).
    Progress {
        done: u64,
        total: u64,
        current: Option<String>,
    },
    /// The Java runtime for this version is being downloaded (first use of
    /// that Java major; shared by every installation needing it).
    JavaDownload {
        major: u32,
        downloaded: u64,
        total: u64,
        extracting: bool,
    },
    /// Everything is ready (files installed, Java found); about to spawn.
    Ready {
        java: PathBuf,
        java_required: u32,
        log: PathBuf,
    },
    /// The game process was spawned (`pid` is `None` when the platform
    /// cannot report it).
    Started { pid: Option<u32> },
    /// One output line from the game.
    Line { stream: ClientStream, text: String },
    /// A launcher notice (e.g. a missing-file warning) for the output view.
    Notice { text: String },
    /// The game process exited.
    Exited { code: Option<i32> },
    /// The launch failed (before the process started, or its output
    /// handles were lost).
    Failed { message: String },
}

/// Log file for a client launch: `data/logs/{name}-client.log`.
pub fn client_log_path(data_dir: &Path, installation_name: &str) -> PathBuf {
    data_dir
        .join("logs")
        .join(format!("{installation_name}-client.log"))
}

/// Spawn the game process from a plan, appending a session header to the
/// log file. stdout and stderr are piped for pumping.
pub fn spawn_client(
    plan: &LaunchPlan,
    log_path: &Path,
) -> Result<tokio::process::Child, LauncherError> {
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| LauncherError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .map_err(|source| LauncherError::Io {
            path: log_path.to_path_buf(),
            source,
        })?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let _ = writeln!(log, "\n=== mc-manager launch (t={now}) ===");
    let command = format!("{} {}", plan.java_path.display(), plan.args.join(" "));
    let _ = writeln!(log, "cwd: {}", plan.cwd.display());
    let _ = writeln!(log, "{command}");
    let _ = log.flush();

    let mut command = tokio::process::Command::new(&plan.java_path);
    // No console window next to the game on Windows (output is piped).
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let child = command
        .args(&plan.args)
        .current_dir(&plan.cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|err| LauncherError::Spawn(format!("{}: {err}", plan.java_path.display())))?;
    Ok(child)
}

/// Spawn the game and pump its output until it exits.
///
/// Every stdout/stderr line is appended to `log_path` and sent as a
/// [`ClientEvent::Line`]; [`ClientEvent::Started`] is sent after spawning
/// and [`ClientEvent::Exited`] after the process ends. Returns the exit
/// code (the `Exited` event has already been sent).
pub async fn run_client_process(
    plan: &LaunchPlan,
    log_path: &Path,
    tx: UnboundedSender<ClientEvent>,
) -> Result<Option<i32>, LauncherError> {
    let child = spawn_client(plan, log_path)?;
    pump_client(child, log_path, tx).await
}

/// Pump a spawned child's output into the log file and the event stream
/// until the process exits. Returns the exit code and sends
/// [`ClientEvent::Started`] / [`ClientEvent::Exited`] along the way.
pub async fn pump_client(
    mut child: tokio::process::Child,
    log_path: &Path,
    tx: UnboundedSender<ClientEvent>,
) -> Result<Option<i32>, LauncherError> {
    let pid = child.id();
    let _ = tx.send(ClientEvent::Started { pid });

    let stdout = child.stdout.take().ok_or(LauncherError::NoOutput)?;
    let stderr = child.stderr.take().ok_or(LauncherError::NoOutput)?;

    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .map_err(|source| LauncherError::Io {
            path: log_path.to_path_buf(),
            source,
        })?;

    let mut out = BufReader::new(stdout);
    let mut err = BufReader::new(stderr);
    let mut out_open = true;
    let mut err_open = true;
    let mut out_buf = String::new();
    let mut err_buf = String::new();

    // `read_line` returns a full line (trailing newline included) or, at
    // EOF, the remaining partial line (or 0 bytes when the stream is
    // empty). `true` = keep reading, `false` = this stream is done.
    macro_rules! handle_read {
        ($result:expr, $stream:expr, $buf:expr) => {{
            match $result {
                Ok(0) => false,
                Ok(_) => {
                    let had_newline = $buf.ends_with('\n');
                    let text = $buf.trim_end_matches(['\n', '\r']).to_string();
                    $buf.clear();
                    let _ = writeln!(log, "{text}");
                    let _ = log.flush();
                    let _ = tx.send(ClientEvent::Line {
                        stream: $stream,
                        text,
                    });
                    had_newline
                }
                Err(read_err) => {
                    tracing::warn!(?read_err, stream = ?$stream, "client output stream read failed");
                    false
                }
            }
        }};
    }

    while out_open || err_open {
        if out_open && err_open {
            tokio::select! {
                r = out.read_line(&mut out_buf) => {
                    out_open = handle_read!(r, ClientStream::Stdout, out_buf);
                }
                r = err.read_line(&mut err_buf) => {
                    err_open = handle_read!(r, ClientStream::Stderr, err_buf);
                }
            }
        } else if out_open {
            let r = out.read_line(&mut out_buf).await;
            out_open = handle_read!(r, ClientStream::Stdout, out_buf);
        } else {
            let r = err.read_line(&mut err_buf).await;
            err_open = handle_read!(r, ClientStream::Stderr, err_buf);
        }
    }

    let code = match child.wait().await {
        Ok(status) => status.code(),
        Err(wait_err) => {
            tracing::warn!(?wait_err, "waiting for the client process failed");
            None
        }
    };
    let _ = tx.send(ClientEvent::Exited { code });
    Ok(code)
}

/// The full Play flow for one installation, meant to run on the shared
/// tokio runtime (the UI keeps the receiver end).
///
/// Ensures the client files (reporting progress), resolves Java, merges
/// `options.txt`, spawns the game and pumps its output into the log file
/// and the event stream. On failure a single [`ClientEvent::Failed`] is
/// sent and the function returns.
pub async fn run_client(
    data_dir: PathBuf,
    installation: Installation,
    tx: UnboundedSender<ClientEvent>,
) {
    let name = installation.name.clone();
    let progress_tx = tx.clone();

    let java_tx = tx.clone();
    let java_progress: Arc<JavaProgressFn> = Arc::new(move |p: JavaDownloadProgress| {
        let _ = java_tx.send(ClientEvent::JavaDownload {
            major: p.major,
            downloaded: p.downloaded,
            total: p.total,
            extracting: p.extracting,
        });
    });
    let plan = match build_launch_command_inner(
        &data_dir,
        &installation,
        move |p| {
            let _ = progress_tx.send(ClientEvent::Progress {
                done: p.files_done,
                total: p.files_total,
                current: p.current_name.clone(),
            });
        },
        Some(java_progress),
    )
    .await
    {
        Ok(plan) => plan,
        Err(err) => {
            let _ = tx.send(ClientEvent::Failed {
                message: format!("Cannot prepare \"{name}\" for launch: {err}"),
            });
            return;
        }
    };
    for warning in &plan.warnings {
        let _ = tx.send(ClientEvent::Notice {
            text: warning.clone(),
        });
    }
    let game_dir = installation.dir(&data_dir);
    if let Err(err) = ensure_options_txt(&game_dir) {
        let _ = tx.send(ClientEvent::Notice {
            text: format!("Could not write options.txt: {err}"),
        });
    }
    let log = client_log_path(&data_dir, &name);
    let _ = tx.send(ClientEvent::Ready {
        java: plan.java_path.clone(),
        java_required: plan.java_required,
        log: log.clone(),
    });
    if let Err(err) = run_client_process(&plan, &log, tx.clone()).await {
        let _ = tx.send(ClientEvent::Failed {
            message: format!("Minecraft process could not be started: {err}"),
        });
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::Digest;

    fn fixture_path(name: &str) -> PathBuf {
        PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/mojang/"
        ))
        .join(name)
    }

    fn fixture_1_21_11() -> VersionManifest {
        let text = std::fs::read_to_string(fixture_path("1.21.11.json")).unwrap();
        serde_json::from_str(&text).expect("fixture 1.21.11.json parses")
    }

    /// Deterministic rule context: linux x86_64, no features.
    fn linux_rules() -> RuleContext {
        RuleContext {
            os_name: "linux".into(),
            os_arch: "x86_64".into(),
            os_version: String::new(),
            features: Default::default(),
        }
    }

    fn test_ctx() -> LaunchContext {
        LaunchContext {
            game_dir: PathBuf::from("/data/installations/My Inst"),
            assets_root: PathBuf::from("/data/assets"),
            player_name: "My_Minecraft".into(),
            uuid: "01234567-89ab-4cde-8f01-23456789abcd".into(),
            max_heap_arg: "-Xmx2G".into(),
            classpath: vec![
                PathBuf::from("/data/libraries/com/mojang/authlib/6.0.44/authlib-6.0.44.jar"),
                PathBuf::from(
                    "/data/libraries/net/minecraft/minecraft/1.21.11/minecraft-1.21.11-client.jar",
                ),
            ],
            natives: vec![
                PathBuf::from("/data/natives/aaa"),
                PathBuf::from("/data/natives/bbb"),
            ],
            natives_work_dir: PathBuf::from("/data/natives/unpacked"),
            libraries_dir: PathBuf::from("/data/libraries"),
            rules: linux_rules(),
            version_type: "release".into(),
        }
    }

    fn full_args(version: &VersionManifest, ctx: &LaunchContext) -> Vec<String> {
        let (jvm, game) = build_arguments(version, ctx).unwrap();
        let mut args = jvm;
        args.push(version.main_class.clone());
        args.extend(game);
        args
    }

    // -- offline identity ---------------------------------------------------

    #[test]
    fn offline_player_name_sanitizes_and_bounds() {
        assert_eq!(offline_player_name("My Minecraft"), "My_Minecraft");
        assert_eq!(offline_player_name("Steve"), "Steve");
        assert_eq!(offline_player_name("a-b_c"), "a_b_c");
        assert_eq!(offline_player_name(""), "Player");
        assert_eq!(offline_player_name("   "), "Player");
        assert_eq!(offline_player_name("!!"), "Player");
        // short names are padded to the 3-char minimum
        assert_eq!(offline_player_name("A"), "A01");
        assert_eq!(offline_player_name("ab"), "ab01");
        // long names are truncated to 16
        assert_eq!(offline_player_name("abcdefghijklmnopq"), "abcdefghijklmnop");
        assert_eq!(
            offline_player_name("abcdefghijklmnopq"),
            offline_player_name("abcdefghijklmnop")
        );
    }

    #[test]
    fn offline_uuid_is_deterministic_and_v4_shaped() {
        let a = offline_uuid("My Minecraft");
        let b = offline_uuid("My Minecraft");
        let c = offline_uuid("Other");
        assert_eq!(a, b, "same name -> same uuid");
        assert_ne!(a, c, "different names -> different uuids");
        assert_eq!(a.len(), 36);
        assert_eq!(a.chars().filter(|ch| *ch == '-').count(), 4);
        // version nibble == 4, variant nibble in 8..=b
        assert_eq!(&a[14..15], "4");
        assert!(matches!(&a[19..20], "8" | "9" | "a" | "b"));
        assert!(a.bytes().all(|ch| ch.is_ascii_hexdigit() || ch == b'-'));
        // known vector: sha256("abc") first 16 bytes, v4/variant bits forced
        let expected = offline_uuid("abc");
        let digest = sha2::Sha256::digest(b"abc");
        assert_eq!(&expected[..8], &hex(&digest[0..4]));
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    // -- argument building on the 1.21.11 fixture ---------------------------

    #[test]
    fn fixture_1_21_11_builds_the_expected_command() {
        let version = fixture_1_21_11();
        let ctx = test_ctx();
        let args = full_args(&version, &ctx);
        let joined = args.join(" ");

        // Game directory of the installation.
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--gameDir" && w[1] == "/data/installations/My Inst"),
            "game dir in args: {joined}"
        );
        // Correct asset index name (the fixture's index id is "29").
        assert!(
            args.windows(2).any(|w| w == ["--assetIndex", "29"]),
            "asset index 29: {joined}"
        );
        // Main class.
        assert!(args.contains(&"net.minecraft.client.main.Main".to_string()));
        // Default 2G memory.
        assert!(args.contains(&"-Xmx2G".to_string()));
        // Offline identity values.
        assert!(args.windows(2).any(|w| w == ["--username", "My_Minecraft"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--uuid", "01234567-89ab-4cde-8f01-23456789abcd"]));
        assert!(args.windows(2).any(|w| w == ["--accessToken", "0"]));
        assert!(args.windows(2).any(|w| w == ["--version", "1.21.11"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--assetsDir", "/data/assets"]));

        // Natives directories on java.library.path (linux separator `:`).
        let libpath = args
            .iter()
            .find(|a| a.starts_with("-Djava.library.path="))
            .expect("-Djava.library.path present");
        assert_eq!(
            libpath,
            "-Djava.library.path=/data/natives/aaa:/data/natives/bbb:/data/natives/unpacked"
        );
        // Everything else takes one directory; a list stops JNA on Windows.
        for option in [
            "jna.tmpdir",
            "org.lwjgl.system.SharedLibraryExtractPath",
            "io.netty.native.workdir",
        ] {
            let expected = format!("-D{option}=/data/natives/unpacked");
            assert!(args.contains(&expected), "{expected} in {joined}");
        }

        // Classpath: both entries, `-cp` before it.
        let cp_idx = args.iter().position(|a| a == "-cp").expect("-cp present");
        assert_eq!(
            &args[cp_idx + 1],
            "/data/libraries/com/mojang/authlib/6.0.44/authlib-6.0.44.jar:/data/libraries/net/minecraft/minecraft/1.21.11/minecraft-1.21.11-client.jar"
        );

        // Substitution is applied to EVERY argument: no leftover variables.
        for arg in &args {
            assert!(!arg.contains('{'), "unsubstituted variable in: {arg}");
        }

        // Rule-gated blocks are excluded (no demo, no custom resolution,
        // no quick play, no osx/windows-only jvm args on linux).
        assert!(!args.iter().any(|a| a == "--demo"));
        assert!(!args.iter().any(|a| a == "--width" || a == "--height"));
        assert!(!args.iter().any(|a| a.contains("quickPlay")));
        assert!(!args.iter().any(|a| a.contains("XstartOnFirstThread")));
        assert!(!args.iter().any(|a| a.contains("HeapDumpPath")));
        assert!(!args.iter().any(|a| a == "-Xss1M"));

        // Launcher brand markers.
        assert!(args.contains(&"-Dminecraft.launcher.brand=mc-manager".to_string()));
    }

    #[test]
    fn fixture_main_class_sits_between_jvm_and_game_args() {
        let version = fixture_1_21_11();
        let ctx = test_ctx();
        let (jvm, game) = build_arguments(&version, &ctx).unwrap();
        let main = "net.minecraft.client.main.Main";
        assert!(
            !jvm.contains(&main.to_string()),
            "main class not in jvm list"
        );
        assert!(
            !game.contains(&main.to_string()),
            "main class not in game list"
        );
        // The jvm list ends with `-cp <classpath>`; the game list starts with --username.
        assert_eq!(jvm[jvm.len() - 2], "-cp");
        assert_eq!(game[0], "--username");
    }

    #[test]
    fn unknown_variable_is_rejected_not_escaped() {
        let version = fixture_1_21_11();
        let mut ctx = test_ctx();
        // Force a custom-resolution rule block to run by enabling the feature.
        ctx.rules = ctx.rules.clone().with_feature("has_custom_resolution");
        // Drop the resolution variables by substituting through the raw map.
        let vars = build_substitutions(&version, &ctx);
        let mut vars = vars;
        vars.remove("resolution_width");
        let text = "--width ${resolution_width}";
        let err = substitute(text, &vars).unwrap_err();
        match err {
            LauncherError::UnknownVariable { name, arg } => {
                assert_eq!(name, "resolution_width");
                assert_eq!(arg, text);
            }
            other => panic!("expected UnknownVariable, got {other:?}"),
        }
        // With the variables present, the enabled rule block expands.
        let args = full_args(&version, &ctx);
        let pos = args
            .iter()
            .position(|a| a == "--width")
            .expect("--width expanded");
        assert_eq!(&args[pos + 1], "1280");
        assert_eq!(&args[pos + 2], "--height");
        assert_eq!(&args[pos + 3], "720");
    }

    #[test]
    fn version_json_without_any_arguments_fails() {
        let version: VersionManifest = serde_json::from_value(serde_json::json!({
            "id": "broken", "type": "release", "assets": "29",
            "assetIndex": {"id": "29", "sha1": "x", "size": 1, "url": "u"},
            "mainClass": "Main", "javaVersion": 8, "downloads": {},
            "releaseTime": "2013-01-01T00:00:00", "time": "2013-01-01T00:00:00"
        }))
        .unwrap();
        let ctx = test_ctx();
        let err = build_arguments(&version, &ctx).unwrap_err();
        assert!(matches!(err, LauncherError::InvalidArguments(_)));
    }

    /// Minecraft 26.2 and later add a subdirectory per library.
    #[test]
    fn natives_subdirectories_stay_single_paths() {
        let mut version = fixture_1_21_11();
        version.arguments = serde_json::json!({"game": [], "jvm": [
            "-Djava.library.path=${natives_directory}/java",
            "-Djna.tmpdir=${natives_directory}/jna"
        ]});
        let (jvm, _) = build_arguments(&version, &test_ctx()).unwrap();
        assert_eq!(
            jvm[1..],
            [
                "-Djava.library.path=/data/natives/aaa:/data/natives/bbb:/data/natives/unpacked/java",
                "-Djna.tmpdir=/data/natives/unpacked/jna"
            ]
        );
    }

    // -- pre-1.13 minecraftArguments ------------------------------------------

    #[test]
    fn pre_1_13_minecraft_arguments_are_split_and_substituted() {
        let version: VersionManifest = serde_json::from_value(serde_json::json!({
            "id": "1.7.10", "type": "release", "assets": "legacy",
            "assetIndex": {"id": "legacy", "sha1": "x", "size": 1, "url": "u"},
            "mainClass": "net.minecraft.client.main.Main", "javaVersion": 8,
            "downloads": {},
            "releaseTime": "2013-10-25T00:00:00", "time": "2013-10-25T00:00:00",
            "minecraftArguments": "--username ${auth_player_name} --version ${version_name} --gameDir ${game_directory} --assetsDir ${assets_root} --uuid ${auth_uuid} --accessToken ${auth_access_token} --userType ${user_type}"
        }))
        .unwrap();
        let (jvm, game) = build_arguments(&version, &test_ctx()).unwrap();
        assert_eq!(jvm[0], "-Xmx2G");
        assert_eq!(
            jvm[1],
            "-Djava.library.path=/data/natives/aaa:/data/natives/bbb"
        );
        assert_eq!(jvm[jvm.len() - 2], "-cp");
        let expected = vec![
            "--username",
            "My_Minecraft",
            "--version",
            "1.7.10",
            "--gameDir",
            "/data/installations/My Inst",
            "--assetsDir",
            "/data/assets",
            "--uuid",
            "01234567-89ab-4cde-8f01-23456789abcd",
            "--accessToken",
            "0",
            "--userType",
            "legacy",
        ];
        assert_eq!(game, expected);
        for word in &game {
            assert!(!word.contains('{'));
        }
    }

    // -- classpath -------------------------------------------------------------

    #[test]
    fn classpath_includes_applicable_libraries_and_client_jar() {
        let version = fixture_1_21_11();
        let rules = linux_rules();
        let cp = build_classpath(&version, Path::new("/data"), &rules);
        let joined = cp
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>();

        // Client jar last, under the conventional maven path.
        assert_eq!(
            cp.last().unwrap(),
            Path::new(
                "/data/libraries/net/minecraft/minecraft/1.21.11/minecraft-1.21.11-client.jar"
            )
        );
        // A rule-applicable library is present.
        assert!(joined.contains(
            &"/data/libraries/at/yawk/lz4/lz4-java/1.8.1/lz4-java-1.8.1.jar".to_string()
        ));
        // The osx-only bridge is excluded on linux.
        assert!(!joined.iter().any(|p| p.contains("objc")));
    }

    #[test]
    fn classpath_excludes_natives_archive_entries() {
        let version: VersionManifest = serde_json::from_value(serde_json::json!({
            "id": "1.20.4", "type": "release", "assets": "30",
            "assetIndex": {"id": "30", "sha1": "x", "size": 1, "url": "u"},
            "mainClass": "Main", "javaVersion": 17, "downloads": {},
            "releaseTime": "2023-12-07T00:00:00", "time": "2023-12-07T00:00:00",
            "libraries": [
                {"name": "com.example:lib:1.0",
                 "downloads": {"artifact": {"path": "com/example/lib/1.0/lib-1.0.jar", "url": "u", "sha1": "x"}}},
                {"name": "org.lwjgl:lwjgl:3.3.3:natives-linux",
                 "downloads": {"artifact": {"path": "org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3-natives-linux.jar", "url": "u", "sha1": "x"}},
                 "rules": [{"action": "allow", "os": {"name": "linux"}}]}
            ]
        }))
        .unwrap();
        let cp = build_classpath(&version, Path::new("/data"), &linux_rules());
        let joined: Vec<String> = cp.iter().map(|p| p.display().to_string()).collect();
        assert!(joined.contains(&"/data/libraries/com/example/lib/1.0/lib-1.0.jar".to_string()));
        assert!(!joined.iter().any(|p| p.contains("natives-linux")));
        assert_eq!(cp.len(), 2, "regular lib + client jar only");
    }

    // -- options.txt -----------------------------------------------------------

    #[test]
    fn options_txt_created_on_first_launch() {
        let dir = temp_dir("options-fresh");
        ensure_options_txt(&dir).unwrap();
        let text = std::fs::read_to_string(dir.join("options.txt")).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines.contains(&"last_server:"), "{lines:?}");
        assert!(lines.contains(&"gamemode:Survival"), "{lines:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn options_txt_merges_without_touching_user_choices() {
        let dir = temp_dir("options-merge");
        std::fs::write(
            dir.join("options.txt"),
            "last_server:play.example.com:25565\nguiScale:2\nrenderDistance:12\n",
        )
        .unwrap();
        ensure_options_txt(&dir).unwrap();
        let text = std::fs::read_to_string(dir.join("options.txt")).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        // Existing lines kept verbatim (user's last_server NOT cleared).
        assert!(
            lines.contains(&"last_server:play.example.com:25565"),
            "{lines:?}"
        );
        assert!(lines.contains(&"guiScale:2"));
        assert!(lines.contains(&"renderDistance:12"));
        // Missing default added.
        assert!(lines.contains(&"gamemode:Survival"), "{lines:?}");

        // Idempotent: a second run adds nothing.
        let before = text.clone();
        ensure_options_txt(&dir).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("options.txt")).unwrap(),
            before
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- spawn + pump (dummy process, no Java needed) --------------------------

    #[tokio::test]
    async fn run_client_process_spawns_pumps_and_exits() {
        let dir = temp_dir("launcher-spawn");
        let log = client_log_path(&dir, "Dummy");
        #[cfg(not(windows))]
        let (bin, args) = (
            "/bin/sh",
            vec![
                "-c".into(),
                "echo hello-out; echo hello-err 1>&2; exit 3".into(),
            ],
        );
        #[cfg(windows)]
        let (bin, args) = (
            "cmd",
            vec![
                "/c".into(),
                "echo hello-out && echo hello-err 1>&2 && exit 3".into(),
            ],
        );
        let plan = LaunchPlan {
            java_path: PathBuf::from(bin),
            args,
            cwd: dir.clone(),
            java_required: 8,
            warnings: Vec::new(),
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let code = run_client_process(&plan, &log, tx).await.unwrap();
        assert_eq!(code, Some(3), "exit code is propagated");

        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        let started = events.iter().find_map(|e| match e {
            ClientEvent::Started { pid } => Some(*pid),
            _ => None,
        });
        assert!(
            started.is_some_and(|pid| pid.is_some_and(|p| p > 0)),
            "Started event with pid: {events:?}"
        );
        let lines: Vec<(&ClientStream, &str)> = events
            .iter()
            .filter_map(|e| match e {
                ClientEvent::Line { stream, text } => Some((stream, text.as_str())),
                _ => None,
            })
            .collect();
        assert!(
            lines.contains(&(&ClientStream::Stdout, "hello-out")),
            "{lines:?}"
        );
        assert!(
            lines.contains(&(&ClientStream::Stderr, "hello-err")),
            "{lines:?}"
        );
        let exited = events.iter().find_map(|e| match e {
            ClientEvent::Exited { code } => Some(*code),
            _ => None,
        });
        assert_eq!(exited, Some(Some(3)));

        // The log file captured the header and both lines.
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("=== mc-manager launch"), "log header: {text}");
        assert!(text.contains("hello-out"));
        assert!(text.contains("hello-err"));
        assert!(text.contains("cwd: "));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- full build_launch_command (hermetic: fake java + cached JSON) ---------

    /// A minimal `java` executable: `installed_runtimes` only checks that
    /// `bin/java` exists under `java/{major}/`, so a stub script suffices.
    fn install_fake_java(data_dir: &Path, major: u32) -> PathBuf {
        let bin = data_dir
            .join("java")
            .join(major.to_string())
            .join("jdk")
            .join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let java = bin.join("java");
        let script =
            format!("#!/bin/sh\necho \"openjdk version \\\"{major}.0.2\\\" 2024-01-16\" >&2\n");
        std::fs::write(&java, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&java, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        java
    }

    /// Temp data dir with the Mojang caches pre-populated (manifest + the
    /// 1.21.11 version JSON) so no network access is needed.
    fn hermetic_data_dir() -> PathBuf {
        let dir = temp_dir("launcher-hermetic");
        let cache = dir.join(mojang::CACHE_DIR);
        std::fs::create_dir_all(cache.join("versions")).unwrap();
        let manifest = serde_json::json!({
            "latest": {"release": "1.21.11", "snapshot": "1.21.12-snapshot"},
            "versions": [{
                "id": "1.21.11", "type": "release",
                "url": "https://piston-meta.mojang.com/v1/packages/deadbeef/1.21.11.json",
                "sha1": "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
                "releaseTime": "2025-12-09T12:23:30+00:00",
                "time": "2025-12-09T12:23:30+00:00"
            }]
        });
        std::fs::write(cache.join("version_manifest_v2.json"), manifest.to_string()).unwrap();
        let fixture = std::fs::read(fixture_path("1.21.11.json")).unwrap();
        std::fs::write(cache.join("versions").join("1.21.11.json"), fixture).unwrap();
        // A minimal asset-index cache document (so no fetch is needed).
        std::fs::create_dir_all(cache.join("assets")).unwrap();
        std::fs::write(
            cache.join("assets").join("29.json"),
            r#"{"objects":{"textures/block/dirt.png":{"hash":"0123456789abcdef0123456789abcdef01234567","size":123}}}"#,
        )
        .unwrap();
        dir
    }

    /// Create the dummy files for every classpath entry of the fixture so
    /// `build_launch_command` takes the no-download fast path (offline).
    fn touch_fixture_classpath(data_dir: &Path) {
        let version = fixture_1_21_11();
        for path in build_classpath(&version, data_dir, &RuleContext::current()) {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&path, b"dummy").unwrap();
        }
    }

    #[tokio::test]
    async fn build_launch_command_is_hermetic_and_complete() {
        let data_dir = hermetic_data_dir();
        let java = install_fake_java(&data_dir, 21);
        touch_fixture_classpath(&data_dir);
        // The fixture lists no natives, so give the version one.
        let version_json = data_dir
            .join(mojang::CACHE_DIR)
            .join("versions/1.21.11.json");
        let mut version: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&version_json).unwrap()).unwrap();
        version["libraries"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "name": "org.lwjgl:lwjgl-glfw:3.3.3:natives-test",
                "downloads": {"artifact": {
                    "path": "org/lwjgl/lwjgl-glfw/3.3.3/lwjgl-glfw-3.3.3-natives-test.jar",
                    "url": "u", "sha1": "bbbb2222"
                }}
            }));
        std::fs::write(&version_json, version.to_string()).unwrap();
        let own_natives = data_dir.join(client_install::NATIVES_DIR).join("bbbb2222");
        std::fs::create_dir_all(&own_natives).unwrap();
        // Left by another Minecraft version, with an older LWJGL.
        std::fs::create_dir_all(own_natives.with_file_name("aaaa1111")).unwrap();

        crate::model::installation::create_installation(&data_dir, "My Inst", "1.21.11", false)
            .unwrap();
        let inst = crate::model::installation::load_installation(&data_dir, "My Inst").unwrap();

        let plan = build_launch_command(&data_dir, &inst).await.unwrap();

        // Java: the fake 21 runtime, requirement from the version JSON.
        assert_eq!(plan.java_path, java);
        assert_eq!(plan.java_required, 21);
        // The installation directory is the working directory / game dir.
        let game_dir = inst.dir(&data_dir);
        assert_eq!(plan.cwd, game_dir);
        let joined = plan.args.join(" ");
        assert!(
            plan.args.contains(&game_dir.display().to_string()),
            "{joined}"
        );

        // Asset index, main class and 2G default memory.
        assert!(
            plan.args.windows(2).any(|w| w == ["--assetIndex", "29"]),
            "{joined}"
        );
        assert!(
            plan.args
                .contains(&"net.minecraft.client.main.Main".to_string()),
            "{joined}"
        );
        assert!(plan.args.contains(&"-Xmx2G".to_string()), "{joined}");
        let mut more = inst.clone();
        more.memory_gb = Some(8);
        more.player = Some(Player {
            name: "Karin".into(),
            uuid: "11111111-2222-4333-8444-555555555555".into(),
        });
        let args = build_launch_command(&data_dir, &more).await.unwrap().args;
        let heap: Vec<_> = args.iter().filter(|a| a.starts_with("-Xmx")).collect();
        assert_eq!(heap, ["-Xmx8G"], "the chosen memory");
        let has = |pair: [&str; 2]| args.windows(2).any(|w| w == pair);
        assert!(has(["--username", "Karin"]), "the chosen player");
        assert!(has(["--uuid", "11111111-2222-4333-8444-555555555555"]));

        // Offline identity derived from the installation name.
        assert!(
            plan.args.windows(2).any(|w| w == ["--username", "My_Inst"]),
            "{joined}"
        );
        let uuid_idx = plan.args.iter().position(|a| a == "--uuid").unwrap();
        assert_eq!(plan.args[uuid_idx + 1], offline_uuid("My Inst"));
        assert!(plan.args.windows(2).any(|w| w == ["--accessToken", "0"]));

        // Only this version's own natives are on the library path.
        let work_dir = own_natives.with_file_name(NATIVES_WORK_DIR);
        let libpath = plan
            .args
            .iter()
            .find(|a| a.starts_with("-Djava.library.path="))
            .unwrap();
        assert_eq!(
            *libpath,
            format!(
                "-Djava.library.path={}",
                join_paths(&[own_natives, work_dir.clone()])
            )
        );
        assert!(plan
            .args
            .contains(&format!("-Djna.tmpdir={}", work_dir.display())));
        assert!(work_dir.is_dir(), "created before the game starts");

        // Substitution was applied to every argument.
        for arg in &plan.args {
            assert!(!arg.contains('{'), "unsubstituted variable in: {arg}");
        }
        // No missing files, no warnings.
        assert!(plan.warnings.is_empty(), "{joined}");
        // The asset index document is where the client reads it from.
        let index_file = data_dir
            .join(mojang::ASSETS_DIR)
            .join("indexes")
            .join("29.json");
        assert!(index_file.exists(), "asset index document written");
        let index: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(index_file).unwrap()).unwrap();
        assert!(index["objects"].get("textures/block/dirt.png").is_some());

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn missing_files_reports_only_absent_paths() {
        let dir = temp_dir("missing-files");
        let present = dir.join("a.jar");
        std::fs::write(&present, b"x").unwrap();
        let absent1 = dir.join("b.jar");
        let absent2 = dir.join("nested").join("c.jar");
        let found = missing_files(&[present.clone(), absent1.clone(), absent2.clone()]);
        assert_eq!(found, vec![absent1, absent2]);
        assert!(missing_files(&[present]).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- helpers ----------------------------------------------------------------

    fn temp_dir(name: &str) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mc-manager-launcher-{name}-{}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
