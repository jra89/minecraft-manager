//! Installation model, storage layout and CRUD registry.
//!
//! An installation lives at `data/installations/{name}/`:
//!
//! ```text
//! {name}/
//! ├── mc-manager.json   ← the manifest (the [`Installation`] struct)
//! ├── mods/             ← mod files (*.jar / *.zip)
//! ├── resourcepacks/    ← resource pack files
//! ├── config/           ← game / server configuration
//! ├── server/           ← dedicated server files (only if the server is enabled)
//! └── logs/             ← server and game logs
//! ```
//!
//! The directory *is* the registry: [`list_installations`] scans
//! `data/installations/` for sub-directories containing a [`MANIFEST_FILE`].
//! There is no central index file to keep in sync, so deleting an
//! installation is just deleting its directory ([`delete_installation`]).
//!
//! All manifest writes are atomic (write a temp file in the same directory,
//! then rename it over the manifest), so a crashed write can never leave a
//! truncated `mc-manager.json` behind.

use crate::core::loader;
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// File name of the installation manifest inside an installation directory.
pub const MANIFEST_FILE: &str = "mc-manager.json";

/// Subdirectories created for every new installation.
pub const COMMON_SUBDIRS: [&str; 4] = ["mods", "resourcepacks", "config", "logs"];

/// Subdirectory created only when the installation runs a dedicated server.
pub const SERVER_SUBDIR: &str = "server";

/// Memory (GB) the user can give an installation.
pub const MEMORY_GB_RANGE: RangeInclusive<u32> = 1..=64;
/// Memory (GB) for vanilla Minecraft when the user did not choose.
const VANILLA_MEMORY_GB: u32 = 2;
/// Memory (GB) with a mod loader when the user did not choose; mods need
/// more than vanilla.
const MODDED_MEMORY_GB: u32 = 4;

/// Maximum length of an installation name (it becomes a directory name).
const MAX_NAME_LEN: usize = 100;

/// Errors produced by the installation registry.
#[derive(Debug, Error)]
pub enum InstallationError {
    #[error("invalid installation name {name:?}: {reason}")]
    InvalidName { name: String, reason: String },

    #[error("invalid Minecraft version {0:?}")]
    InvalidMcVersion(String),

    #[error(
        "{0} GB of memory is not possible: choose {} to {} GB",
        MEMORY_GB_RANGE.start(), MEMORY_GB_RANGE.end()
    )]
    InvalidMemory(u32),

    #[error("{0:?} is not a player name: use 1 to 16 letters, digits or _")]
    InvalidPlayer(String),

    #[error("installation {0} already exists")]
    AlreadyExists(String),

    #[error("installation {0} not found")]
    NotFound(String),

    /// The manifest file exists but is not a valid [`Installation`] document.
    #[error("corrupt installation manifest {}: {source}", path.display())]
    CorruptManifest {
        path: PathBuf,
        source: serde_json::Error,
    },

    #[error("failed to serialize installation manifest: {0}")]
    Json(#[from] serde_json::Error),

    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Where a mod or resource pack came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum ModSource {
    /// A project on <https://modrinth.com>, identified by its slug.
    #[serde(rename = "modrinth")]
    Modrinth { slug: String },
    /// A project on <https://www.curseforge.com>, identified by its numeric id.
    #[serde(rename = "curseforge")]
    CurseForge { id: u64 },
    /// A mod on LDTTeam's own server (MineColonies and the mods it needs).
    #[serde(rename = "ldtteam")]
    Ldtteam { artifact: String },
    /// A file the user copied from their own machine.
    #[serde(rename = "local")]
    Local {
        #[serde(rename = "originalPath")]
        original_path: String,
    },
}

impl fmt::Display for ModSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ModSource::Modrinth { slug } => write!(f, "modrinth:{slug}"),
            ModSource::CurseForge { id } => write!(f, "curseforge:{id}"),
            ModSource::Ldtteam { artifact } => write!(f, "ldtteam:{artifact}"),
            ModSource::Local { original_path } => write!(f, "local:{original_path}"),
        }
    }
}

/// A mod installed in an installation's `mods/` directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModEntry {
    /// Where the mod came from.
    pub source: ModSource,
    /// Human-readable project name (e.g. "Sodium").
    pub project_name: String,
    /// Version string of the installed mod (e.g. "0.6.0+1.21.11").
    pub version_number: String,
    /// File name of the mod inside `mods/`.
    pub file: String,
    /// Project dependencies that were pulled in with this mod.
    #[serde(default)]
    pub dependencies: Vec<String>,
    /// Unix timestamp (seconds) when the mod was added.
    pub added_at: i64,
}

/// A resource pack installed in an installation's `resourcepacks/` directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackEntry {
    /// Human-readable pack name.
    pub name: String,
    /// Where the pack came from.
    pub source: ModSource,
    /// File name of the pack inside `resourcepacks/`.
    pub file: String,
    /// Unix timestamp (seconds) when the pack was added.
    pub added_at: i64,
    /// Whether the pack is passed to the game/server at launch.
    ///
    /// A pack is recorded as enabled the moment the user selects it
    /// (adds it to the installation); the launcher reads
    /// [`Installation::enabled_resourcepacks`] to know which packs to
    /// apply. Manifests written before this field existed deserialize as
    /// `true` — a pack that was explicitly selected was always applied.
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

/// serde default for [`PackEntry::enabled`] (see its docs).
fn default_enabled() -> bool {
    true
}

/// Dedicated server configuration for an installation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerConfig {
    /// Whether this installation runs a dedicated server.
    pub enabled: bool,
    /// `server.properties` key/value pairs (empty until configured).
    /// A [`BTreeMap`] so the serialized manifest is deterministic.
    #[serde(default)]
    pub properties: BTreeMap<String, String>,
}

/// The installation manifest (`mc-manager.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Installation {
    /// Installation name — also the name of its directory.
    pub name: String,
    /// Minecraft version the installation runs (e.g. "1.21.11").
    pub mc_version: String,
    /// Unix timestamp (seconds) when the installation was created.
    pub created_at: i64,
    /// Unix timestamp (seconds) when the manifest was last saved.
    pub updated_at: i64,
    /// Installed mods.
    #[serde(default)]
    pub mods: Vec<ModEntry>,
    /// Installed resource packs.
    #[serde(default)]
    pub resourcepacks: Vec<PackEntry>,
    /// Dedicated server configuration.
    #[serde(default)]
    pub server: ServerConfig,
    /// The mod loader the installation was set up for (recorded on import;
    /// `None` = vanilla / not recorded). Loaders the app cannot start are
    /// informational (see [`Installation::active_loader`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader: Option<ModLoader>,
    /// The folder this installation was imported from (absent for
    /// installations created from scratch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imported_from: Option<String>,
    /// Most memory (GB) Java may use, for the game and for the dedicated
    /// server each (`None` = [`Installation::default_memory_gb`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_gb: Option<u32>,
    /// Who the game is played as (`None` = a player made up from the
    /// installation's name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub player: Option<Player>,
}

/// A player identity. Worlds and mods recognize the player by the UUID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Player {
    pub name: String,
    /// Lower-case, with dashes.
    pub uuid: String,
}

impl Player {
    /// Whether Minecraft accepts `name`.
    pub fn is_valid_name(name: &str) -> bool {
        let allowed = |c: char| c.is_ascii_alphanumeric() || c == '_';
        (1..=16).contains(&name.len()) && name.chars().all(allowed)
    }

    /// Whether `uuid` has the form `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`.
    pub fn is_valid_uuid(uuid: &str) -> bool {
        let lengths = uuid.split('-').map(str::len);
        lengths.eq([8, 4, 4, 4, 12]) && uuid.chars().all(|c| c == '-' || c.is_ascii_hexdigit())
    }
}

/// A mod loader (or server platform) and its version, e.g. `forge 47.2.0`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModLoader {
    /// Lower-case loader id: `forge`, `neoforge`, `fabric`, `quilt`,
    /// `paper`, `purpur`, `spigot`.
    pub kind: String,
    /// Loader version, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

impl Installation {
    /// A fresh, not-yet-persisted installation manifest.
    pub fn new(
        name: impl Into<String>,
        mc_version: impl Into<String>,
        server_enabled: bool,
    ) -> Self {
        let now = now_secs();
        Self {
            name: name.into(),
            mc_version: mc_version.into(),
            created_at: now,
            updated_at: now,
            mods: Vec::new(),
            resourcepacks: Vec::new(),
            server: ServerConfig {
                enabled: server_enabled,
                ..Default::default()
            },
            loader: None,
            imported_from: None,
            memory_gb: None,
            player: None,
        }
    }

    /// Memory (GB) used when the user did not choose an amount.
    pub fn default_memory_gb(&self) -> u32 {
        if self.active_loader().is_some() {
            MODDED_MEMORY_GB
        } else {
            VANILLA_MEMORY_GB
        }
    }

    /// The Java argument that limits the memory, e.g. `-Xmx4G`.
    pub fn max_heap_arg(&self) -> String {
        // Clamped, because a manifest can be edited by hand.
        let gb = self.memory_gb.map_or(self.default_memory_gb(), |gb| {
            gb.clamp(*MEMORY_GB_RANGE.start(), *MEMORY_GB_RANGE.end())
        });
        format!("-Xmx{gb}G")
    }

    /// The mod loader that is started with the game (`None` = vanilla,
    /// also for recorded loaders the app cannot install).
    pub fn active_loader(&self) -> Option<&str> {
        self.loader
            .as_ref()
            .map(|loader| loader.kind.as_str())
            .filter(|kind| loader::can_start(kind, &self.mc_version))
    }

    /// Directory of this installation under `data_dir`.
    pub fn dir(&self, data_dir: &Path) -> PathBuf {
        installation_dir(data_dir, &self.name)
    }

    /// The resource packs that are enabled at launch — the ones the user
    /// selected and has not disabled. The launcher passes these to the
    /// game/server.
    pub fn enabled_resourcepacks(&self) -> Vec<&PackEntry> {
        self.resourcepacks
            .iter()
            .filter(|pack| pack.enabled)
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Path helpers
// ---------------------------------------------------------------------------

/// `data/installations/` — the registry root.
pub fn installations_root(data_dir: &Path) -> PathBuf {
    data_dir.join("installations")
}

/// `data/installations/{name}` — the directory of one installation.
pub fn installation_dir(data_dir: &Path, name: &str) -> PathBuf {
    installations_root(data_dir).join(name)
}

/// Path to the manifest inside an installation directory.
pub fn manifest_path(installation_dir: &Path) -> PathBuf {
    installation_dir.join(MANIFEST_FILE)
}

/// Current Unix time in seconds (0 if the system clock is before the epoch).
pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Name validation
// ---------------------------------------------------------------------------

fn invalid_name(name: &str, reason: impl Into<String>) -> InstallationError {
    InstallationError::InvalidName {
        name: name.to_string(),
        reason: reason.into(),
    }
}

/// Validate an installation name.
///
/// A name becomes a directory name, so it must be a single, non-empty path
/// component that is safe on Windows as well.
pub fn validate_name(name: &str) -> Result<(), InstallationError> {
    if name.is_empty() {
        return Err(invalid_name(name, "must not be empty"));
    }
    if name.len() > MAX_NAME_LEN {
        return Err(invalid_name(
            name,
            format!("longer than {MAX_NAME_LEN} characters"),
        ));
    }
    if name == "." || name == ".." {
        return Err(invalid_name(name, "is a reserved path"));
    }
    if name.contains(['/', '\\', '\0']) {
        return Err(invalid_name(name, "must not contain path separators"));
    }
    // Windows reserved device names (with or without an extension).
    let upper = name.to_ascii_uppercase();
    let stem = upper.split(['.', ' ', '-']).next().unwrap_or("");
    if matches!(stem, "CON" | "PRN" | "AUX" | "NUL") {
        return Err(invalid_name(name, "is a reserved Windows device name"));
    }
    for (prefix, max) in [("COM", 9u32), ("LPT", 9u32)] {
        if let Some(rest) = stem.strip_prefix(prefix) {
            if let Ok(n) = rest.parse::<u32>() {
                if (1..=max).contains(&n) {
                    return Err(invalid_name(name, "is a reserved Windows device name"));
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------

/// List all installations under `data_dir`, sorted by name.
///
/// Directories without a readable manifest are skipped (with a warning)
/// instead of failing the whole list.
pub fn list_installations(data_dir: &Path) -> Result<Vec<Installation>, InstallationError> {
    let root = installations_root(data_dir);
    let read_dir = match fs::read_dir(&root) {
        Ok(dirs) => dirs,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let mut installations = Vec::new();
    for entry in read_dir {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if !path.is_dir() || name.starts_with('.') {
            continue;
        }
        match load_installation(data_dir, &name) {
            Ok(installation) => installations.push(installation),
            // A directory that is not (yet) an installation: skip it.
            Err(InstallationError::NotFound(_))
            | Err(InstallationError::CorruptManifest { .. }) => {
                tracing::warn!(dir = %path.display(), "skipping directory without a readable manifest");
            }
            Err(err) => return Err(err),
        }
    }
    installations.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(installations)
}

/// Load one installation's manifest from disk.
pub fn load_installation(data_dir: &Path, name: &str) -> Result<Installation, InstallationError> {
    let name = name.trim();
    validate_name(name)?;
    let path = manifest_path(&installation_dir(data_dir, name));
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(InstallationError::NotFound(name.to_string()))
        }
        Err(err) => return Err(err.into()),
    };
    let mut installation: Installation = serde_json::from_str(&text)
        .map_err(|source| InstallationError::CorruptManifest { path, source })?;
    // The directory is the source of truth for the name (a manifest can be
    // stale after a manual rename of the directory).
    if installation.name != name {
        tracing::warn!(
            dir = name,
            manifest = %installation.name,
            "manifest name differs from directory name; using the directory name"
        );
        installation.name = name.to_string();
    }
    Ok(installation)
}

/// Create a new installation at `data/installations/{name}`.
///
/// If an installation with `name` already exists, `-2`, `-3`, ... suffixes
/// are appended until a free name is found (the actually used name is in the
/// returned [`Installation`]). The dedicated server directory is created
/// only when `server_enabled` is true.
pub fn create_installation(
    data_dir: &Path,
    name: &str,
    mc_version: &str,
    server_enabled: bool,
) -> Result<Installation, InstallationError> {
    let name = name.trim();
    validate_name(name)?;
    let mc_version = mc_version.trim();
    if mc_version.is_empty() {
        return Err(InstallationError::InvalidMcVersion(mc_version.to_string()));
    }

    let final_name = unique_installation_name(data_dir, name);
    let dir = installation_dir(data_dir, &final_name);
    fs::create_dir_all(&dir)?;
    for sub in COMMON_SUBDIRS {
        fs::create_dir_all(dir.join(sub))?;
    }
    if server_enabled {
        fs::create_dir_all(dir.join(SERVER_SUBDIR))?;
    }

    let installation = Installation::new(final_name, mc_version, server_enabled);
    write_manifest_atomic(&dir, &installation)?;
    Ok(installation)
}

/// `name`, or the first free `name-2`, `name-3`, ...
fn unique_installation_name(data_dir: &Path, name: &str) -> String {
    if !installation_dir(data_dir, name).exists() {
        return name.to_string();
    }
    let mut candidate = 2u32;
    loop {
        let with_suffix = format!("{name}-{candidate}");
        if !installation_dir(data_dir, &with_suffix).exists() {
            return with_suffix;
        }
        candidate += 1;
    }
}

/// Persist an installation's manifest, bumping `updated_at`.
///
/// The write is atomic (temp file + rename inside the installation
/// directory).
pub fn save_installation(
    data_dir: &Path,
    installation: &mut Installation,
) -> Result<(), InstallationError> {
    validate_name(&installation.name)?;
    let dir = installation_dir(data_dir, &installation.name);
    if !dir.is_dir() {
        return Err(InstallationError::NotFound(installation.name.clone()));
    }
    installation.updated_at = now_secs();
    write_manifest_atomic(&dir, installation)
}

/// Switch an installation to another Minecraft version and save it.
///
/// Only the manifest changes: mods and resource packs stay as they are
/// (the caller warns that they were picked for the old version), and the
/// client files for the new version are installed on the next Play. The
/// recorded loader version is dropped, because loader builds belong to one
/// Minecraft version; the next install picks the matching one. A no-op when the installation already uses `mc_version`.
pub fn set_installation_version(
    data_dir: &Path,
    name: &str,
    mc_version: &str,
) -> Result<Installation, InstallationError> {
    let mc_version = mc_version.trim();
    if mc_version.is_empty() {
        return Err(InstallationError::InvalidMcVersion(mc_version.to_string()));
    }
    let mut installation = load_installation(data_dir, name.trim())?;
    if installation.mc_version != mc_version {
        installation.mc_version = mc_version.to_string();
        if let Some(loader) = installation.loader.as_mut() {
            loader.version = None;
        }
        save_installation(data_dir, &mut installation)?;
    }
    Ok(installation)
}

/// Set how much memory (GB) an installation may use and who it is played as;
/// `None` goes back to the default. Applies from the next start.
pub fn set_installation_options(
    data_dir: &Path,
    name: &str,
    memory_gb: Option<u32>,
    player: Option<Player>,
) -> Result<Installation, InstallationError> {
    if let Some(gb) = memory_gb.filter(|gb| !MEMORY_GB_RANGE.contains(gb)) {
        return Err(InstallationError::InvalidMemory(gb));
    }
    let invalid = |p: &&Player| !Player::is_valid_name(&p.name) || !Player::is_valid_uuid(&p.uuid);
    if let Some(player) = player.as_ref().filter(invalid) {
        return Err(InstallationError::InvalidPlayer(player.name.clone()));
    }
    let mut installation = load_installation(data_dir, name)?;
    if installation.memory_gb != memory_gb || installation.player != player {
        installation.memory_gb = memory_gb;
        installation.player = player;
        save_installation(data_dir, &mut installation)?;
    }
    Ok(installation)
}

/// Write the manifest to `{dir}/mc-manager.json` via temp-file + rename so a
/// crashed write can never leave a truncated manifest behind.
fn write_manifest_atomic(dir: &Path, installation: &Installation) -> Result<(), InstallationError> {
    let dest = manifest_path(dir);
    let text = serde_json::to_string_pretty(installation)?;
    let tmp = dest.with_file_name(format!("{MANIFEST_FILE}.tmp.{}", std::process::id()));
    fs::write(&tmp, &text)?;
    if let Err(err) = fs::rename(&tmp, &dest) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

/// Delete an installation (its whole directory). The directory scan is the
/// registry, so there is nothing else to update.
pub fn delete_installation(data_dir: &Path, name: &str) -> Result<(), InstallationError> {
    let name = name.trim();
    validate_name(name)?;
    let dir = installation_dir(data_dir, name);
    if !dir.is_dir() {
        return Err(InstallationError::NotFound(name.to_string()));
    }
    fs::remove_dir_all(&dir)?;
    Ok(())
}

/// Rename an installation: moves the directory and updates the manifest.
///
/// Fails with [`InstallationError::AlreadyExists`] if `new_name` is taken;
/// a no-op rename (same name) just loads and returns the installation.
pub fn rename_installation(
    data_dir: &Path,
    old_name: &str,
    new_name: &str,
) -> Result<Installation, InstallationError> {
    let old_name = old_name.trim();
    let new_name = new_name.trim();
    validate_name(old_name)?;
    validate_name(new_name)?;
    if old_name == new_name {
        return load_installation(data_dir, old_name);
    }
    let old_dir = installation_dir(data_dir, old_name);
    if !old_dir.is_dir() {
        return Err(InstallationError::NotFound(old_name.to_string()));
    }
    if installation_dir(data_dir, new_name).exists() {
        return Err(InstallationError::AlreadyExists(new_name.to_string()));
    }
    let mut installation = load_installation(data_dir, old_name)?;
    installation.name = new_name.to_string();
    write_manifest_atomic(&old_dir, &installation)?;
    fs::rename(&old_dir, installation_dir(data_dir, new_name))?;
    Ok(installation)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    /// A fresh, unique, empty data dir (with the installations root).
    fn temp_data_dir() -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let thread = std::thread::current().id();
        let dir = std::env::temp_dir().join(format!(
            "mc-manager-model-test-{}-{:?}-{n}",
            std::process::id(),
            thread
        ));
        fs::create_dir_all(installations_root(&dir)).unwrap();
        dir
    }

    fn cleanup(dir: &Path) {
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn set_installation_version_updates_the_manifest_only() {
        let dir = temp_data_dir();
        let mut inst = create_installation(&dir, "Colony", "26.3", false).unwrap();
        inst.mods.push(sample_mod());
        inst.loader = Some(ModLoader {
            kind: "neoforge".into(),
            version: Some("26.3.0.5".into()),
        });
        save_installation(&dir, &mut inst).unwrap();

        let switched = set_installation_version(&dir, "Colony", " 1.21.1 ").unwrap();
        assert_eq!(switched.mc_version, "1.21.1");
        let loader = switched.loader.as_ref().unwrap();
        assert_eq!(loader.kind, "neoforge", "the loader is kept");
        assert_eq!(loader.version, None, "its build was for 26.3");
        let loaded = load_installation(&dir, "Colony").unwrap();
        assert_eq!(loaded.mc_version, "1.21.1");
        assert_eq!(loaded.mods, vec![sample_mod()], "mods are kept");

        assert!(matches!(
            set_installation_version(&dir, "Colony", "  "),
            Err(InstallationError::InvalidMcVersion(_))
        ));
        assert!(matches!(
            set_installation_version(&dir, "Missing", "1.21.1"),
            Err(InstallationError::NotFound(_))
        ));
        cleanup(&dir);
    }

    #[test]
    fn memory_defaults_depend_on_the_loader_and_the_choice_wins() {
        let mut inst = Installation::new("Test", "1.21.1", true);
        assert_eq!(inst.max_heap_arg(), "-Xmx2G");
        inst.loader = Some(loader::Loader::NeoForge.into());
        assert_eq!(inst.max_heap_arg(), "-Xmx4G");
        inst.memory_gb = Some(10);
        assert_eq!(inst.max_heap_arg(), "-Xmx10G");
        // Edited by hand.
        inst.memory_gb = Some(0);
        assert_eq!(inst.max_heap_arg(), "-Xmx1G");
        inst.memory_gb = Some(u32::MAX);
        assert_eq!(inst.max_heap_arg(), "-Xmx64G");
    }

    #[test]
    fn set_installation_options_saves_resets_and_validates() {
        let dir = temp_data_dir();
        create_installation(&dir, "Test", "1.21.1", false).unwrap();
        let text = || fs::read_to_string(manifest_path(&installation_dir(&dir, "Test"))).unwrap();
        assert!(!text().contains("memoryGb"));

        let player = Player {
            name: "Karin".into(),
            uuid: "11111111-2222-4333-8444-555555555555".into(),
        };
        set_installation_options(&dir, "Test", Some(8), Some(player.clone())).unwrap();
        assert!(text().contains("\"memoryGb\": 8"));
        for gb in [0, 65] {
            assert!(matches!(
                set_installation_options(&dir, "Test", Some(gb), None),
                Err(InstallationError::InvalidMemory(_))
            ));
        }
        let loaded = load_installation(&dir, "Test").unwrap();
        assert_eq!(loaded.memory_gb, Some(8));
        assert_eq!(loaded.player, Some(player.clone()));
        for (name, uuid) in [
            ("", &*player.uuid),
            ("No spaces", &player.uuid),
            ("Ok", "1-2"),
        ] {
            let (name, uuid) = (name.to_string(), uuid.to_string());
            assert!(matches!(
                set_installation_options(&dir, "Test", None, Some(Player { name, uuid })),
                Err(InstallationError::InvalidPlayer(_))
            ));
        }

        set_installation_options(&dir, "Test", None, None).unwrap();
        assert!(!text().contains("memoryGb") && !text().contains("player"));
        assert!(matches!(
            set_installation_options(&dir, "Missing", Some(8), None),
            Err(InstallationError::NotFound(_))
        ));
        cleanup(&dir);
    }

    fn sample_mod() -> ModEntry {
        ModEntry {
            source: ModSource::Modrinth {
                slug: "sodium".into(),
            },
            project_name: "Sodium".into(),
            version_number: "0.6.0".into(),
            file: "sodium-0.6.0.jar".into(),
            dependencies: vec!["starlight".into()],
            added_at: 1_700_000_000,
        }
    }

    #[test]
    fn manifest_roundtrip_and_json_shape() {
        let mut inst = Installation::new("Test", "1.21.11", true);
        inst.mods.push(sample_mod());
        inst.resourcepacks.push(PackEntry {
            name: "Fafula".into(),
            source: ModSource::CurseForge { id: 478306 },
            file: "fafula.zip".into(),
            added_at: 1_700_000_456,
            enabled: true,
        });
        inst.server.properties.insert("port".into(), "25565".into());
        inst.server
            .properties
            .insert("gamemode".into(), "survival".into());

        let text = serde_json::to_string_pretty(&inst).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        // camelCase manifest fields with the spec'd layout.
        assert_eq!(value["name"], "Test");
        assert_eq!(value["mcVersion"], "1.21.11");
        assert_eq!(value["createdAt"], inst.created_at);
        assert_eq!(value["updatedAt"], inst.updated_at);
        assert_eq!(value["server"]["enabled"], true);
        assert_eq!(value["server"]["properties"]["port"], "25565");
        // Tagged mod/pack sources.
        assert_eq!(value["mods"][0]["source"]["kind"], "modrinth");
        assert_eq!(value["mods"][0]["source"]["slug"], "sodium");
        assert_eq!(value["mods"][0]["projectName"], "Sodium");
        assert_eq!(value["mods"][0]["versionNumber"], "0.6.0");
        assert_eq!(value["mods"][0]["file"], "sodium-0.6.0.jar");
        assert_eq!(value["mods"][0]["dependencies"][0], "starlight");
        assert_eq!(value["resourcepacks"][0]["source"]["kind"], "curseforge");
        assert_eq!(value["resourcepacks"][0]["source"]["id"], 478306);
        assert_eq!(value["resourcepacks"][0]["enabled"], true);

        let back: Installation = serde_json::from_str(&text).unwrap();
        assert_eq!(back, inst);
    }

    #[test]
    fn pack_entry_enabled_defaults_to_true_for_old_manifests() {
        // A manifest written before the `enabled` field existed must
        // deserialize with the pack enabled (it was explicitly selected).
        let text = r#"{"name":"p","source":{"kind":"modrinth","slug":"faithful"},"file":"faithful.zip","addedAt":1700000000}"#;
        let pack: PackEntry = serde_json::from_str(text).unwrap();
        assert!(pack.enabled);

        // An explicit `enabled: false` is honored.
        let text = r#"{"name":"p","source":{"kind":"modrinth","slug":"faithful"},"file":"faithful.zip","addedAt":1700000000,"enabled":false}"#;
        let pack: PackEntry = serde_json::from_str(text).unwrap();
        assert!(!pack.enabled);

        // The helper reports only the enabled packs.
        let mut inst = Installation::new("P", "1.21.11", false);
        let enabled_pack = PackEntry {
            name: "On".into(),
            source: ModSource::Modrinth { slug: "on".into() },
            file: "on.zip".into(),
            added_at: 1,
            enabled: true,
        };
        let disabled_pack = PackEntry {
            name: "Off".into(),
            source: ModSource::Modrinth { slug: "off".into() },
            file: "off.zip".into(),
            added_at: 2,
            enabled: false,
        };
        inst.resourcepacks.push(enabled_pack.clone());
        inst.resourcepacks.push(disabled_pack);
        let names: Vec<&str> = inst
            .enabled_resourcepacks()
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        assert_eq!(names, vec!["On"]);
    }

    #[test]
    fn mod_source_serde_and_display() {
        let local = ModSource::Local {
            original_path: r"C:\mods\foo.jar".into(),
        };
        let text = serde_json::to_string(&local).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["kind"], "local");
        assert_eq!(value["originalPath"], r"C:\mods\foo.jar");
        let back: ModSource = serde_json::from_str(&text).unwrap();
        assert_eq!(back, local);

        assert_eq!(
            ModSource::Modrinth {
                slug: "sodium".into()
            }
            .to_string(),
            "modrinth:sodium"
        );
        assert_eq!(
            ModSource::CurseForge { id: 42 }.to_string(),
            "curseforge:42"
        );
        assert_eq!(local.to_string(), "local:C:\\mods\\foo.jar");
    }

    #[test]
    fn create_installation_layout() {
        let dir = temp_data_dir();
        let inst = create_installation(&dir, "My Server", "1.21.11", false).unwrap();
        assert_eq!(inst.name, "My Server");
        assert_eq!(inst.mc_version, "1.21.11");
        assert!(!inst.server.enabled);
        assert!(inst.mods.is_empty() && inst.resourcepacks.is_empty());
        assert!(inst.created_at > 0 && inst.created_at <= inst.updated_at);

        let base = installation_dir(&dir, "My Server");
        assert!(manifest_path(&base).is_file());
        for sub in COMMON_SUBDIRS {
            assert!(base.join(sub).is_dir(), "missing subdirectory {sub}");
        }
        assert!(
            !base.join(SERVER_SUBDIR).exists(),
            "server dir must not exist when the server is disabled"
        );
        assert_eq!(list_installations(&dir).unwrap().len(), 1);
        cleanup(&dir);
    }

    #[test]
    fn create_installation_server_enabled() {
        let dir = temp_data_dir();
        let inst = create_installation(&dir, "Srv", "1.21.11", true).unwrap();
        assert!(inst.server.enabled);
        assert!(installation_dir(&dir, &inst.name)
            .join(SERVER_SUBDIR)
            .is_dir());
        cleanup(&dir);
    }

    #[test]
    fn create_installation_collision_suffixing() {
        let dir = temp_data_dir();
        let a = create_installation(&dir, "dup", "1.21.11", false).unwrap();
        let b = create_installation(&dir, "dup", "1.21.11", false).unwrap();
        let c = create_installation(&dir, "dup", "1.20.4", true).unwrap();
        assert_eq!(a.name, "dup");
        assert_eq!(b.name, "dup-2");
        assert_eq!(c.name, "dup-3");
        for name in ["dup", "dup-2", "dup-3"] {
            assert!(installation_dir(&dir, name).is_dir());
        }
        let names: Vec<String> = list_installations(&dir)
            .unwrap()
            .into_iter()
            .map(|i| i.name)
            .collect();
        assert_eq!(names, vec!["dup", "dup-2", "dup-3"]);
        cleanup(&dir);
    }

    #[test]
    fn delete_installation_removes_directory() {
        let dir = temp_data_dir();
        create_installation(&dir, "gone", "1.21.11", true).unwrap();
        let base = installation_dir(&dir, "gone");
        // Put files in the subdirectories to exercise remove_dir_all.
        fs::write(base.join("mods").join("x.jar"), b"fake").unwrap();
        fs::write(base.join("logs").join("latest.log"), b"log").unwrap();
        fs::write(base.join("server").join("server.jar"), b"jar").unwrap();

        delete_installation(&dir, "gone").unwrap();
        assert!(!base.exists());
        assert!(list_installations(&dir).unwrap().is_empty());
        match delete_installation(&dir, "gone") {
            Err(InstallationError::NotFound(name)) => assert_eq!(name, "gone"),
            other => panic!("expected NotFound, got {other:?}"),
        }
        cleanup(&dir);
    }

    #[test]
    fn load_corrupt_manifest_is_typed_error() {
        let dir = temp_data_dir();
        create_installation(&dir, "broken", "1.21.11", false).unwrap();
        let manifest = manifest_path(&installation_dir(&dir, "broken"));
        fs::write(&manifest, "this is { not json").unwrap();
        match load_installation(&dir, "broken") {
            Err(InstallationError::CorruptManifest { path, source }) => {
                assert_eq!(path, manifest);
                assert!(!source.to_string().is_empty());
            }
            other => panic!("expected CorruptManifest, got {other:?}"),
        }
        // Listing must not fail — it skips the corrupt directory.
        let list = list_installations(&dir).unwrap();
        assert!(list.iter().all(|i| i.name != "broken"));
        cleanup(&dir);
    }

    #[test]
    fn load_manifest_missing_required_fields_is_typed_error() {
        let dir = temp_data_dir();
        create_installation(&dir, "incomplete", "1.21.11", false).unwrap();
        let manifest = manifest_path(&installation_dir(&dir, "incomplete"));
        fs::write(&manifest, r#"{ "name": "incomplete" }"#).unwrap();
        match load_installation(&dir, "incomplete") {
            Err(InstallationError::CorruptManifest { .. }) => {}
            other => panic!("expected CorruptManifest, got {other:?}"),
        }
        cleanup(&dir);
    }

    #[test]
    fn rename_installation_moves_dir_and_manifest() {
        let dir = temp_data_dir();
        create_installation(&dir, "old", "1.21.11", false).unwrap();
        let inst = rename_installation(&dir, "old", "new name").unwrap();
        assert_eq!(inst.name, "new name");
        assert!(!installation_dir(&dir, "old").exists());
        assert!(installation_dir(&dir, "new name").is_dir());
        let loaded = load_installation(&dir, "new name").unwrap();
        assert_eq!(loaded.name, "new name");
        let list = list_installations(&dir).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "new name");
        cleanup(&dir);
    }

    #[test]
    fn rename_installation_errors() {
        let dir = temp_data_dir();
        create_installation(&dir, "a", "1.21.11", false).unwrap();
        create_installation(&dir, "b", "1.21.11", false).unwrap();
        match rename_installation(&dir, "a", "b") {
            Err(InstallationError::AlreadyExists(name)) => assert_eq!(name, "b"),
            other => panic!("expected AlreadyExists, got {other:?}"),
        }
        match rename_installation(&dir, "nope", "b") {
            Err(InstallationError::NotFound(name)) => assert_eq!(name, "nope"),
            other => panic!("expected NotFound, got {other:?}"),
        }
        // A no-op rename still loads fine.
        let inst = rename_installation(&dir, "a", "a").unwrap();
        assert_eq!(inst.name, "a");
        cleanup(&dir);
    }

    #[test]
    fn save_installation_bumps_updated_at_and_leaves_no_tmp() {
        let dir = temp_data_dir();
        let mut inst = create_installation(&dir, "saver", "1.21.11", false).unwrap();
        inst.updated_at = 1; // force an observable bump
        inst.mods.push(sample_mod());
        save_installation(&dir, &mut inst).unwrap();
        assert!(inst.updated_at > 1);
        let on_disk = load_installation(&dir, "saver").unwrap();
        assert_eq!(on_disk.mods.len(), 1);
        assert_eq!(on_disk.mods[0].file, "sodium-0.6.0.jar");
        assert_eq!(on_disk.updated_at, inst.updated_at);
        // No temp files left behind by the atomic write.
        let base = installation_dir(&dir, "saver");
        let leftovers: Vec<String> = fs::read_dir(&base)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
        cleanup(&dir);
    }

    #[test]
    fn save_installation_missing_dir_is_not_found() {
        let dir = temp_data_dir();
        let mut inst = Installation::new("ghost", "1.21.11", false);
        match save_installation(&dir, &mut inst) {
            Err(InstallationError::NotFound(name)) => assert_eq!(name, "ghost"),
            other => panic!("expected NotFound, got {other:?}"),
        }
        cleanup(&dir);
    }

    #[test]
    fn list_skips_directories_without_manifest() {
        let dir = temp_data_dir();
        fs::create_dir_all(installations_root(&dir).join("junk")).unwrap();
        fs::write(installations_root(&dir).join("stray-file.txt"), b"x").unwrap();
        create_installation(&dir, "real", "1.21.11", false).unwrap();
        let list = list_installations(&dir).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "real");
        cleanup(&dir);
    }

    #[test]
    fn load_prefers_directory_name_over_stale_manifest() {
        let dir = temp_data_dir();
        create_installation(&dir, "orig", "1.21.11", false).unwrap();
        // Simulate a manual directory rename.
        fs::rename(
            installation_dir(&dir, "orig"),
            installation_dir(&dir, "renamed-by-hand"),
        )
        .unwrap();
        let inst = load_installation(&dir, "renamed-by-hand").unwrap();
        assert_eq!(inst.name, "renamed-by-hand");
        cleanup(&dir);
    }

    #[test]
    fn invalid_names_rejected() {
        let dir = temp_data_dir();
        for name in [
            "",
            "   ",
            ".",
            "..",
            "a/b",
            "a\\b",
            "CON",
            "com1",
            "NUL.txt",
            &"x".repeat(101),
        ] {
            match create_installation(&dir, name, "1.21.11", false) {
                Err(InstallationError::InvalidName { .. }) => {}
                other => panic!("expected InvalidName for {name:?}, got {other:?}"),
            }
        }
        assert!(list_installations(&dir).unwrap().is_empty());
        cleanup(&dir);
    }

    #[test]
    fn create_requires_mc_version() {
        let dir = temp_data_dir();
        match create_installation(&dir, "no-version", "  ", false) {
            Err(InstallationError::InvalidMcVersion(v)) => assert!(v.is_empty()),
            other => panic!("expected InvalidMcVersion, got {other:?}"),
        }
        cleanup(&dir);
    }
}
