//! Mod loaders: picks a build of NeoForge, Forge or Fabric for a Minecraft
//! version and installs it for the game and the server.
//!
//! ```text
//! loaders/{loader}/{build}/installer.jar  ← verified installer (not Fabric)
//! loaders/{loader}/{build}/client/        ← shared client install
//! installations/{name}/server/            ← server install (official layout)
//! ```
//!
//! NeoForge and Forge come with an installer that patches the game, so it
//! needs the same Java runtime the game runs on. Fabric only publishes a
//! launch profile and libraries. Client installs are staged and renamed into
//! place. Server installs are marked complete by [`SERVER_MARKER`], because
//! the server folder also holds the user's world and cannot be swapped out.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use super::disk_space;
use super::maven;
use super::mojang::{self, Library, MojangClient, VersionManifest};
use super::restore_point::{self, InstallationLock, RestoreError, RestorePoint};
use super::server_files;
use crate::model::installation::{self, Installation, InstallationError, ModLoader};
use crate::mods::catalog::{loader_label, release_version_key};

/// A mod loader the app can install and start. The order is the preference
/// when several run the same mods.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Loader {
    NeoForge,
    Forge,
    Fabric,
}

impl Loader {
    pub const ALL: [Loader; 3] = [Loader::NeoForge, Loader::Forge, Loader::Fabric];

    /// `ModLoader::kind` of installations with this loader.
    pub fn id(self) -> &'static str {
        match self {
            Loader::NeoForge => "neoforge",
            Loader::Forge => "forge",
            Loader::Fabric => "fabric",
        }
    }

    pub fn label(self) -> &'static str {
        loader_label(self.id())
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|loader| loader.id() == id)
    }

    /// Whether the app can install and start it for `mc_version`.
    pub fn runs_on(self, mc_version: &str) -> bool {
        let at_least = |oldest: &[u32]| {
            release_version_key(mc_version).is_some_and(|version| version.as_slice() >= oldest)
        };
        match self {
            Loader::NeoForge => version_prefix(mc_version).is_some(),
            // Older Forge starts in a different way.
            Loader::Forge => at_least(&[1, 17, 1]),
            Loader::Fabric => at_least(&[1, 14]),
        }
    }

    /// What names a build in folders and URLs.
    fn build(self, mc_version: &str, version: &str) -> String {
        match self {
            Loader::NeoForge => version.to_string(),
            Loader::Forge | Loader::Fabric => format!("{mc_version}-{version}"),
        }
    }

    /// The argument file that starts the server, relative to its folder.
    fn server_args_file(self, build: &str) -> String {
        let group = match self {
            Loader::NeoForge => "net/neoforged/neoforge",
            Loader::Forge => "net/minecraftforge/forge",
            Loader::Fabric => return FABRIC_SERVER_ARGS.to_string(),
        };
        let name = if cfg!(windows) {
            "win_args.txt"
        } else {
            "unix_args.txt"
        };
        format!("libraries/{group}/{build}/{name}")
    }

    /// Whether a mod jar is made for this loader; `None` when unreadable.
    pub(super) fn runs_jar(self, jar: &Path, mc_version: &str) -> Option<bool> {
        let jar = std::fs::File::open(jar).ok()?;
        let jar = zip::ZipArchive::new(jar).ok()?;
        let has = |name| jar.index_for_name(name).is_some();
        // Until Minecraft 1.20.5 NeoForge shared Forge's file name.
        let shares_forge_name = release_version_key(mc_version).is_some_and(|v| v < vec![1, 20, 5]);
        Some(match self {
            Loader::NeoForge => {
                has("META-INF/neoforge.mods.toml") || shares_forge_name && has("META-INF/mods.toml")
            }
            Loader::Forge => has("META-INF/mods.toml"),
            Loader::Fabric => has("fabric.mod.json"),
        })
    }
}

impl From<Loader> for ModLoader {
    /// Its newest build, chosen on first use.
    fn from(loader: Loader) -> Self {
        ModLoader {
            kind: loader.id().to_string(),
            version: None,
        }
    }
}

const NEOFORGE_URL: &str = "https://maven.neoforged.net/releases/net/neoforged/neoforge";
const FORGE_URL: &str = "https://maven.minecraftforge.net/net/minecraftforge/forge";
const FABRIC_URL: &str = "https://meta.fabricmc.net/v2/versions/loader";
const FABRIC_SERVER_ARGS: &str = "fabric_server_args.txt";
/// Roughly what the installer writes (a server: 260 MB, the game: 120 MB).
pub const INSTALL_SIZE: u64 = 300 << 20;
const LOADERS_DIR: &str = "loaders";
const PROFILE_FILE: &str = "profile.json";
/// Holds the installed loader and build; written after a complete install.
const SERVER_MARKER: &str = ".mc-manager-loader";
const JVM_ARGS_FILE: &str = "user_jvm_args.txt";

/// Installs share folders, so only one runs at a time.
static INSTALL_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Debug, Error)]
pub enum LoaderError {
    #[error("{0} has no build for Minecraft {1}")]
    NoBuild(&'static str, String),
    #[error("'{0}' already has a mod loader")]
    AlreadyAdded(String),
    #[error("'{0}' has no mod loader the app can install")]
    NoLoader(String),
    #[error("'{0}' is already being changed")]
    Busy(String),
    #[error("the restore point could not be saved: {0}")]
    RestorePoint(#[from] RestoreError),
    #[error("the task stopped unexpectedly: {0}")]
    Task(#[from] tokio::task::JoinError),
    #[error("'{0}' is not a valid mod loader version")]
    InvalidVersion(String),
    #[error("HTTP request to {url} failed: {source}")]
    Http {
        url: String,
        #[source]
        source: reqwest::Error,
    },
    #[error("hash mismatch for {0}")]
    HashMismatch(String),
    #[error("the mod loader's installer failed: {0}")]
    Installer(String),
    #[error("unusable mod loader profile: {0}")]
    Profile(String),
    #[error(transparent)]
    Download(#[from] mojang::MojangError),
    #[error(transparent)]
    Installation(#[from] InstallationError),
    #[error("I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

pub type Result<T> = std::result::Result<T, LoaderError>;

fn io_error(path: &Path) -> impl FnOnce(std::io::Error) -> LoaderError + '_ {
    move |source| LoaderError::Io {
        path: path.to_path_buf(),
        source,
    }
}

// ---------------------------------------------------------------------------
// Versions
// ---------------------------------------------------------------------------

/// What NeoForge versions for a Minecraft release start with: `1.21.1` →
/// `21.1.`, `1.21` → `21.0.`, `26.4.1` → `26.4.1.`. `None` for snapshots
/// and for releases older than NeoForge (before 1.20.2).
fn version_prefix(mc_version: &str) -> Option<String> {
    let parts: Vec<u32> = mc_version
        .trim()
        .split('.')
        .map(|part| part.parse().ok())
        .collect::<Option<_>>()?;
    match parts[..] {
        [1, minor] if minor > 20 => Some(format!("{minor}.0.")),
        [1, minor, patch] if (minor, patch) >= (20, 2) => Some(format!("{minor}.{patch}.")),
        [year, release] if year >= 26 => Some(format!("{year}.{release}.0.")),
        [year, release, patch] if year >= 26 => Some(format!("{year}.{release}.{patch}.")),
        _ => None,
    }
}

/// Whether the app can install and start loader `kind` for `mc_version`.
pub fn can_start(kind: &str, mc_version: &str) -> bool {
    Loader::from_id(kind).is_some_and(|loader| loader.runs_on(mc_version))
}

/// The highest Forge version for `mc_version` in a list of
/// `{mc_version}-{version}`.
fn latest_forge(versions: &[String], mc_version: &str) -> Option<String> {
    versions
        .iter()
        .filter_map(|version| version.strip_prefix(mc_version)?.strip_prefix('-'))
        .filter_map(|version| Some((release_version_key(version)?, version)))
        .max()
        .map(|(_, version)| version.to_string())
}

/// The newest NeoForge for `mc_version`: the highest stable one, else the
/// highest beta. Builds for Minecraft snapshots (`…+snapshot-1`) are skipped.
fn latest_neoforge(versions: &[String], mc_version: &str) -> Option<String> {
    let prefix = version_prefix(mc_version)?;
    versions
        .iter()
        .filter_map(|version| {
            let rest = version.strip_prefix(&prefix)?;
            let (number, stable) = match rest.strip_suffix("-beta") {
                Some(number) => (number, false),
                None => (rest, true),
            };
            Some(((stable, number.parse::<u32>().ok()?), version))
        })
        .max_by_key(|(rank, _)| *rank)
        .map(|(_, version)| version.clone())
}

/// Versions become folder names and URLs, and imported manifests are not
/// trusted to hold a sane one.
fn validate_version(version: &str) -> Result<()> {
    let valid = version.starts_with(|c: char| c.is_ascii_digit())
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'));
    if valid {
        Ok(())
    } else {
        Err(LoaderError::InvalidVersion(version.to_string()))
    }
}

// ---------------------------------------------------------------------------
// Client profile
// ---------------------------------------------------------------------------

/// A Fabric build as listed for a Minecraft version, newest first.
#[derive(Debug, Deserialize)]
struct FabricBuild {
    loader: FabricLoader,
}

#[derive(Debug, Deserialize)]
struct FabricLoader {
    version: String,
    #[serde(default)]
    stable: bool,
}

/// A library of a Fabric profile.
#[derive(Debug, Deserialize)]
struct FabricLibrary {
    name: String,
    /// The Maven repository it is in.
    url: String,
    sha1: Option<String>,
}

/// The launch profile of a loader; it extends the vanilla version.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Profile {
    main_class: String,
    #[serde(default)]
    arguments: ProfileArguments,
    libraries: Vec<Library>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct ProfileArguments {
    #[serde(default)]
    game: Vec<serde_json::Value>,
    #[serde(default)]
    jvm: Vec<serde_json::Value>,
}

/// An installed mod loader for the game.
#[derive(Debug, Clone)]
pub struct Client {
    pub version: String,
    /// Root of the loader's own libraries (`${library_directory}`).
    pub libraries_dir: PathBuf,
    profile: Profile,
}

/// `group:artifact[:classifier]` — a library's identity without its version.
fn library_key(name: &str) -> String {
    let mut parts: Vec<&str> = name.split(':').collect();
    if parts.len() > 2 {
        parts.remove(2);
    }
    parts.join(":")
}

impl Client {
    /// The loader's own classpath entries.
    pub fn classpath(&self) -> Result<Vec<PathBuf>> {
        self.profile
            .libraries
            .iter()
            .map(|library| {
                mojang::library_artifact_rel_path(library)
                    .map(|rel| self.libraries_dir.join(rel))
                    .map_err(|err| LoaderError::Profile(err.to_string()))
            })
            .collect()
    }

    /// Turn the vanilla `version` into the modded one: the loader's main
    /// class, its extra arguments, and without the vanilla libraries it
    /// brings itself. `client_jar` is the vanilla jar's file name, which
    /// (Neo)Forge must be told to ignore (it loads its patched copy).
    pub fn apply_to(&self, version: &mut VersionManifest, client_jar: &str) -> Result<()> {
        let own: HashSet<String> = self
            .profile
            .libraries
            .iter()
            .map(|library| library_key(&library.name))
            .collect();
        version
            .libraries
            .retain(|library| !own.contains(&library_key(&library.name)));
        version.main_class = self.profile.main_class.clone();

        let arguments = version
            .arguments
            .as_object_mut()
            .ok_or_else(|| LoaderError::Profile("the game has no argument lists".into()))?;
        let jvm = self.profile.arguments.jvm.iter().map(|arg| match arg {
            serde_json::Value::String(text) => {
                text.replace("${version_name}.jar", client_jar).into()
            }
            other => other.clone(),
        });
        for (key, extra) in [
            ("jvm", jvm.collect()),
            ("game", self.profile.arguments.game.clone()),
        ] {
            arguments
                .entry(key)
                .or_insert_with(|| serde_json::Value::Array(Vec::new()))
                .as_array_mut()
                .ok_or_else(|| LoaderError::Profile(format!("'{key}' is not a list")))?
                .extend(extra);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Server
// ---------------------------------------------------------------------------

/// The server start arguments file in `server_dir`, when the completely
/// installed server is the one `installation` asks for.
pub fn installed_server(server_dir: &Path, installation: &Installation) -> Option<PathBuf> {
    let (loader, build) = installed_build(server_dir)?;
    let wanted = installation.loader.as_ref()?;
    let same_version = wanted
        .version
        .as_deref()
        .is_none_or(|version| loader.build(&installation.mc_version, version) == build);
    if loader.id() != wanted.kind || !same_version {
        return None;
    }
    let args = server_dir.join(loader.server_args_file(&build));
    args.is_file().then_some(args)
}

fn installed_build(server_dir: &Path) -> Option<(Loader, String)> {
    let marker = std::fs::read_to_string(server_dir.join(SERVER_MARKER)).ok()?;
    let (loader, build) = marker.trim().split_once(' ')?;
    validate_version(build).ok()?;
    Some((Loader::from_id(loader)?, build.to_string()))
}

/// Java arguments that start `installation`'s modded server in `server_dir`.
pub fn server_arguments(server_dir: &Path, installation: &Installation) -> Option<Vec<String>> {
    let (loader, build) = installed_build(server_dir)?;
    let mut args = vec![installation.max_heap_arg()];
    if server_dir.join(JVM_ARGS_FILE).is_file() {
        // Java uses the last -Xmx: the one in the user's file beats our
        // default, but not the memory chosen in the app.
        let position = if installation.memory_gb.is_some() {
            0
        } else {
            1
        };
        args.insert(position, format!("@{JVM_ARGS_FILE}"));
    }
    args.push(format!("@{}", loader.server_args_file(&build)));
    args.push("nogui".to_string());
    Some(args)
}

/// Make the next provisioning reinstall the server (after a version change).
pub fn forget_server(server_dir: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(server_dir.join(SERVER_MARKER)) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// Adding a loader to an existing installation
// ---------------------------------------------------------------------------

/// What [`Loaders::add_to`] did.
#[derive(Debug, Clone)]
pub struct AddedLoader {
    pub installation: Installation,
    /// The state before, to go back to.
    pub restore_point: RestorePoint,
    /// Installed mods whose file is not made for the loader.
    pub other_mods: Vec<String>,
}

impl AddedLoader {
    /// The result in plain words, for the UI and the chat.
    pub fn summary(&self) -> String {
        let kind = self.installation.active_loader().unwrap_or_default();
        let label = loader_label(kind);
        let mut text = format!(
            "Added {label} to '{}'. You can go back to the restore point \"{}\" ({} world(s)).",
            self.installation.name, self.restore_point.reason, self.restore_point.worlds
        );
        if !self.other_mods.is_empty() {
            text.push_str(&format!(
                " These mods are not made for {label} and won't load: {}. Remove them and add \
                 them again to get the right files.",
                self.other_mods.join(", ")
            ));
        }
        text
    }
}

/// Save a restore point, then record `loader` for the installation.
fn record_loader(data_dir: &Path, name: &str, loader: ModLoader) -> Result<AddedLoader> {
    let _lock = InstallationLock::acquire(data_dir, name)
        .ok_or_else(|| LoaderError::Busy(name.to_string()))?;
    let reason = format!("Before adding {}", loader_label(&loader.kind));
    let restore_point = restore_point::create(data_dir, name, &reason)?;
    // Loaded after the copy, which can take minutes.
    let mut installation = installation::load_installation(data_dir, name)?;
    let kind = Loader::from_id(&loader.kind);
    installation.loader = Some(loader);
    installation::save_installation(data_dir, &mut installation)?;
    if let Err(err) = server_files::forget_server_jar(data_dir, &installation) {
        tracing::warn!(installation = name, error = %err, "could not remove the vanilla server jar");
    }
    let other_mods = kind.map_or_else(Vec::new, |kind| mods_not_for(kind, data_dir, &installation));
    Ok(AddedLoader {
        installation,
        restore_point,
        other_mods,
    })
}

/// The installed mods whose jar is not made for `loader`. Unreadable files
/// are left out: nothing is known about them.
fn mods_not_for(loader: Loader, data_dir: &Path, installation: &Installation) -> Vec<String> {
    let mods_dir = installation.dir(data_dir).join("mods");
    let runs = |file: &str| loader.runs_jar(&mods_dir.join(file), &installation.mc_version);
    installation
        .mods
        .iter()
        .filter(|entry| runs(&entry.file) == Some(false))
        .map(|entry| entry.project_name.clone())
        .collect()
}

/// The loader that runs most of the installed mods. `None` when none can be
/// started for the installation's Minecraft version.
pub fn best_for_installed(data_dir: &Path, installation: &Installation) -> Option<Loader> {
    Loader::ALL
        .into_iter()
        .filter(|loader| loader.runs_on(&installation.mc_version))
        .min_by_key(|loader| mods_not_for(*loader, data_dir, installation).len())
}

// ---------------------------------------------------------------------------
// Installer
// ---------------------------------------------------------------------------

fn parse_profile<T: serde::de::DeserializeOwned>(text: &[u8]) -> Result<T> {
    serde_json::from_slice(text).map_err(|err| LoaderError::Profile(err.to_string()))
}

/// Where a library goes below `libraries/` and its Maven repository.
fn fabric_library_path(name: &str) -> Result<String> {
    let path = mojang::maven_path_from_name(name).map_err(LoaderError::Profile)?;
    let safe = path
        .split('/')
        .all(|part| !part.is_empty() && part != ".." && !part.contains(['\\', ':', '"', ' ']));
    if safe {
        Ok(path)
    } else {
        Err(LoaderError::Profile(format!("unexpected library {name}")))
    }
}

/// Java arguments that start Fabric's server from the server folder.
fn fabric_server_args(profile: &Profile) -> Result<String> {
    let separator = if cfg!(windows) { ";" } else { ":" };
    let libraries: Vec<String> = profile
        .libraries
        .iter()
        .map(|library| Ok(format!("libraries/{}", fabric_library_path(&library.name)?)))
        .collect::<Result<_>>()?;
    Ok(format!(
        "-Dfabric.gameJarPath={}\n-cp\n{}\n{}\n",
        server_files::SERVER_JAR,
        libraries.join(separator),
        profile.main_class
    ))
}

/// Downloads and installs mod loaders below a data directory.
#[derive(Debug, Clone)]
pub struct Loaders {
    data_dir: PathBuf,
    http: reqwest::Client,
    /// Replaces every download server (tests).
    base: Option<String>,
}

impl Loaders {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            http: reqwest::Client::builder()
                .user_agent(concat!("mc-manager/", env!("CARGO_PKG_VERSION")))
                .connect_timeout(Duration::from_secs(15))
                .timeout(Duration::from_secs(5 * 60))
                .build()
                .expect("static HTTP client configuration is valid"),
            base: None,
        }
    }

    /// Use another download server (tests serving local files).
    pub fn with_base(mut self, base: impl Into<String>) -> Self {
        self.base = Some(base.into());
        self
    }

    fn base(&self, loader: Loader) -> &str {
        self.base.as_deref().unwrap_or(match loader {
            Loader::NeoForge => NEOFORGE_URL,
            Loader::Forge => FORGE_URL,
            Loader::Fabric => FABRIC_URL,
        })
    }

    fn build_dir(&self, loader: Loader, build: &str) -> PathBuf {
        self.data_dir
            .join(LOADERS_DIR)
            .join(loader.id())
            .join(build)
    }

    /// The loader of `installation` and its version. When none is recorded
    /// yet, the newest build is chosen and saved, so the game and the server
    /// always run the same one.
    pub async fn resolve_version(&self, installation: &Installation) -> Result<(Loader, String)> {
        let recorded = installation.loader.as_ref();
        let loader = recorded
            .and_then(|recorded| Loader::from_id(&recorded.kind))
            .ok_or_else(|| LoaderError::NoLoader(installation.name.clone()))?;
        if let Some(version) = recorded.and_then(|recorded| recorded.version.clone()) {
            validate_version(&version)?;
            return Ok((loader, version));
        }
        let version = self.newest(loader, &installation.mc_version).await?;
        let mut saved = installation::load_installation(&self.data_dir, &installation.name)?;
        if let Some(saved_loader) = saved.loader.as_mut().filter(|l| l.kind == loader.id()) {
            saved_loader.version = Some(version.clone());
            installation::save_installation(&self.data_dir, &mut saved)?;
        }
        Ok((loader, version))
    }

    /// The newest version of `loader` for `mc_version`.
    async fn newest(&self, loader: Loader, mc_version: &str) -> Result<String> {
        let no_build = || LoaderError::NoBuild(loader.label(), mc_version.to_string());
        if !loader.runs_on(mc_version) {
            return Err(no_build());
        }
        let base = self.base(loader);
        let newest = if loader == Loader::Fabric {
            let url = format!("{base}/{mc_version}");
            let builds: Vec<FabricBuild> = match self.get(&url).await {
                Ok(list) => parse_profile(&list)?,
                // Fabric answers 400 for versions it does not know.
                Err(LoaderError::Http { source, .. })
                    if source
                        .status()
                        .is_some_and(|status| status.is_client_error()) =>
                {
                    Vec::new()
                }
                Err(err) => return Err(err),
            };
            let stable = builds.iter().find(|build| build.loader.stable);
            let newest = stable.or(builds.first());
            newest.map(|build| build.loader.version.clone())
        } else {
            let metadata = self.get(&format!("{base}/maven-metadata.xml")).await?;
            let versions = maven::versions(&String::from_utf8_lossy(&metadata));
            match loader {
                Loader::Forge => latest_forge(&versions, mc_version),
                _ => latest_neoforge(&versions, mc_version),
            }
        };
        let newest = newest.ok_or_else(no_build)?;
        validate_version(&newest)?;
        Ok(newest)
    }

    /// Add `loader` to the existing installation `name`. A restore point is
    /// saved first, because mods change worlds for good. When the loader has
    /// no build for it or the copy fails, the installation stays as it was.
    pub async fn add_to(&self, name: &str, loader: Loader) -> Result<AddedLoader> {
        let installation = installation::load_installation(&self.data_dir, name)?;
        if installation.active_loader().is_some() {
            return Err(LoaderError::AlreadyAdded(name.to_string()));
        }
        let version = self.newest(loader, &installation.mc_version).await?;
        let added = ModLoader {
            version: Some(version),
            ..loader.into()
        };
        let (data_dir, name) = (self.data_dir.clone(), name.to_string());
        tokio::task::spawn_blocking(move || record_loader(&data_dir, &name, added)).await?
    }

    /// Install the mod loader of `installation` for the game unless it is
    /// there.
    pub async fn ensure_client(&self, installation: &Installation, java: &Path) -> Result<Client> {
        let _guard = INSTALL_LOCK.lock().await;
        let (loader, version) = self.resolve_version(installation).await?;
        let mc_version = &installation.mc_version;
        let dir = self
            .build_dir(loader, &loader.build(mc_version, &version))
            .join("client");
        if !dir.join(PROFILE_FILE).is_file() {
            self.install_client(loader, mc_version, &version, java, &dir)
                .await?;
        }
        let path = dir.join(PROFILE_FILE);
        let profile = parse_profile(&std::fs::read(&path).map_err(io_error(&path))?)?;
        Ok(Client {
            version,
            libraries_dir: dir.join(mojang::LIBRARIES_DIR),
            profile,
        })
    }

    async fn install_client(
        &self,
        loader: Loader,
        mc_version: &str,
        version: &str,
        java: &Path,
        dest: &Path,
    ) -> Result<()> {
        let staging = dest.with_extension("part");
        for leftover in [&staging, &dest.to_path_buf()] {
            if leftover.exists() {
                std::fs::remove_dir_all(leftover).map_err(io_error(leftover))?;
            }
        }
        std::fs::create_dir_all(&staging).map_err(io_error(&staging))?;
        let profile = staging.join(PROFILE_FILE);
        let (mode, id) = match loader {
            Loader::NeoForge => ("--install-client", format!("neoforge-{version}")),
            Loader::Forge => ("--installClient", format!("{mc_version}-forge-{version}")),
            Loader::Fabric => {
                let text = self
                    .fabric_profile(mc_version, version, "profile", &staging)
                    .await?;
                std::fs::write(&profile, text).map_err(io_error(&profile))?;
                return std::fs::rename(&staging, dest).map_err(io_error(dest));
            }
        };
        // The installer only accepts folders that look like a launcher's.
        let launcher_profiles = staging.join("launcher_profiles.json");
        std::fs::write(&launcher_profiles, r#"{"profiles":{}}"#)
            .map_err(io_error(&launcher_profiles))?;
        let build = loader.build(mc_version, version);
        self.run_installer(loader, &build, java, mode, &staging)
            .await?;

        let written = staging
            .join("versions")
            .join(&id)
            .join(format!("{id}.json"));
        std::fs::rename(&written, &profile).map_err(io_error(&written))?;
        std::fs::rename(&staging, dest).map_err(io_error(dest))
    }

    /// Install the modded server of `installation` into `server_dir` unless
    /// it is there. Returns its argument file. Fabric starts the vanilla
    /// [`server_files::SERVER_JAR`], which the caller puts there.
    pub async fn ensure_server(
        &self,
        installation: &Installation,
        java: &Path,
        server_dir: &Path,
    ) -> Result<PathBuf> {
        let _guard = INSTALL_LOCK.lock().await;
        if let Some(args) = installed_server(server_dir, installation) {
            return Ok(args);
        }
        let (loader, version) = self.resolve_version(installation).await?;
        let build = loader.build(&installation.mc_version, &version);
        forget_server(server_dir).map_err(io_error(server_dir))?;
        std::fs::create_dir_all(server_dir).map_err(io_error(server_dir))?;
        let args = server_dir.join(loader.server_args_file(&build));
        let mode = match loader {
            Loader::NeoForge => "--install-server",
            Loader::Forge => "--installServer",
            Loader::Fabric => {
                let profile = self
                    .fabric_profile(&installation.mc_version, &version, "server", server_dir)
                    .await?;
                let text = fabric_server_args(&parse_profile(&profile)?)?;
                std::fs::write(&args, text).map_err(io_error(&args))?;
                ""
            }
        };
        if !mode.is_empty() {
            self.run_installer(loader, &build, java, mode, server_dir)
                .await?;
        }
        if !args.is_file() {
            return Err(LoaderError::Installer(format!(
                "{} was not created",
                args.display()
            )));
        }
        let marker = server_dir.join(SERVER_MARKER);
        std::fs::write(&marker, format!("{} {build}", loader.id())).map_err(io_error(&marker))?;
        Ok(args)
    }

    /// Download Fabric's launch profile for the game (`profile`) or the
    /// `server`, and its libraries into `{dir}/libraries`.
    async fn fabric_profile(
        &self,
        mc_version: &str,
        version: &str,
        kind: &str,
        dir: &Path,
    ) -> Result<Vec<u8>> {
        #[derive(Deserialize)]
        struct Libraries {
            libraries: Vec<FabricLibrary>,
        }
        validate_version(mc_version)?;
        let url = format!(
            "{}/{mc_version}/{version}/{kind}/json",
            self.base(Loader::Fabric)
        );
        let profile = self.get(&url).await?;
        let Libraries { libraries } = parse_profile(&profile)?;
        let client = MojangClient::new(&self.data_dir);
        for library in libraries {
            let path = fabric_library_path(&library.name)?;
            let url = format!("{}/{path}", library.url.trim_end_matches('/'));
            let sha1 = match library.sha1 {
                Some(sha1) => sha1,
                None => {
                    let sha1 = self.get(&format!("{url}.sha1")).await?;
                    String::from_utf8_lossy(&sha1).trim().to_string()
                }
            };
            let dest = dir.join(mojang::LIBRARIES_DIR).join(path);
            client.download_with_sha1(&url, &dest, Some(&sha1)).await?;
        }
        Ok(profile)
    }

    async fn run_installer(
        &self,
        loader: Loader,
        build: &str,
        java: &Path,
        mode: &str,
        target: &Path,
    ) -> Result<()> {
        disk_space::ensure(target, INSTALL_SIZE).map_err(io_error(target))?;
        let installer = self.ensure_installer(loader, build).await?;
        tracing::info!(build, mode, target = %target.display(), "running the mod loader installer");
        let mut command = tokio::process::Command::new(java);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let output = command
            .arg("-jar")
            .arg(&installer)
            .arg(mode)
            .arg(target)
            .current_dir(target)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output()
            .await
            .map_err(io_error(java))?;
        if output.status.success() {
            return Ok(());
        }
        let text = [output.stdout, output.stderr].concat();
        let text = String::from_utf8_lossy(&text);
        tracing::warn!(build, output = %text, "mod loader installer failed");
        let reason = text.lines().rev().find(|line| !line.trim().is_empty());
        Err(LoaderError::Installer(
            reason.unwrap_or("no output").trim().to_string(),
        ))
    }

    /// The installer jar, downloaded and checked against its SHA-256.
    async fn ensure_installer(&self, loader: Loader, build: &str) -> Result<PathBuf> {
        let dir = self.build_dir(loader, build);
        let dest = dir.join("installer.jar");
        if dest.is_file() {
            return Ok(dest);
        }
        let url = format!(
            "{}/{build}/{}-{build}-installer.jar",
            self.base(loader),
            loader.id()
        );
        let expected = self.get(&format!("{url}.sha256")).await?;
        let jar = self.get(&url).await?;
        let actual: String = Sha256::digest(&jar)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        if !String::from_utf8_lossy(&expected)
            .trim()
            .eq_ignore_ascii_case(&actual)
        {
            return Err(LoaderError::HashMismatch(url));
        }
        std::fs::create_dir_all(&dir).map_err(io_error(&dir))?;
        let part = dir.join("installer.jar.part");
        std::fs::write(&part, &jar).map_err(io_error(&part))?;
        std::fs::rename(&part, &dest).map_err(io_error(&dest))?;
        Ok(dest)
    }

    async fn get(&self, url: &str) -> Result<Vec<u8>> {
        let http_error = |source| LoaderError::Http {
            url: url.to_string(),
            source,
        };
        let response = self.http.get(url).send().await.map_err(http_error)?;
        let response = response.error_for_status().map_err(http_error)?;
        Ok(response.bytes().await.map_err(http_error)?.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::installation::{create_installation, load_installation};

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("mc-manager-neoforge-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn neoforge_installation(data_dir: &Path, version: Option<&str>) -> Installation {
        let mut inst = create_installation(data_dir, "Colony", "1.21.1", true).unwrap();
        inst.loader = Some(ModLoader {
            version: version.map(str::to_string),
            ..Loader::NeoForge.into()
        });
        installation::save_installation(data_dir, &mut inst).unwrap();
        inst
    }

    #[test]
    fn prefixes_follow_neoforge_numbering() {
        for (mc, prefix) in [
            ("1.21.1", Some("21.1.")),
            ("1.21", Some("21.0.")),
            ("1.20.2", Some("20.2.")),
            ("26.4.1", Some("26.4.1.")),
            ("26.4", Some("26.4.0.")),
            ("1.20.1", None),
            ("1.20", None),
            ("1.8.9", None),
            ("26.3-rc-2", None),
            ("24w14a", None),
            ("", None),
        ] {
            assert_eq!(version_prefix(mc).as_deref(), prefix, "{mc}");
        }
    }

    #[test]
    fn latest_neoforge_prefers_stable_and_compares_numbers() {
        let versions = strings(&[
            "21.1.99",
            "21.1.268",
            "21.1.300-beta",
            "21.10.5",
            "26.4.1.2-beta",
            "26.4.1.10-beta",
            "26.4.1.0-alpha.1+snapshot-1",
        ]);
        let latest = |mc| latest_neoforge(&versions, mc);
        assert_eq!(latest("1.21.1").as_deref(), Some("21.1.268"));
        assert_eq!(latest("1.21.10").as_deref(), Some("21.10.5"));
        assert_eq!(latest("26.4.1").as_deref(), Some("26.4.1.10-beta"));
        assert_eq!(latest("1.21.4"), None);
    }

    #[test]
    fn latest_forge_compares_numbers_of_the_exact_minecraft_version() {
        let versions = strings(&[
            "1.20.1-47.4.9",
            "1.20.1-47.4.32",
            "1.20-99.0.0",
            "1.20.10-99.0.0",
            "1.7.10-10.13.4.1614-1.7.10",
        ]);
        assert_eq!(
            latest_forge(&versions, "1.20.1").as_deref(),
            Some("47.4.32")
        );
        assert_eq!(latest_forge(&versions, "1.2"), None);
    }

    #[test]
    fn loaders_start_on_the_versions_the_app_supports() {
        let on = |mc: &str| -> Vec<&str> {
            let runs = Loader::ALL.into_iter().filter(|loader| loader.runs_on(mc));
            runs.map(Loader::id).collect()
        };
        assert_eq!(on("1.21.1"), ["neoforge", "forge", "fabric"]);
        assert_eq!(on("1.20.1"), ["forge", "fabric"]);
        assert_eq!(on("1.16.5"), ["fabric"]);
        assert!(on("1.12.2").is_empty() && on("26.3-rc-2").is_empty());
        assert!(!can_start("quilt", "1.21.1"));
    }

    #[test]
    fn library_names_cannot_leave_the_folder() {
        assert!(fabric_library_path("net.fabricmc:fabric-loader:0.20.1").is_ok());
        for bad in ["a:b:../../x", "a:..:1", "a..b:c:1", "nope"] {
            assert!(fabric_library_path(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn versions_that_could_escape_the_folder_are_rejected() {
        assert!(validate_version("21.1.268").is_ok());
        assert!(validate_version("26.4.1.0-alpha.1+snapshot-1").is_ok());
        for bad in ["", "..", "../x", "21/1", "21\\1", "latest"] {
            assert!(validate_version(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn library_keys_ignore_only_the_version() {
        assert_eq!(library_key("org.ow2.asm:asm:9.8"), "org.ow2.asm:asm");
        assert_eq!(library_key("a:b:1:natives-linux"), "a:b:natives-linux");
    }

    #[test]
    fn apply_to_merges_the_profile_into_the_vanilla_version() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/mojang/1.21.11.json"
        );
        let mut version: VersionManifest =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let shared = version.libraries[0].name.clone();
        let vanilla_count = version.libraries.len();
        let profile = serde_json::from_value(serde_json::json!({
            "mainClass": "loader.Main",
            "arguments": {
                "game": ["--launchTarget", "forgeclient"],
                "jvm": ["-DignoreList=client-extra,${version_name}.jar"]
            },
            "libraries": [{ "name": shared }, { "name": "net.neoforged:bus:8.0.5" }]
        }))
        .unwrap();
        let client = Client {
            version: "21.11.1".into(),
            libraries_dir: "/nf/libraries".into(),
            profile,
        };
        client.apply_to(&mut version, "game.jar").unwrap();

        assert_eq!(version.main_class, "loader.Main");
        assert!(version.libraries.len() < vanilla_count);
        assert!(version.libraries.iter().all(|l| l.name != shared));
        let args = version.arguments.as_object().unwrap();
        assert_eq!(
            args["jvm"].as_array().unwrap().last().unwrap(),
            "-DignoreList=client-extra,game.jar"
        );
        assert_eq!(
            args["game"].as_array().unwrap().last().unwrap(),
            "forgeclient"
        );
        assert_eq!(
            client.classpath().unwrap()[1],
            Path::new("/nf/libraries/net/neoforged/bus/8.0.5/bus-8.0.5.jar")
        );
    }

    fn installation_with(data_dir: &Path, mc: &str, loader: Loader) -> Installation {
        let mut inst = create_installation(data_dir, "Modded", mc, true).unwrap();
        inst.loader = Some(loader.into());
        installation::save_installation(data_dir, &mut inst).unwrap();
        inst
    }

    #[tokio::test]
    async fn fabric_installs_verified_libraries_without_an_installer() {
        use crate::mods::http::test_server::serve_paths;
        use std::collections::HashMap;
        let dir = temp_dir("fabric");
        let sha1 = "3c363836cf4e16666669a25da280a1865c2d2874"; // of "d"
        let (maven, _) = serve_paths(HashMap::from([
            ("/a/b/1/b-1.jar".to_string(), b"d".to_vec()),
            ("/a/b/1/b-1.jar.sha1".to_string(), sha1.into()),
            ("/a/c/2/c-2.jar".to_string(), b"d".to_vec()),
        ]));
        let profile = |main: &str, sha1: &str| {
            serde_json::json!({
                "mainClass": main,
                "arguments": {"game": [], "jvm": ["-Dx= y "]},
                "libraries": [
                    {"name": "a:b:1", "url": format!("{maven}/")},
                    {"name": "a:c:2", "url": maven, "sha1": sha1},
                ],
            })
            .to_string()
            .into_bytes()
        };
        let builds = r#"[{"loader":{"version":"0.21.0-beta","stable":false}},
            {"loader":{"version":"0.20.1","stable":true}}]"#;
        let (meta, _) = serve_paths(HashMap::from([
            ("/1.20.1".to_string(), builds.into()),
            (
                "/1.20.1/0.20.1/profile/json".to_string(),
                profile("Client", sha1),
            ),
            (
                "/1.20.1/0.20.1/server/json".to_string(),
                profile("Server", sha1),
            ),
            (
                "/1.20.1/6.6.6/profile/json".to_string(),
                profile("Client", "00"),
            ),
        ]));
        let loaders = Loaders::new(&dir).with_base(meta);
        let inst = installation_with(&dir, "1.20.1", Loader::Fabric);
        let no_java = Path::new("/no/java");

        let client = loaders.ensure_client(&inst, no_java).await.unwrap();
        assert_eq!(client.version, "0.20.1", "stable before newer");
        assert!(client.classpath().unwrap().iter().all(|jar| jar.is_file()));

        let inst = load_installation(&dir, "Modded").unwrap();
        let server_dir = inst.dir(&dir).join("server");
        let args = loaders
            .ensure_server(&inst, no_java, &server_dir)
            .await
            .unwrap();
        let separator = if cfg!(windows) { ";" } else { ":" };
        assert_eq!(
            std::fs::read_to_string(args).unwrap(),
            format!(
                "-Dfabric.gameJarPath=server.jar\n-cp\n\
                 libraries/a/b/1/b-1.jar{separator}libraries/a/c/2/c-2.jar\nServer\n"
            )
        );
        assert!(installed_server(&server_dir, &inst).is_some());
        let mut moved = inst.clone();
        moved.mc_version = "1.20.4".into();
        assert_eq!(installed_server(&server_dir, &moved), None);

        let mut bad = inst.clone();
        bad.loader.as_mut().unwrap().version = Some("6.6.6".into());
        loaders.ensure_client(&bad, no_java).await.unwrap_err();
        let failed = loaders.build_dir(Loader::Fabric, "1.20.1-6.6.6");
        assert!(!failed.join("client").exists(), "wrong checksum");

        let unknown = loaders.newest(Loader::Fabric, "1.19").await;
        assert!(matches!(unknown, Err(LoaderError::NoBuild("Fabric", _))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    mod with_fake_installer {
        use super::*;
        use crate::mods::http::test_server::serve_paths;
        use std::collections::HashMap;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        const VERSION: &str = "21.1.268";

        fn maven(sha256: Option<&str>) -> (String, Arc<AtomicUsize>) {
            let jar = b"installer bytes".to_vec();
            let digest: String = Sha256::digest(&jar)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let installer = format!("/{VERSION}/neoforge-{VERSION}-installer.jar");
            serve_paths(HashMap::from([
                (
                    "/maven-metadata.xml".to_string(),
                    format!("<versions><version>21.1.9</version><version>{VERSION}</version></versions>")
                        .into_bytes(),
                ),
                (
                    format!("{installer}.sha256"),
                    sha256.unwrap_or(&digest).as_bytes().to_vec(),
                ),
                (installer, jar),
            ]))
        }

        /// A `java` that behaves like the installer: `-jar X MODE TARGET`.
        fn fake_java(dir: &Path, exit_code: i32) -> PathBuf {
            use std::os::unix::fs::PermissionsExt;
            let java = dir.join("java");
            let script = format!(
                "#!/bin/sh\n\
                 if [ {exit_code} -ne 0 ]; then echo 'There was an error'; exit {exit_code}; fi\n\
                 if [ \"$3\" = --install-client ]; then\n\
                 test -f \"$4/launcher_profiles.json\" || exit 9\n\
                 mkdir -p \"$4/versions/neoforge-{VERSION}\"\n\
                 echo '{{\"mainClass\":\"loader.Main\",\"arguments\":{{}},\"libraries\":[]}}' \
                 > \"$4/versions/neoforge-{VERSION}/neoforge-{VERSION}.json\"\n\
                 else\n\
                 mkdir -p \"$4/libraries/net/neoforged/neoforge/{VERSION}\"\n\
                 touch \"$4/{}\" \"$4/{JVM_ARGS_FILE}\"\n\
                 fi\n",
                Loader::NeoForge.server_args_file(VERSION)
            );
            std::fs::write(&java, script).unwrap();
            std::fs::set_permissions(&java, std::fs::Permissions::from_mode(0o755)).unwrap();
            java
        }

        #[tokio::test]
        async fn client_install_records_the_version_and_runs_once() {
            let dir = temp_dir("client");
            let (base, requests) = maven(None);
            let neoforge = Loaders::new(&dir).with_base(base);
            let inst = neoforge_installation(&dir, None);
            let java = fake_java(&dir, 0);

            let client = neoforge.ensure_client(&inst, &java).await.unwrap();
            assert_eq!(client.version, VERSION);
            let saved = load_installation(&dir, "Colony").unwrap();
            assert_eq!(saved.loader.as_ref().unwrap().version, Some(VERSION.into()));

            let before = requests.load(Ordering::SeqCst);
            neoforge.ensure_client(&saved, &java).await.unwrap();
            assert_eq!(
                requests.load(Ordering::SeqCst),
                before,
                "no second download"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn forge_uses_its_own_names_and_options() {
            use std::os::unix::fs::PermissionsExt;
            let dir = temp_dir("forge");
            let jar = b"forge installer".to_vec();
            let digest: String = Sha256::digest(&jar)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let installer = "/1.20.1-47.4.32/forge-1.20.1-47.4.32-installer.jar";
            let (base, _) = serve_paths(HashMap::from([
                (
                    "/maven-metadata.xml".to_string(),
                    b"<version>1.20.1-47.4.32</version><version>1.21.1-52.1.0</version>".to_vec(),
                ),
                (format!("{installer}.sha256"), digest.into_bytes()),
                (installer.to_string(), jar),
            ]));
            let java = dir.join("java");
            let script = r#"#!/bin/sh
case "$3" in
--installClient) d="$4/versions/1.20.1-forge-47.4.32"; mkdir -p "$d"
  echo '{"mainClass":"Boot","libraries":[]}' > "$d/1.20.1-forge-47.4.32.json";;
--installServer) d="$4/libraries/net/minecraftforge/forge/1.20.1-47.4.32"; mkdir -p "$d"
  touch "$d/unix_args.txt";;
*) exit 3;;
esac
"#;
            std::fs::write(&java, script).unwrap();
            std::fs::set_permissions(&java, std::fs::Permissions::from_mode(0o755)).unwrap();

            let loaders = Loaders::new(&dir).with_base(base);
            let inst = installation_with(&dir, "1.20.1", Loader::Forge);
            let client = loaders.ensure_client(&inst, &java).await.unwrap();
            assert_eq!(client.version, "47.4.32");
            let server_dir = inst.dir(&dir).join("server");
            loaders
                .ensure_server(&inst, &java, &server_dir)
                .await
                .unwrap();
            let args = "@libraries/net/minecraftforge/forge/1.20.1-47.4.32/unix_args.txt";
            assert_eq!(
                server_arguments(&server_dir, &inst).unwrap(),
                ["-Xmx4G", args, "nogui"]
            );
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn failed_client_install_is_not_mistaken_for_a_finished_one() {
            let dir = temp_dir("client-fail");
            let neoforge = Loaders::new(&dir).with_base(maven(None).0);
            let inst = neoforge_installation(&dir, Some(VERSION));
            let err = neoforge
                .ensure_client(&inst, &fake_java(&dir, 1))
                .await
                .unwrap_err();
            assert!(err.to_string().contains("There was an error"), "{err}");
            assert!(!neoforge
                .build_dir(Loader::NeoForge, VERSION)
                .join("client")
                .exists());

            neoforge
                .ensure_client(&inst, &fake_java(&dir, 0))
                .await
                .expect("a retry succeeds");
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn installer_with_a_wrong_hash_is_never_run() {
            let dir = temp_dir("hash");
            let neoforge = Loaders::new(&dir).with_base(maven(Some("00")).0);
            let inst = neoforge_installation(&dir, Some(VERSION));
            let err = neoforge
                .ensure_client(&inst, &fake_java(&dir, 0))
                .await
                .unwrap_err();
            assert!(matches!(err, LoaderError::HashMismatch(_)), "{err}");
            assert!(!neoforge
                .build_dir(Loader::NeoForge, VERSION)
                .join("installer.jar")
                .exists());
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn server_install_is_ready_until_forgotten() {
            let dir = temp_dir("server");
            let neoforge = Loaders::new(&dir).with_base(maven(None).0);
            let inst = neoforge_installation(&dir, Some(VERSION));
            let server_dir = inst.dir(&dir).join("server");
            assert_eq!(installed_server(&server_dir, &inst), None);
            assert_eq!(server_arguments(&server_dir, &inst), None);

            let args = neoforge
                .ensure_server(&inst, &fake_java(&dir, 0), &server_dir)
                .await
                .unwrap();
            assert_eq!(installed_server(&server_dir, &inst), Some(args));
            assert_eq!(
                server_arguments(&server_dir, &inst).unwrap(),
                [
                    "-Xmx4G".to_string(),
                    "@user_jvm_args.txt".to_string(),
                    format!("@{}", Loader::NeoForge.server_args_file(VERSION)),
                    "nogui".to_string()
                ]
            );

            let mut more = inst.clone();
            more.memory_gb = Some(8);
            let args = server_arguments(&server_dir, &more).unwrap();
            assert_eq!(args[..2], ["@user_jvm_args.txt", "-Xmx8G"], "last one wins");

            let mut other = inst.clone();
            other.loader.as_mut().unwrap().version = Some("21.1.1".into());
            assert_eq!(installed_server(&server_dir, &other), None, "other version");
            forget_server(&server_dir).unwrap();
            assert_eq!(installed_server(&server_dir, &inst), None);
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// A vanilla installation with a world and a vanilla server jar.
        fn vanilla_installation(dir: &Path) -> Installation {
            let inst = create_installation(dir, "Hub", "1.21.1", true).unwrap();
            let base = inst.dir(dir);
            std::fs::create_dir_all(base.join("saves/Home")).unwrap();
            std::fs::write(base.join("saves/Home/level.dat"), "home").unwrap();
            std::fs::write(base.join("server/server.jar"), "vanilla").unwrap();
            inst
        }

        fn write_mod(dir: &Path, inst: &mut Installation, name: &str, metadata: &str) {
            let file = format!("{name}.jar");
            let path = inst.dir(dir).join("mods").join(&file);
            let mut jar = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
            let options = zip::write::SimpleFileOptions::default();
            jar.start_file(metadata, options).unwrap();
            jar.finish().unwrap();
            inst.mods.push(installation::ModEntry {
                source: installation::ModSource::Local {
                    original_path: String::new(),
                },
                project_name: name.into(),
                version_number: "1".into(),
                file,
                dependencies: Vec::new(),
                added_at: 0,
            });
        }

        #[tokio::test]
        async fn add_to_saves_a_restore_point_and_names_mods_for_other_loaders() {
            let dir = temp_dir("add");
            let mut inst = vanilla_installation(&dir);
            write_mod(&dir, &mut inst, "Good", "META-INF/neoforge.mods.toml");
            write_mod(&dir, &mut inst, "Fabric", "fabric.mod.json");
            write_mod(&dir, &mut inst, "Forge", "META-INF/mods.toml");
            installation::save_installation(&dir, &mut inst).unwrap();

            let neoforge = Loaders::new(&dir).with_base(maven(None).0);
            let added = neoforge.add_to("Hub", Loader::NeoForge).await.unwrap();
            assert_eq!(added.other_mods, ["Fabric", "Forge"]);
            let point = &added.restore_point;
            assert!(point.dir.join("saves/Home/level.dat").is_file());
            assert!(added.summary().contains("won't load: Fabric, Forge"));
            assert!(added.summary().contains("Before adding NeoForge"));

            let saved = load_installation(&dir, "Hub").unwrap();
            assert_eq!(saved.active_loader(), Some(Loader::NeoForge.id()));
            assert_eq!(saved.loader.unwrap().version, Some(VERSION.into()));
            assert_eq!(saved.mods.len(), 3);
            assert!(!inst.dir(&dir).join("server/server.jar").exists());
            assert!(!restore_point::is_locked(&dir, "Hub"));

            let again = neoforge.add_to("Hub", Loader::NeoForge).await.unwrap_err();
            assert!(matches!(again, LoaderError::AlreadyAdded(_)), "{again}");

            restore_point::restore(&dir, "Hub", &point.id, true).unwrap();
            let vanilla = load_installation(&dir, "Hub").unwrap();
            assert_eq!(vanilla.active_loader(), None);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn the_loader_for_installed_mods_runs_most_of_them() {
            let dir = temp_dir("best");
            let mut inst = vanilla_installation(&dir);
            assert_eq!(best_for_installed(&dir, &inst), Some(Loader::NeoForge));
            write_mod(&dir, &mut inst, "A", "fabric.mod.json");
            write_mod(&dir, &mut inst, "B", "fabric.mod.json");
            write_mod(&dir, &mut inst, "C", "META-INF/mods.toml");
            assert_eq!(best_for_installed(&dir, &inst), Some(Loader::Fabric));
            inst.mc_version = "1.12.2".into();
            assert_eq!(best_for_installed(&dir, &inst), None);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn add_to_changes_nothing_when_it_cannot_finish() {
            let dir = temp_dir("add-fail");
            let inst = vanilla_installation(&dir);
            let unchanged = || {
                let saved = load_installation(&dir, "Hub").unwrap();
                saved.loader.is_none() && inst.dir(&dir).join("server/server.jar").is_file()
            };

            // No NeoForge build: not even a backup is made.
            let (empty, _) = serve_paths(HashMap::from([(
                "/maven-metadata.xml".to_string(),
                b"<version>21.4.1</version>".to_vec(),
            )]));
            let err = Loaders::new(&dir)
                .with_base(empty)
                .add_to("Hub", Loader::NeoForge)
                .await;
            assert!(matches!(err, Err(LoaderError::NoBuild(..))));
            assert!(unchanged());
            assert!(!dir.join("restore-points").exists());

            // The worlds cannot be copied.
            let world = inst.dir(&dir).join("saves/Home");
            std::os::unix::fs::symlink(&world, world.join("link")).unwrap();
            let neoforge = Loaders::new(&dir).with_base(maven(None).0);
            let err = neoforge.add_to("Hub", Loader::NeoForge).await;
            assert!(matches!(err, Err(LoaderError::RestorePoint(_))));
            assert!(unchanged());
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn nothing_starts_while_worlds_are_copied() {
            let dir = temp_dir("busy");
            let inst = vanilla_installation(&dir);
            let _lock = InstallationLock::acquire(&dir, "Hub").unwrap();
            let game = crate::core::launcher::build_launch_command(&dir, &inst).await;
            assert!(game.unwrap_err().to_string().contains("being changed"));
            let mut manager = crate::core::server_process::ServerManager::new(&dir);
            let server = manager.start(&inst).await;
            assert!(server.unwrap_err().to_string().contains("being changed"));
            let neoforge = Loaders::new(&dir).with_base(maven(None).0);
            let err = neoforge.add_to("Hub", Loader::NeoForge).await;
            assert!(matches!(err, Err(LoaderError::Busy(_))));
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn unsupported_minecraft_versions_fail_without_a_request() {
            let dir = temp_dir("unsupported");
            let (base, requests) = maven(None);
            let mut inst = neoforge_installation(&dir, None);
            inst.mc_version = "1.20.1".into(); // Forge only
            let err = Loaders::new(&dir)
                .with_base(base)
                .resolve_version(&inst)
                .await
                .unwrap_err();
            assert!(matches!(err, LoaderError::NoBuild(..)), "{err}");
            assert_eq!(requests.load(Ordering::SeqCst), 0);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
