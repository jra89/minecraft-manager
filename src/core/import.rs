//! Import an existing Minecraft folder as a new installation.
//!
//! Two halves:
//!
//! 1. [`scan_folder`] inspects a folder the user picked — a vanilla
//!    `.minecraft`, a launcher instance (CurseForge, Prism/MultiMC,
//!    Modrinth App, GDLauncher, ATLauncher) or a dedicated server folder —
//!    and reports what it found: client or server, the mod loader and its
//!    version, the Minecraft version, mods (with names/versions read from
//!    the jars' own metadata), resource packs, shader packs, configs and
//!    worlds. Nothing is written. Every copyable thing becomes an
//!    [`ImportItem`] the user can include or leave out.
//! 2. [`import_folder`] (or [`create_installation_for`] +
//!    [`copy_into`] for callers that want the copy in the background)
//!    creates the installation and **copies** the included items into it,
//!    recording mods/packs in the manifest. The source folder is never
//!    modified.
//!
//! What is never copied: game/server jars, `versions/`, `libraries/`,
//! `assets/`, logs and crash reports — MC Manager downloads its own
//! client and server files for the detected version.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use regex::Regex;
use serde::Serialize;
use serde_json::Value;
use thiserror::Error;

use super::{disk_space, players};
use crate::core::loader;
use crate::model::installation::{
    self, Installation, InstallationError, ModEntry, ModLoader, ModSource, PackEntry, SERVER_SUBDIR,
};

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// Errors of the scan and the import.
#[derive(Debug, Error)]
pub enum ImportError {
    #[error("{} does not exist or is not a folder", .0.display())]
    NotAFolder(PathBuf),
    #[error(
        "{} does not look like a Minecraft game or server folder (no options.txt, saves, mods, \
         server.properties or launcher files found)",
        .0.display()
    )]
    NotMinecraft(PathBuf),
    #[error("the Minecraft version is unknown — pick the version this folder was played on")]
    MissingVersion,
    #[error("import cancelled")]
    Cancelled,
    #[error("could not copy {}: {source}", path.display())]
    Copy {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error(transparent)]
    Installation(#[from] InstallationError),
}

/// Client game folder or dedicated server folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FolderKind {
    Client,
    Server,
}

impl FolderKind {
    pub fn label(self) -> &'static str {
        match self {
            FolderKind::Client => "Game folder (client)",
            FolderKind::Server => "Dedicated server",
        }
    }
}

/// Which launcher (if any) the folder belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LauncherKind {
    Official,
    CurseForge,
    MultiMc,
    ModrinthApp,
    GdLauncher,
    AtLauncher,
    McManager,
    Unknown,
}

impl LauncherKind {
    pub fn label(self) -> &'static str {
        match self {
            LauncherKind::Official => "Minecraft Launcher",
            LauncherKind::CurseForge => "CurseForge",
            LauncherKind::MultiMc => "Prism Launcher / MultiMC",
            LauncherKind::ModrinthApp => "Modrinth App",
            LauncherKind::GdLauncher => "GDLauncher",
            LauncherKind::AtLauncher => "ATLauncher",
            LauncherKind::McManager => "MC Manager",
            LauncherKind::Unknown => "Plain folder",
        }
    }
}

/// Mod loader / server platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LoaderKind {
    Vanilla,
    Forge,
    NeoForge,
    Fabric,
    Quilt,
    Paper,
    Purpur,
    Spigot,
}

impl LoaderKind {
    /// Lower-case id (stored in the manifest's `loader.kind`).
    pub fn id(self) -> &'static str {
        match self {
            LoaderKind::Vanilla => "vanilla",
            LoaderKind::Forge => "forge",
            LoaderKind::NeoForge => "neoforge",
            LoaderKind::Fabric => "fabric",
            LoaderKind::Quilt => "quilt",
            LoaderKind::Paper => "paper",
            LoaderKind::Purpur => "purpur",
            LoaderKind::Spigot => "spigot",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            LoaderKind::Vanilla => "Vanilla",
            LoaderKind::Forge => "Forge",
            LoaderKind::NeoForge => "NeoForge",
            LoaderKind::Fabric => "Fabric",
            LoaderKind::Quilt => "Quilt",
            LoaderKind::Paper => "Paper",
            LoaderKind::Purpur => "Purpur",
            LoaderKind::Spigot => "Spigot / Bukkit",
        }
    }

    /// A mod loader (mods in `mods/` need it).
    pub fn loads_mods(self) -> bool {
        matches!(
            self,
            LoaderKind::Forge | LoaderKind::NeoForge | LoaderKind::Fabric | LoaderKind::Quilt
        )
    }

    /// A plugin server platform (plugins in `plugins/` need it).
    pub fn loads_plugins(self) -> bool {
        matches!(
            self,
            LoaderKind::Paper | LoaderKind::Purpur | LoaderKind::Spigot
        )
    }

    /// Parse a loader name as launchers write it (`"forge"`, `"NeoForge"`,
    /// `"fabric-loader"`, `"Quilt"`, …).
    pub fn from_name(name: &str) -> Option<LoaderKind> {
        let lower = name.trim().to_ascii_lowercase();
        if lower.contains("neoforge") || lower.contains("neoforged") {
            Some(LoaderKind::NeoForge)
        } else if lower.contains("forge") {
            Some(LoaderKind::Forge)
        } else if lower.contains("fabric") {
            Some(LoaderKind::Fabric)
        } else if lower.contains("quilt") {
            Some(LoaderKind::Quilt)
        } else if lower.contains("purpur") {
            Some(LoaderKind::Purpur)
        } else if lower.contains("paper") {
            Some(LoaderKind::Paper)
        } else if lower.contains("spigot") || lower.contains("bukkit") {
            Some(LoaderKind::Spigot)
        } else if lower == "vanilla" || lower == "none" || lower.is_empty() {
            Some(LoaderKind::Vanilla)
        } else {
            None
        }
    }
}

/// The detected loader with its version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LoaderInfo {
    pub kind: LoaderKind,
    pub version: Option<String>,
}

impl LoaderInfo {
    pub fn vanilla() -> Self {
        LoaderInfo {
            kind: LoaderKind::Vanilla,
            version: None,
        }
    }

    fn new(kind: LoaderKind, version: Option<String>) -> Self {
        let version = version
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        LoaderInfo { kind, version }
    }

    /// `"Forge 47.2.0"`, `"Vanilla"`.
    pub fn display(&self) -> String {
        match &self.version {
            Some(v) => format!("{} {v}", self.kind.label()),
            None => self.kind.label().to_string(),
        }
    }
}

/// A mod jar found in `mods/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DetectedMod {
    /// File name inside `mods/`.
    pub file: String,
    /// Display name (from the jar metadata, else the launcher, else the file).
    pub name: String,
    /// Mod id from the jar metadata.
    pub mod_id: Option<String>,
    /// Mod version from the jar metadata / launcher.
    pub version: Option<String>,
    /// The loader the jar was built for (from its metadata file).
    pub loader: Option<LoaderKind>,
    /// Where it came from (CurseForge/Modrinth when the launcher recorded
    /// it, else a local file).
    pub source: ModSource,
    /// Minecraft version the mod declares it needs (a hint only).
    #[serde(skip)]
    pub mc_hint: Option<String>,
}

impl DetectedMod {
    /// The manifest entry for it.
    pub(super) fn entry(&self, added_at: i64) -> ModEntry {
        ModEntry {
            source: self.source.clone(),
            project_name: self.name.clone(),
            version_number: self.version.clone().unwrap_or_default(),
            file: self.file.clone(),
            dependencies: Vec::new(),
            added_at,
        }
    }
}

/// A resource pack found in `resourcepacks/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DetectedPack {
    pub file: String,
    /// Whether `options.txt` has it switched on (true when unknown).
    pub enabled: bool,
}

/// A world (a folder holding `level.dat`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DetectedWorld {
    /// Folder name (`saves/<folder>` on clients, `<folder>` on servers).
    pub folder: String,
    pub bytes: u64,
}

/// Group of copyable things (one checkbox per group in the UI).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportCategory {
    Mods,
    ResourcePacks,
    ShaderPacks,
    Config,
    Worlds,
    ServerFiles,
    Plugins,
    Screenshots,
}

impl ImportCategory {
    pub const ALL: [ImportCategory; 8] = [
        ImportCategory::Mods,
        ImportCategory::ResourcePacks,
        ImportCategory::ShaderPacks,
        ImportCategory::Config,
        ImportCategory::Worlds,
        ImportCategory::ServerFiles,
        ImportCategory::Plugins,
        ImportCategory::Screenshots,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ImportCategory::Mods => "Mods",
            ImportCategory::ResourcePacks => "Resource packs",
            ImportCategory::ShaderPacks => "Shader packs",
            ImportCategory::Config => "Configs & options",
            ImportCategory::Worlds => "Worlds",
            ImportCategory::ServerFiles => "Server settings",
            ImportCategory::Plugins => "Plugins",
            ImportCategory::Screenshots => "Screenshots",
        }
    }

    /// Parse the snake_case id (LLM tool arguments).
    pub fn from_id(id: &str) -> Option<ImportCategory> {
        let id = id.trim().to_ascii_lowercase().replace([' ', '-'], "_");
        Self::ALL.into_iter().find(|c| {
            serde_json::to_value(c)
                .ok()
                .and_then(|v| v.as_str().map(|s| s == id))
                .unwrap_or(false)
        })
    }
}

/// One file or folder that can be copied into the new installation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImportItem {
    pub category: ImportCategory,
    /// Short display label (`"config/"`, `"options.txt"`, a world name, …).
    pub label: String,
    /// Absolute source path.
    pub source: PathBuf,
    /// Destination relative to the installation directory.
    pub dest: PathBuf,
    pub bytes: u64,
    pub files: u64,
    /// Copied on import (the user can toggle it).
    pub include: bool,
}

/// Everything [`scan_folder`] found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImportScan {
    /// The folder the user picked.
    pub root: PathBuf,
    /// The actual game/server directory (e.g. `<instance>/.minecraft`).
    pub game_dir: PathBuf,
    pub kind: FolderKind,
    pub launcher: LauncherKind,
    /// Suggested installation name (instance name or folder name).
    pub name: String,
    /// Detected Minecraft version (`None` = the user must pick).
    pub mc_version: Option<String>,
    /// How the version was found (`"instance file"`, `"server jar"`, …).
    pub version_source: Option<String>,
    pub loader: LoaderInfo,
    pub mods: Vec<DetectedMod>,
    pub resource_packs: Vec<DetectedPack>,
    pub worlds: Vec<DetectedWorld>,
    /// `server.properties` key/values (servers only).
    pub server_properties: BTreeMap<String, String>,
    pub items: Vec<ImportItem>,
    /// Things deliberately not copied (with the reason).
    pub skipped: Vec<String>,
    /// Things the user should know before importing.
    pub warnings: Vec<String>,
}

impl ImportScan {
    /// Items of one category.
    pub fn items_in(&self, category: ImportCategory) -> impl Iterator<Item = &ImportItem> {
        self.items.iter().filter(move |i| i.category == category)
    }

    /// Categories that have at least one item, in display order.
    pub fn categories(&self) -> Vec<ImportCategory> {
        ImportCategory::ALL
            .into_iter()
            .filter(|c| self.items_in(*c).next().is_some())
            .collect()
    }

    /// Include or exclude every item of a category.
    pub fn set_category(&mut self, category: ImportCategory, include: bool) {
        for item in self.items.iter_mut().filter(|i| i.category == category) {
            item.include = include;
        }
    }

    /// `Some(true)` all included, `Some(false)` none, `None` mixed/empty.
    pub fn category_state(&self, category: ImportCategory) -> Option<bool> {
        let mut items = self.items_in(category).peekable();
        items.peek()?;
        let (mut on, mut off) = (false, false);
        for item in items {
            if item.include {
                on = true;
            } else {
                off = true;
            }
        }
        match (on, off) {
            (true, false) => Some(true),
            (false, true) => Some(false),
            _ => None,
        }
    }

    /// (files, bytes) of the included items.
    pub fn included_totals(&self) -> (u64, u64) {
        self.items
            .iter()
            .filter(|i| i.include)
            .fold((0, 0), |(f, b), i| (f + i.files, b + i.bytes))
    }

    /// (files, bytes) of a category (all items).
    pub fn category_totals(&self, category: ImportCategory) -> (u64, u64) {
        self.items_in(category)
            .fold((0, 0), |(f, b), i| (f + i.files, b + i.bytes))
    }
}

/// A launcher folder found on this computer ([`find_candidates`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FolderCandidate {
    pub path: PathBuf,
    pub launcher: LauncherKind,
    /// `"CurseForge — All the Mods 9"`.
    pub label: String,
}

/// Live progress of [`copy_into`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportProgress {
    pub files_done: u64,
    pub files_total: u64,
    pub current: String,
}

/// What [`copy_into`] copied.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ImportSummary {
    pub files: u64,
    pub bytes: u64,
    pub mods: usize,
    pub resource_packs: usize,
    pub worlds: usize,
}

/// Name and version for the new installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportRequest {
    pub name: String,
    pub mc_version: String,
}

// ---------------------------------------------------------------------------
// Known file names
// ---------------------------------------------------------------------------

/// Config-like entries copied from a game/server folder (same relative path).
const CONFIG_ENTRIES: [&str; 11] = [
    "config",
    "defaultconfigs",
    "kubejs",
    "scripts",
    "global_packs",
    "options.txt",
    "optionsof.txt",
    "optionsshaders.txt",
    "servers.dat",
    "hotbar.nbt",
    "patchouli_books",
];

/// Server settings files (copied into `server/`).
const SERVER_FILES: [&str; 14] = [
    "server.properties",
    "eula.txt",
    "ops.json",
    "whitelist.json",
    "banned-players.json",
    "banned-ips.json",
    "usercache.json",
    "bukkit.yml",
    "spigot.yml",
    "paper.yml",
    "purpur.yml",
    "commands.yml",
    "permissions.yml",
    "help.yml",
];

/// Never copied (MC Manager re-downloads or regenerates them).
const NEVER_COPIED: [(&str, &str); 7] = [
    ("versions", "game versions — MC Manager downloads its own"),
    ("libraries", "libraries — MC Manager downloads its own"),
    ("assets", "game assets — MC Manager downloads its own"),
    ("logs", "old logs"),
    ("crash-reports", "old crash reports"),
    ("natives", "native libraries — re-extracted on launch"),
    ("cache", "cache files"),
];

// ---------------------------------------------------------------------------
// Scan
// ---------------------------------------------------------------------------

/// Instance metadata read from a launcher's own files.
#[derive(Debug, Default)]
struct InstanceMeta {
    launcher: Option<LauncherKind>,
    game_dir: Option<PathBuf>,
    name: Option<String>,
    mc_version: Option<String>,
    loader: Option<LoaderInfo>,
    /// mod file name -> (source, display name, version)
    mod_sources: HashMap<String, (ModSource, Option<String>, Option<String>)>,
}

/// Inspect `path` and report what an import would bring in. Read-only.
pub fn scan_folder(path: &Path) -> Result<ImportScan, ImportError> {
    if !path.is_dir() {
        return Err(ImportError::NotAFolder(path.to_path_buf()));
    }
    let root = path.to_path_buf();
    let mut meta = read_instance_meta(&root);
    let game_dir = meta.game_dir.clone().unwrap_or_else(|| root.clone());
    let launcher = meta.launcher.unwrap_or(LauncherKind::Unknown);
    if launcher == LauncherKind::Unknown && !looks_like_minecraft(&game_dir) {
        return Err(ImportError::NotMinecraft(root));
    }
    let kind = if is_server_dir(&game_dir) {
        FolderKind::Server
    } else {
        FolderKind::Client
    };

    let mut warnings = Vec::new();
    let mut skipped = Vec::new();

    // Version + loader: launcher metadata first, then the folder itself.
    let mut mc_version = meta.mc_version.take();
    let mut version_source = mc_version
        .as_ref()
        .map(|_| "launcher instance file".to_string());
    let mut loader = meta.loader.take();
    let folder_detect = match kind {
        FolderKind::Server => detect_server(&game_dir),
        FolderKind::Client => detect_client(&game_dir),
    };
    if mc_version.is_none() {
        if let Some((v, how)) = folder_detect.mc_version.clone() {
            mc_version = Some(v);
            version_source = Some(how);
        }
    }
    let loader_from_folder = folder_detect.loader.clone();
    match (&loader, loader_from_folder) {
        (None, Some(found)) => loader = Some(found),
        (Some(known), Some(found)) if known.version.is_none() && known.kind == found.kind => {
            loader = Some(found)
        }
        _ => {}
    }

    // Mods.
    let mods = scan_mods(
        &game_dir.join("mods"),
        &meta.mod_sources,
        None,
        &mut skipped,
    );
    if loader.is_none()
        || loader
            .as_ref()
            .is_some_and(|l| l.kind == LoaderKind::Vanilla)
    {
        // A launcher may say nothing; the jars tell which loader they need.
        if let Some(kind) = majority(mods.iter().filter_map(|m| m.loader)) {
            loader = Some(LoaderInfo::new(kind, None));
        }
    }
    if mc_version.is_none() {
        if let Some(v) = majority(mods.iter().filter_map(|m| m.mc_hint.clone())) {
            mc_version = Some(v);
            version_source = Some("guessed from the mods".to_string());
        }
    }
    let loader = loader.unwrap_or_else(LoaderInfo::vanilla);

    // Resource packs.
    let enabled_packs = read_enabled_packs(&game_dir.join("options.txt"));
    let mut items = Vec::new();
    let mut resource_packs = Vec::new();
    for entry in sorted_entries(&game_dir.join("resourcepacks")) {
        let file = file_name(&entry);
        let is_pack = entry.is_dir() || file.to_ascii_lowercase().ends_with(".zip");
        if !is_pack || file.starts_with('.') {
            continue;
        }
        let enabled = enabled_packs
            .as_ref()
            .map(|list| list.iter().any(|p| p == &format!("file/{file}")))
            .unwrap_or(true);
        resource_packs.push(DetectedPack {
            file: file.clone(),
            enabled,
        });
        items.push(item(
            ImportCategory::ResourcePacks,
            &file,
            &entry,
            Path::new("resourcepacks").join(&file),
            true,
        ));
    }

    for m in &mods {
        items.push(item(
            ImportCategory::Mods,
            &m.name,
            &game_dir.join("mods").join(&m.file),
            Path::new("mods").join(&m.file),
            true,
        ));
    }

    // Everything else depends on client vs server.
    let mut worlds = Vec::new();
    let mut server_properties = BTreeMap::new();
    match kind {
        FolderKind::Client => {
            let shaders = game_dir.join("shaderpacks");
            if has_entries(&shaders) {
                items.push(item(
                    ImportCategory::ShaderPacks,
                    "shaderpacks/",
                    &shaders,
                    PathBuf::from("shaderpacks"),
                    true,
                ));
            }
            for name in CONFIG_ENTRIES {
                let src = game_dir.join(name);
                if src.is_file() || has_entries(&src) {
                    let label = if src.is_dir() {
                        format!("{name}/")
                    } else {
                        name.to_string()
                    };
                    items.push(item(
                        ImportCategory::Config,
                        &label,
                        &src,
                        PathBuf::from(name),
                        true,
                    ));
                }
            }
            for world in sorted_entries(&game_dir.join("saves")) {
                if !world.join("level.dat").is_file() {
                    continue;
                }
                let folder = file_name(&world);
                let it = item(
                    ImportCategory::Worlds,
                    &folder,
                    &world,
                    Path::new("saves").join(&folder),
                    true,
                );
                worlds.push(DetectedWorld {
                    folder,
                    bytes: it.bytes,
                });
                items.push(it);
            }
            let shots = game_dir.join("screenshots");
            if has_entries(&shots) {
                items.push(item(
                    ImportCategory::Screenshots,
                    "screenshots/",
                    &shots,
                    PathBuf::from("screenshots"),
                    false,
                ));
            }
        }
        FolderKind::Server => {
            let server = PathBuf::from(SERVER_SUBDIR);
            server_properties = read_properties(&game_dir.join("server.properties"));
            for name in SERVER_FILES {
                let src = game_dir.join(name);
                if src.is_file() {
                    items.push(item(
                        ImportCategory::ServerFiles,
                        name,
                        &src,
                        server.join(name),
                        true,
                    ));
                }
            }
            for name in CONFIG_ENTRIES {
                let src = game_dir.join(name);
                if has_entries(&src) || (src.is_file() && !name.ends_with(".txt")) {
                    let label = if src.is_dir() {
                        format!("{name}/")
                    } else {
                        name.to_string()
                    };
                    items.push(item(
                        ImportCategory::Config,
                        &label,
                        &src,
                        server.join(name),
                        true,
                    ));
                }
            }
            for world in sorted_entries(&game_dir) {
                if !world.is_dir() || !world.join("level.dat").is_file() {
                    continue;
                }
                let folder = file_name(&world);
                let it = item(
                    ImportCategory::Worlds,
                    &folder,
                    &world,
                    server.join(&folder),
                    true,
                );
                worlds.push(DetectedWorld {
                    folder,
                    bytes: it.bytes,
                });
                items.push(it);
            }
            let plugins = game_dir.join("plugins");
            if has_entries(&plugins) {
                items.push(item(
                    ImportCategory::Plugins,
                    "plugins/",
                    &plugins,
                    server.join("plugins"),
                    true,
                ));
            }
            let jars: Vec<String> = sorted_entries(&game_dir)
                .iter()
                .filter(|p| p.is_file() && file_name(p).to_ascii_lowercase().ends_with(".jar"))
                .map(|p| file_name(p))
                .collect();
            if !jars.is_empty() {
                skipped.push(format!(
                    "{} — server jars; MC Manager downloads the server for the version",
                    jars.join(", ")
                ));
            }
        }
    }
    for (dir, why) in NEVER_COPIED {
        if game_dir.join(dir).exists() {
            skipped.push(format!("{dir}/ — {why}"));
        }
    }

    // Warnings.
    if mc_version.is_none() {
        warnings.push(
            "The Minecraft version could not be detected — pick the version this folder was \
             played on."
                .to_string(),
        );
    } else if version_source.as_deref() == Some("guessed from the mods") {
        warnings.push(
            "The Minecraft version was guessed from the mods — check it before importing."
                .to_string(),
        );
    }
    let startable = mc_version
        .as_deref()
        .is_some_and(|version| loader::can_start(loader.kind.id(), version));
    if loader.kind.loads_mods() && !startable {
        warnings.push(format!(
            "MC Manager can't start the {} mod loader for this version: the installation starts as \
             vanilla Minecraft, so the mods are copied but won't load.",
            loader.kind.label()
        ));
        if !worlds.is_empty() {
            warnings.push(
                "Don't open the imported worlds in vanilla Minecraft — it removes modded blocks \
                 and items from them. Your original folder is never changed."
                    .to_string(),
            );
        }
    } else if loader.kind.loads_plugins() {
        warnings.push(format!(
            "MC Manager runs the vanilla server: {} plugins are copied but won't load. Worlds \
             and settings work as usual.",
            loader.kind.label()
        ));
    } else if !mods.is_empty() && !startable {
        warnings.push(
            "This folder has mods but no mod loader was found — they won't load in vanilla \
             Minecraft."
                .to_string(),
        );
    }

    let name = meta
        .name
        .take()
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| default_name(&root, kind));

    Ok(ImportScan {
        root,
        game_dir,
        kind,
        launcher,
        name: sanitize_name(&name),
        mc_version,
        version_source,
        loader,
        mods,
        resource_packs,
        worlds,
        server_properties,
        items,
        skipped,
        warnings,
    })
}

/// A name usable as an installation (directory) name.
fn sanitize_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0' => '-',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let cleaned = cleaned.trim().trim_matches('.').trim().to_string();
    let cleaned: String = cleaned.chars().take(80).collect();
    if cleaned.is_empty() || installation::validate_name(&cleaned).is_err() {
        "Imported Minecraft".to_string()
    } else {
        cleaned
    }
}

fn default_name(root: &Path, kind: FolderKind) -> String {
    let folder = file_name(root);
    let lower = folder.to_ascii_lowercase();
    if lower == ".minecraft" || lower == "minecraft" || folder.is_empty() {
        return match kind {
            FolderKind::Client => "Imported Minecraft".to_string(),
            FolderKind::Server => "Imported Server".to_string(),
        };
    }
    folder
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Sorted children of a directory (empty when it does not exist).
fn sorted_entries(dir: &Path) -> Vec<PathBuf> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.path()).collect())
        .unwrap_or_default();
    entries.sort_by_key(|p| file_name(p).to_lowercase());
    entries
}

fn has_entries(dir: &Path) -> bool {
    fs::read_dir(dir)
        .map(|mut rd| rd.next().is_some())
        .unwrap_or(false)
}

/// (bytes, files) of a file or directory tree.
pub(super) fn tree_size(path: &Path) -> (u64, u64) {
    if path.is_file() {
        return (path.metadata().map(|m| m.len()).unwrap_or(0), 1);
    }
    walkdir::WalkDir::new(path)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .fold((0, 0), |(b, f), e| {
            (b + e.metadata().map(|m| m.len()).unwrap_or(0), f + 1)
        })
}

fn item(
    category: ImportCategory,
    label: &str,
    source: &Path,
    dest: PathBuf,
    include: bool,
) -> ImportItem {
    let (bytes, files) = tree_size(source);
    ImportItem {
        category,
        label: label.to_string(),
        source: source.to_path_buf(),
        dest,
        bytes,
        files,
        include,
    }
}

/// The most common value (ties: first seen).
fn majority<T: Eq + std::hash::Hash + Clone>(values: impl Iterator<Item = T>) -> Option<T> {
    let mut counts: Vec<(T, usize)> = Vec::new();
    for v in values {
        match counts.iter_mut().find(|(k, _)| *k == v) {
            Some((_, n)) => *n += 1,
            None => counts.push((v, 1)),
        }
    }
    let mut best: Option<(T, usize)> = None;
    for (k, n) in counts {
        if best.as_ref().is_none_or(|(_, b)| n > *b) {
            best = Some((k, n));
        }
    }
    best.map(|(k, _)| k)
}

fn looks_like_minecraft(dir: &Path) -> bool {
    [
        "options.txt",
        "saves",
        "mods",
        "resourcepacks",
        "server.properties",
        "eula.txt",
        "launcher_profiles.json",
        "versions",
        "config",
        "shaderpacks",
    ]
    .iter()
    .any(|name| dir.join(name).exists())
}

fn is_server_dir(dir: &Path) -> bool {
    if dir.join("server.properties").is_file() || dir.join("eula.txt").is_file() {
        return true;
    }
    // A server that has never been started: just a server jar (+ scripts).
    let client_signs = ["options.txt", "saves", "launcher_profiles.json"]
        .iter()
        .any(|n| dir.join(n).exists());
    !client_signs
        && sorted_entries(dir).iter().any(|p| {
            let name = file_name(p).to_ascii_lowercase();
            p.is_file()
                && name.ends_with(".jar")
                && (name.contains("server")
                    || name.starts_with("paper")
                    || name.starts_with("purpur"))
        })
}

fn read_json(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
}

fn json_str(value: &Value, pointer: &str) -> Option<String> {
    value
        .pointer(pointer)
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

// -- launcher metadata -------------------------------------------------------

fn read_instance_meta(root: &Path) -> InstanceMeta {
    // Prism / MultiMC: <instance>/{instance.cfg, mmc-pack.json, .minecraft/}.
    // The user may also pick the .minecraft inside.
    let mmc_root = if root.join("mmc-pack.json").is_file() || root.join("instance.cfg").is_file() {
        Some(root.to_path_buf())
    } else {
        root.parent()
            .filter(|p| p.join("mmc-pack.json").is_file() || p.join("instance.cfg").is_file())
            .map(Path::to_path_buf)
    };
    if let Some(inst) = mmc_root {
        return read_multimc(&inst, root);
    }
    if let Some(json) = read_json(&root.join("minecraftinstance.json")) {
        return read_curseforge(root, &json);
    }
    if let Some(json) = read_json(&root.join("profile.json")) {
        if json.get("metadata").is_some() {
            return read_modrinth(root, &json);
        }
    }
    if let Some(json) = read_json(&root.join("instance.json")) {
        if json.get("game_configuration").is_some() {
            return read_gdlauncher_carbon(root, &json);
        }
        if json.get("launcher").is_some() || json.get("id").is_some() {
            return read_atlauncher(root, &json);
        }
    }
    // GDLauncher carbon: the user picked `<instance>/instance`.
    if let Some(parent) = root.parent() {
        if let Some(json) = read_json(&parent.join("instance.json")) {
            if json.get("game_configuration").is_some() {
                let mut meta = read_gdlauncher_carbon(parent, &json);
                meta.game_dir = Some(root.to_path_buf());
                return meta;
            }
        }
    }
    if let Some(json) = read_json(&root.join("config.json")) {
        if json
            .get("loader")
            .and_then(|l| l.get("mcVersion"))
            .is_some()
        {
            return read_gdlauncher_legacy(root, &json);
        }
    }
    if let Some(json) = read_json(&root.join("launcher_profiles.json")) {
        return read_official(root, &json);
    }
    if root.join(installation::MANIFEST_FILE).is_file() {
        if let Some(json) = read_json(&root.join(installation::MANIFEST_FILE)) {
            let mut meta = InstanceMeta {
                launcher: Some(LauncherKind::McManager),
                name: json_str(&json, "/name"),
                mc_version: json_str(&json, "/mcVersion"),
                ..Default::default()
            };
            if let Some(kind) =
                json_str(&json, "/loader/kind").and_then(|k| LoaderKind::from_name(&k))
            {
                meta.loader = Some(LoaderInfo::new(kind, json_str(&json, "/loader/version")));
            }
            return meta;
        }
    }
    InstanceMeta::default()
}

fn read_multimc(inst: &Path, picked: &Path) -> InstanceMeta {
    let game_dir = if picked != inst {
        picked.to_path_buf()
    } else if inst.join(".minecraft").is_dir() {
        inst.join(".minecraft")
    } else if inst.join("minecraft").is_dir() {
        inst.join("minecraft")
    } else {
        inst.to_path_buf()
    };
    let mut meta = InstanceMeta {
        launcher: Some(LauncherKind::MultiMc),
        game_dir: Some(game_dir.clone()),
        ..Default::default()
    };
    if let Ok(cfg) = fs::read_to_string(inst.join("instance.cfg")) {
        for line in cfg.lines() {
            if let Some(name) = line.strip_prefix("name=") {
                meta.name = Some(name.trim().to_string());
            }
        }
    }
    if meta.name.is_none() {
        meta.name = Some(file_name(inst));
    }
    if let Some(pack) = read_json(&inst.join("mmc-pack.json")) {
        for comp in pack["components"].as_array().into_iter().flatten() {
            let uid = comp["uid"].as_str().unwrap_or_default();
            let version = json_str(comp, "/version").or_else(|| json_str(comp, "/cachedVersion"));
            let kind = match uid {
                "net.minecraft" => {
                    meta.mc_version = version;
                    continue;
                }
                "net.minecraftforge" => LoaderKind::Forge,
                "net.neoforged" => LoaderKind::NeoForge,
                "net.fabricmc.fabric-loader" => LoaderKind::Fabric,
                "org.quiltmc.quilt-loader" => LoaderKind::Quilt,
                _ => continue,
            };
            meta.loader = Some(LoaderInfo::new(kind, version));
        }
    }
    meta.mod_sources = read_packwiz_index(&game_dir.join("mods").join(".index"));
    meta
}

/// Prism keeps packwiz-style `mods/.index/*.pw.toml` files for mods it
/// downloaded from Modrinth / CurseForge.
fn read_packwiz_index(dir: &Path) -> HashMap<String, (ModSource, Option<String>, Option<String>)> {
    let mut map = HashMap::new();
    for path in sorted_entries(dir) {
        if !file_name(&path).ends_with(".pw.toml") {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(value) = text.parse::<toml::Value>() else {
            continue;
        };
        let Some(file) = value.get("filename").and_then(|v| v.as_str()) else {
            continue;
        };
        let name = value.get("name").and_then(|v| v.as_str()).map(String::from);
        let update = value.get("update");
        let modrinth = update
            .and_then(|u| u.get("modrinth"))
            .and_then(|m| m.get("mod-id"))
            .and_then(|v| v.as_str());
        let curseforge = update
            .and_then(|u| u.get("curseforge"))
            .and_then(|c| c.get("project-id"))
            .and_then(|v| v.as_integer());
        let source = if let Some(id) = modrinth {
            ModSource::Modrinth {
                slug: id.to_string(),
            }
        } else if let Some(id) = curseforge {
            ModSource::CurseForge { id: id as u64 }
        } else {
            continue;
        };
        map.insert(file.to_string(), (source, name, None));
    }
    map
}

fn read_curseforge(root: &Path, json: &Value) -> InstanceMeta {
    let mut meta = InstanceMeta {
        launcher: Some(LauncherKind::CurseForge),
        name: json_str(json, "/name"),
        mc_version: json_str(json, "/gameVersion"),
        ..Default::default()
    };
    // "forge-47.2.0", "neoforge-21.1.77", "fabric-0.15.7-1.20.1".
    if let Some(loader) = json_str(json, "/baseModLoader/name") {
        if let Some((kind, rest)) = loader.split_once('-') {
            if let Some(kind) = LoaderKind::from_name(kind) {
                let mut version = rest.to_string();
                if let Some(mc) = &meta.mc_version {
                    if let Some(stripped) = version.strip_suffix(&format!("-{mc}")) {
                        version = stripped.to_string();
                    }
                }
                meta.loader = Some(LoaderInfo::new(kind, Some(version)));
            }
        }
    }
    for addon in json["installedAddons"].as_array().into_iter().flatten() {
        let Some(id) = addon["addonID"].as_u64() else {
            continue;
        };
        let Some(file) = json_str(addon, "/installedFile/fileName") else {
            continue;
        };
        let name = json_str(addon, "/name");
        let version = json_str(addon, "/installedFile/displayName");
        meta.mod_sources
            .insert(file, (ModSource::CurseForge { id }, name, version));
    }
    meta.game_dir = Some(root.to_path_buf());
    meta
}

fn read_modrinth(root: &Path, json: &Value) -> InstanceMeta {
    let mut meta = InstanceMeta {
        launcher: Some(LauncherKind::ModrinthApp),
        game_dir: Some(root.to_path_buf()),
        name: json_str(json, "/metadata/name"),
        mc_version: json_str(json, "/metadata/game_version"),
        ..Default::default()
    };
    if let Some(kind) = json_str(json, "/metadata/loader").and_then(|l| LoaderKind::from_name(&l)) {
        meta.loader = Some(LoaderInfo::new(
            kind,
            json_str(json, "/metadata/loader_version/id"),
        ));
    }
    if let Some(projects) = json["projects"].as_object() {
        for (path, project) in projects {
            let file = path.rsplit(['/', '\\']).next().unwrap_or(path).to_string();
            let slug = json_str(project, "/metadata/project/slug")
                .or_else(|| json_str(project, "/metadata/project/id"));
            if let Some(slug) = slug {
                meta.mod_sources.insert(
                    file,
                    (
                        ModSource::Modrinth { slug },
                        json_str(project, "/metadata/project/title"),
                        json_str(project, "/metadata/version/version_number"),
                    ),
                );
            }
        }
    }
    meta
}

fn read_gdlauncher_carbon(root: &Path, json: &Value) -> InstanceMeta {
    let game_dir = if root.join("instance").is_dir() {
        root.join("instance")
    } else {
        root.to_path_buf()
    };
    let mut meta = InstanceMeta {
        launcher: Some(LauncherKind::GdLauncher),
        game_dir: Some(game_dir),
        name: json_str(json, "/name"),
        mc_version: json_str(json, "/game_configuration/version/release"),
        ..Default::default()
    };
    if let Some(ml) = json
        .pointer("/game_configuration/version/modloaders")
        .and_then(|m| m.as_array())
        .and_then(|a| a.first())
    {
        let kind = json_str(ml, "/type_").or_else(|| json_str(ml, "/type"));
        if let Some(kind) = kind.and_then(|k| LoaderKind::from_name(&k)) {
            meta.loader = Some(LoaderInfo::new(kind, json_str(ml, "/version")));
        }
    }
    meta
}

fn read_gdlauncher_legacy(root: &Path, json: &Value) -> InstanceMeta {
    let mut meta = InstanceMeta {
        launcher: Some(LauncherKind::GdLauncher),
        game_dir: Some(root.to_path_buf()),
        mc_version: json_str(json, "/loader/mcVersion"),
        ..Default::default()
    };
    if let Some(kind) = json_str(json, "/loader/loaderType").and_then(|k| LoaderKind::from_name(&k))
    {
        let version = json_str(json, "/loader/loaderVersion").map(|v| {
            // Forge versions are stored as "1.20.1-47.2.0".
            match &meta.mc_version {
                Some(mc) => v.strip_prefix(&format!("{mc}-")).unwrap_or(&v).to_string(),
                None => v,
            }
        });
        meta.loader = Some(LoaderInfo::new(kind, version));
    }
    meta
}

fn read_atlauncher(root: &Path, json: &Value) -> InstanceMeta {
    let mut meta = InstanceMeta {
        launcher: Some(LauncherKind::AtLauncher),
        game_dir: Some(root.to_path_buf()),
        name: json_str(json, "/launcher/name"),
        mc_version: json_str(json, "/id").filter(|v| looks_like_mc_version(v)),
        ..Default::default()
    };
    if let Some(kind) =
        json_str(json, "/launcher/loaderVersion/type").and_then(|k| LoaderKind::from_name(&k))
    {
        meta.loader = Some(LoaderInfo::new(
            kind,
            json_str(json, "/launcher/loaderVersion/version"),
        ));
    }
    meta
}

fn read_official(root: &Path, json: &Value) -> InstanceMeta {
    let mut meta = InstanceMeta {
        launcher: Some(LauncherKind::Official),
        game_dir: Some(root.to_path_buf()),
        ..Default::default()
    };
    // The most recently used profile that names a concrete version.
    let mut best: Option<(String, String)> = None; // (lastUsed, lastVersionId)
    if let Some(profiles) = json["profiles"].as_object() {
        for profile in profiles.values() {
            let Some(id) = json_str(profile, "/lastVersionId") else {
                continue;
            };
            if id.starts_with("latest-") {
                continue;
            }
            let used = json_str(profile, "/lastUsed").unwrap_or_default();
            if best.as_ref().is_none_or(|(b, _)| used > *b) {
                best = Some((used, id));
            }
        }
    }
    if let Some((_, id)) = best {
        let (mc, loader) = resolve_version_id(root, &id);
        meta.mc_version = mc;
        meta.loader = loader;
    }
    meta
}

/// Resolve a launcher version id (`"1.20.1-forge-47.2.0"`) using the
/// version JSON in `versions/` when present (`inheritsFrom` names the
/// Minecraft version), else the id's shape.
fn resolve_version_id(game_dir: &Path, id: &str) -> (Option<String>, Option<LoaderInfo>) {
    let (mut mc, loader) = parse_version_id(id);
    if let Some(json) = read_json(
        &game_dir
            .join("versions")
            .join(id)
            .join(format!("{id}.json")),
    ) {
        if let Some(parent) = json_str(&json, "/inheritsFrom") {
            mc = Some(parent);
        }
    }
    (mc, loader)
}

fn looks_like_mc_version(v: &str) -> bool {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(\d+\.\d+(\.\d+)?(-(pre|rc)\d+)?|\d\dw\d\d[a-z])$").unwrap())
        .is_match(v.trim())
}

/// The Minecraft version a NeoForge version targets: `21.1.77` → `1.21.1`,
/// `21.0.5` → `1.21`, and the year-based scheme `26.1.0.5` → `26.1`.
pub fn neoforge_mc_version(neoforge: &str) -> Option<String> {
    let nums: Vec<u32> = neoforge
        .split(['.', '-', '+'])
        .map_while(|p| p.parse().ok())
        .collect();
    if nums.len() < 2 {
        return None;
    }
    if nums[0] >= 25 {
        if nums.len() >= 4 && nums[2] != 0 {
            return Some(format!("{}.{}.{}", nums[0], nums[1], nums[2]));
        }
        return Some(format!("{}.{}", nums[0], nums[1]));
    }
    if nums[1] == 0 {
        Some(format!("1.{}", nums[0]))
    } else {
        Some(format!("1.{}.{}", nums[0], nums[1]))
    }
}

/// Parse a launcher version id into (Minecraft version, loader).
///
/// Handles `1.21.1`, `fabric-loader-0.16.5-1.21.1`,
/// `quilt-loader-0.26.0-1.21.1`, `1.20.1-forge-47.2.0`,
/// `1.12.2-forge1.12.2-14.23.5.2860`, `1.7.10-Forge10.13.4.1614-1.7.10`,
/// `neoforge-21.1.77`, `forge-1.20.1-47.2.0`.
pub fn parse_version_id(id: &str) -> (Option<String>, Option<LoaderInfo>) {
    let id = id.trim();
    let lower = id.to_ascii_lowercase();
    for (prefix, kind) in [
        ("fabric-loader-", LoaderKind::Fabric),
        ("quilt-loader-", LoaderKind::Quilt),
    ] {
        if lower.starts_with(prefix) {
            let rest = &id[prefix.len()..];
            return match rest.split_once('-') {
                Some((loader, mc)) => (
                    Some(mc.to_string()),
                    Some(LoaderInfo::new(kind, Some(loader.to_string()))),
                ),
                None => (None, Some(LoaderInfo::new(kind, Some(rest.to_string())))),
            };
        }
    }
    if let Some(rest) = lower.strip_prefix("neoforge-") {
        let version = id[id.len() - rest.len()..].to_string();
        return (
            neoforge_mc_version(&version),
            Some(LoaderInfo::new(LoaderKind::NeoForge, Some(version))),
        );
    }
    if let Some(rest) = lower.strip_prefix("forge-") {
        // forge-1.20.1-47.2.0
        let rest = &id[id.len() - rest.len()..];
        if let Some((mc, ver)) = rest.split_once('-') {
            if looks_like_mc_version(mc) {
                return (
                    Some(mc.to_string()),
                    Some(LoaderInfo::new(LoaderKind::Forge, Some(ver.to_string()))),
                );
            }
        }
    }
    // <mc>-forge<...> / <mc>-neoforge-<...>
    if let Some(pos) = lower.find("-neoforge") {
        let mc = &id[..pos];
        let ver = id[pos + "-neoforge".len()..].trim_start_matches('-');
        return (
            Some(mc.to_string()),
            Some(LoaderInfo::new(LoaderKind::NeoForge, Some(ver.to_string()))),
        );
    }
    if let Some(pos) = lower.find("-forge") {
        let mc = id[..pos].to_string();
        let mut ver = id[pos + "-forge".len()..]
            .trim_start_matches('-')
            .to_string();
        // 1.12.2-forge1.12.2-14.23.5.2860 → 14.23.5.2860
        if let Some(stripped) = ver.strip_prefix(&format!("{mc}-")) {
            ver = stripped.to_string();
        }
        // 1.7.10-Forge10.13.4.1614-1.7.10 → 10.13.4.1614
        if let Some(stripped) = ver.strip_suffix(&format!("-{mc}")) {
            ver = stripped.to_string();
        }
        return (
            Some(mc),
            Some(LoaderInfo::new(LoaderKind::Forge, Some(ver))),
        );
    }
    if looks_like_mc_version(id) {
        return (Some(id.to_string()), Some(LoaderInfo::vanilla()));
    }
    (None, None)
}

// -- folder-level detection ---------------------------------------------------

#[derive(Debug, Default)]
struct FolderDetect {
    /// (version, how it was found)
    mc_version: Option<(String, String)>,
    loader: Option<LoaderInfo>,
}

/// Subdirectory names of `dir` (sorted).
fn subdir_names(dir: &Path) -> Vec<String> {
    sorted_entries(dir)
        .into_iter()
        .filter(|p| p.is_dir())
        .map(|p| file_name(&p))
        .collect()
}

/// The highest version-like directory name (numeric compare).
fn newest(names: Vec<String>) -> Option<String> {
    names.into_iter().max_by_key(|n| {
        n.split(['.', '-', '+'])
            .map(|p| p.parse::<u64>().unwrap_or(0))
            .collect::<Vec<_>>()
    })
}

fn detect_server(dir: &Path) -> FolderDetect {
    let mut found = FolderDetect::default();
    let libs = dir.join("libraries");
    let set_version = |found: &mut FolderDetect, v: String, how: &str| {
        if found.mc_version.is_none() && !v.is_empty() {
            found.mc_version = Some((v, how.to_string()));
        }
    };

    // Loader libraries (written by the Forge/NeoForge/Fabric installers).
    if let Some(dirname) = newest(subdir_names(&libs.join("net/neoforged/neoforge"))) {
        if let Some(mc) = neoforge_mc_version(&dirname) {
            set_version(&mut found, mc, "NeoForge libraries");
        }
        found.loader = Some(LoaderInfo::new(LoaderKind::NeoForge, Some(dirname)));
    } else if let Some(dirname) = newest(subdir_names(&libs.join("net/neoforged/forge"))) {
        // NeoForge for 1.20.1 kept the Forge layout: <mc>-<version>.
        if let Some((mc, ver)) = dirname.split_once('-') {
            set_version(&mut found, mc.to_string(), "NeoForge libraries");
            found.loader = Some(LoaderInfo::new(LoaderKind::NeoForge, Some(ver.to_string())));
        }
    } else if let Some(dirname) = newest(subdir_names(&libs.join("net/minecraftforge/forge"))) {
        if let Some((mc, ver)) = dirname.split_once('-') {
            set_version(&mut found, mc.to_string(), "Forge libraries");
            found.loader = Some(LoaderInfo::new(LoaderKind::Forge, Some(ver.to_string())));
        }
    } else if let Some(ver) = newest(subdir_names(&libs.join("org/quiltmc/quilt-loader"))) {
        found.loader = Some(LoaderInfo::new(LoaderKind::Quilt, Some(ver)));
    } else if let Some(ver) = newest(subdir_names(&libs.join("net/fabricmc/fabric-loader"))) {
        found.loader = Some(LoaderInfo::new(LoaderKind::Fabric, Some(ver)));
    } else if dir.join(".fabric").is_dir()
        || dir.join("fabric-server-launcher.properties").is_file()
    {
        found.loader = Some(LoaderInfo::new(LoaderKind::Fabric, None));
    }
    if let Some(mc) = newest(subdir_names(&libs.join("net/fabricmc/intermediary"))) {
        set_version(&mut found, mc, "Fabric libraries");
    }

    // Paper / Purpur record their version.
    if let Some(json) = read_json(&dir.join("version_history.json")) {
        if let Some(current) = json_str(&json, "/currentVersion") {
            // "git-Paper-196 (MC: 1.20.1)"
            if let Some(mc) = current
                .split("(MC: ")
                .nth(1)
                .and_then(|s| s.split(')').next())
            {
                set_version(&mut found, mc.trim().to_string(), "version_history.json");
            }
            if found.loader.is_none() {
                let kind = LoaderKind::from_name(&current).filter(|k| k.loads_plugins());
                found.loader = kind.map(|k| LoaderInfo::new(k, None));
            }
        }
    }

    // Server jars: names, then the version.json inside.
    let jar_re = Regex::new(
        r"(?i)^(?:(forge)-([\d.]+)-([\w.]+?)(?:-(?:universal|server|shim))?|(neoforge)-([\w.\-]+?)(?:-(?:universal|server|shim))?|fabric-server-mc\.([\w.\-]+?)-loader\.([\w.]+?)-launcher\.[\w.]+|(paper|purpur)-([\d.]+)-\d+|(spigot|craftbukkit)-([\d.]+)(?:-.+)?|minecraft_server\.([\w.\-]+))\.jar$",
    )
    .expect("valid regex");
    let jars: Vec<PathBuf> = sorted_entries(dir)
        .into_iter()
        .filter(|p| p.is_file() && file_name(p).to_ascii_lowercase().ends_with(".jar"))
        .collect();
    for jar in &jars {
        let name = file_name(jar);
        let Some(c) = jar_re.captures(&name) else {
            continue;
        };
        let cap = |i: usize| c.get(i).map(|m| m.as_str().to_string());
        if cap(1).is_some() {
            set_version(&mut found, cap(2).unwrap_or_default(), "server jar name");
            if found.loader.is_none() {
                found.loader = Some(LoaderInfo::new(LoaderKind::Forge, cap(3)));
            }
        } else if let Some(ver) = cap(5) {
            if let Some(mc) = neoforge_mc_version(&ver) {
                set_version(&mut found, mc, "server jar name");
            }
            if found.loader.is_none() {
                found.loader = Some(LoaderInfo::new(LoaderKind::NeoForge, Some(ver)));
            }
        } else if let Some(mc) = cap(6) {
            set_version(&mut found, mc, "server jar name");
            if found.loader.is_none() {
                found.loader = Some(LoaderInfo::new(LoaderKind::Fabric, cap(7)));
            }
        } else if let Some(kind) = cap(8) {
            set_version(&mut found, cap(9).unwrap_or_default(), "server jar name");
            if found.loader.is_none() {
                found.loader = LoaderKind::from_name(&kind).map(|k| LoaderInfo::new(k, None));
            }
        } else if cap(10).is_some() {
            set_version(&mut found, cap(11).unwrap_or_default(), "server jar name");
            if found.loader.is_none() {
                found.loader = Some(LoaderInfo::new(LoaderKind::Spigot, None));
            }
        } else if let Some(mc) = cap(12) {
            set_version(&mut found, mc, "server jar name");
        }
    }
    if found.mc_version.is_none() {
        for jar in &jars {
            if jar.metadata().map(|m| m.len()).unwrap_or(0) > 300 * 1024 * 1024 {
                continue;
            }
            if let Some(json) =
                zip_text(jar, "version.json").and_then(|t| serde_json::from_str::<Value>(&t).ok())
            {
                if let Some(id) = json_str(&json, "/id") {
                    // "1.21.1" or "1.21.1 / abcdef" on some versions.
                    let id = id.split([' ', '/']).next().unwrap_or(&id).to_string();
                    set_version(&mut found, id, "server jar");
                    break;
                }
            }
        }
    }
    // The 1.18+ bundler extracts versions/<id>/server-<id>.jar.
    if found.mc_version.is_none() {
        if let Some(v) = newest(
            subdir_names(&dir.join("versions"))
                .into_iter()
                .filter(|v| looks_like_mc_version(v))
                .collect(),
        ) {
            set_version(&mut found, v, "versions/ folder");
        }
    }
    if found.loader.is_none() {
        let platform = if dir.join("purpur.yml").is_file() {
            Some(LoaderKind::Purpur)
        } else if dir.join("paper.yml").is_file()
            || dir.join("config").join("paper-global.yml").is_file()
        {
            Some(LoaderKind::Paper)
        } else if dir.join("spigot.yml").is_file() || dir.join("bukkit.yml").is_file() {
            Some(LoaderKind::Spigot)
        } else {
            None
        };
        found.loader = platform.map(|k| LoaderInfo::new(k, None));
    }
    if found.mc_version.is_none() {
        if let Some(v) = log_version(dir) {
            set_version(&mut found, v, "server log");
        }
    }
    found
}

fn detect_client(dir: &Path) -> FolderDetect {
    let mut found = FolderDetect::default();
    // A versions/ folder with exactly one entry (e.g. a copied instance).
    let versions = subdir_names(&dir.join("versions"));
    let loader_versions: Vec<&String> = versions
        .iter()
        .filter(|v| {
            parse_version_id(v)
                .1
                .is_some_and(|l| l.kind != LoaderKind::Vanilla)
        })
        .collect();
    let pick = if loader_versions.len() == 1 {
        Some(loader_versions[0].clone())
    } else if versions.len() == 1 {
        Some(versions[0].clone())
    } else {
        None
    };
    if let Some(id) = pick {
        let (mc, loader) = resolve_version_id(dir, &id);
        if let Some(mc) = mc {
            found.mc_version = Some((mc, "versions/ folder".to_string()));
        }
        found.loader = loader;
    }
    if found.mc_version.is_none() {
        if let Some(text) = read_log(dir) {
            static FABRIC: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
            let fabric = FABRIC.get_or_init(|| {
                Regex::new(r"Loading Minecraft (\S+) with (Fabric|Quilt) Loader (\S+)").unwrap()
            });
            static FML: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
            let fml = FML.get_or_init(|| Regex::new(r"--fml\.mcVersion,? (\S+?),?\s").unwrap());
            static FORGE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
            let forge_ver = FORGE.get_or_init(|| {
                Regex::new(r"--fml\.(forgeVersion|neoForgeVersion),? (\S+?),?\s").unwrap()
            });
            static VERSION: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
            let version_arg =
                VERSION.get_or_init(|| Regex::new(r"--version,? (\S+?),?\s").unwrap());
            if let Some(c) = fabric.captures(&text) {
                found.mc_version = Some((c[1].to_string(), "game log".to_string()));
                found.loader = LoaderKind::from_name(&c[2])
                    .map(|k| LoaderInfo::new(k, Some(c[3].to_string())));
            } else if let Some(c) = fml.captures(&text) {
                found.mc_version = Some((c[1].to_string(), "game log".to_string()));
                if let Some(f) = forge_ver.captures(&text) {
                    let kind = if &f[1] == "neoForgeVersion" {
                        LoaderKind::NeoForge
                    } else {
                        LoaderKind::Forge
                    };
                    found.loader = Some(LoaderInfo::new(kind, Some(f[2].to_string())));
                }
            } else if let Some(c) = version_arg.captures(&text) {
                let (mc, loader) = parse_version_id(&c[1]);
                if let Some(mc) = mc {
                    found.mc_version = Some((mc, "game log".to_string()));
                    found.loader = loader;
                }
            }
        }
    }
    found
}

fn read_log(dir: &Path) -> Option<String> {
    let mut file = fs::File::open(dir.join("logs").join("latest.log")).ok()?;
    let mut buf = Vec::new();
    file.by_ref().take(256 * 1024).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn log_version(dir: &Path) -> Option<String> {
    let text = read_log(dir)?;
    let re = Regex::new(r"Starting minecraft server version (\S+)").ok()?;
    re.captures(&text).map(|c| c[1].to_string())
}

// -- mods ----------------------------------------------------------------------

/// The mods in `mods_dir`; jars for several loaders are read as `prefer`.
pub(super) fn scan_mods(
    mods_dir: &Path,
    sources: &HashMap<String, (ModSource, Option<String>, Option<String>)>,
    prefer: Option<LoaderKind>,
    skipped: &mut Vec<String>,
) -> Vec<DetectedMod> {
    let mut mods = Vec::new();
    let mut disabled = 0;
    for path in sorted_entries(mods_dir) {
        let file = file_name(&path);
        let lower = file.to_ascii_lowercase();
        if !path.is_file() {
            continue;
        }
        if lower.ends_with(".disabled") {
            disabled += 1;
            continue;
        }
        if !(lower.ends_with(".jar") || lower.ends_with(".zip")) {
            continue;
        }
        let meta = read_mod_metadata(&path, prefer);
        let known = sources.get(&file);
        let name = meta
            .name
            .clone()
            .or_else(|| known.and_then(|(_, n, _)| n.clone()))
            .unwrap_or_else(|| file.trim_end_matches(".jar").to_string());
        let version = meta
            .version
            .clone()
            .or_else(|| known.and_then(|(_, _, v)| v.clone()));
        let source = known
            .map(|(s, _, _)| s.clone())
            .unwrap_or_else(|| ModSource::Local {
                original_path: path.display().to_string(),
            });
        mods.push(DetectedMod {
            file,
            name,
            mod_id: meta.id,
            version,
            loader: meta.loader,
            source,
            mc_hint: meta.mc_hint,
        });
    }
    if disabled > 0 {
        skipped.push(format!(
            "{disabled} disabled mod file(s) (*.disabled) in mods/"
        ));
    }
    mods
}

#[derive(Debug, Default)]
struct ModMetadata {
    id: Option<String>,
    name: Option<String>,
    version: Option<String>,
    loader: Option<LoaderKind>,
    mc_hint: Option<String>,
}

/// Read a text entry from a zip (capped at 1 MiB).
fn zip_text(path: &Path, entry: &str) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    let mut archive = zip::ZipArchive::new(file).ok()?;
    let entry = archive.by_name(entry).ok()?;
    let mut buf = Vec::new();
    entry.take(1024 * 1024).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// First Minecraft version mentioned in a dependency range
/// (`"~1.20.1"`, `">=1.20.1"`, `"[1.20.1,1.21)"`).
fn version_in_range(range: &str) -> Option<String> {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\d+\.\d+(?:\.\d+)?").unwrap())
        .find(range)
        .map(|m| m.as_str().to_string())
}

fn clean(value: Option<&str>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty() && !v.contains("${"))
}

/// Reads a small text file out of a jar.
type ReadEntry<'a> = dyn FnMut(&str) -> Option<String> + 'a;

/// What a mod jar says about itself. A jar for several loaders has a
/// description for each; the one for `prefer` is read first.
fn read_mod_metadata(path: &Path, prefer: Option<LoaderKind>) -> ModMetadata {
    let Ok(file) = fs::File::open(path) else {
        return ModMetadata::default();
    };
    let Ok(mut archive) = zip::ZipArchive::new(file) else {
        return ModMetadata::default();
    };
    let mut read = |name: &str| -> Option<String> {
        let entry = archive.by_name(name).ok()?;
        let mut buf = Vec::new();
        entry.take(1024 * 1024).read_to_end(&mut buf).ok()?;
        Some(String::from_utf8_lossy(&buf).into_owned())
    };
    type Reader = fn(&mut ReadEntry) -> Option<ModMetadata>;
    let mut readers: [Reader; 4] = [
        fabric_metadata,
        quilt_metadata,
        forge_metadata,
        old_forge_metadata,
    ];
    if matches!(prefer, Some(LoaderKind::Forge | LoaderKind::NeoForge)) {
        readers.rotate_left(2);
    }
    let found = readers.iter().find_map(|reader| reader(&mut read));
    found.unwrap_or_default()
}

fn fabric_metadata(read: &mut ReadEntry) -> Option<ModMetadata> {
    // Some mods put raw newlines in strings; strip control chars.
    let text: String = read("fabric.mod.json")?
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let json = serde_json::from_str::<Value>(&text).ok()?;
    let depends = &json["depends"]["minecraft"];
    let range = depends.as_str().map(String::from).or_else(|| {
        depends
            .as_array()
            .and_then(|a| a.first())
            .and_then(|v| v.as_str())
            .map(String::from)
    });
    Some(ModMetadata {
        id: clean(json["id"].as_str()),
        name: clean(json["name"].as_str()),
        version: clean(json["version"].as_str()),
        loader: Some(LoaderKind::Fabric),
        mc_hint: range.as_deref().and_then(version_in_range),
    })
}

fn quilt_metadata(read: &mut ReadEntry) -> Option<ModMetadata> {
    let json = serde_json::from_str::<Value>(&read("quilt.mod.json")?).ok()?;
    let text = |pointer: &str| clean(json.pointer(pointer).and_then(|v| v.as_str()));
    Some(ModMetadata {
        id: text("/quilt_loader/id"),
        name: text("/quilt_loader/metadata/name"),
        version: text("/quilt_loader/version"),
        loader: Some(LoaderKind::Quilt),
        mc_hint: None,
    })
}

/// NeoForge, and Forge since Minecraft 1.13.
fn forge_metadata(read: &mut ReadEntry) -> Option<ModMetadata> {
    let manifest_version = |read: &mut ReadEntry| {
        read("META-INF/MANIFEST.MF").and_then(|mf| {
            mf.lines()
                .find_map(|l| l.strip_prefix("Implementation-Version:"))
                .map(|v| v.trim().to_string())
        })
    };
    for (entry, loader) in [
        ("META-INF/neoforge.mods.toml", LoaderKind::NeoForge),
        ("META-INF/mods.toml", LoaderKind::Forge),
    ] {
        let Some(text) = read(entry) else {
            continue;
        };
        let mut meta = ModMetadata {
            loader: Some(loader),
            ..Default::default()
        };
        if let Ok(value) = text.parse::<toml::Value>() {
            if let Some(first) = value
                .get("mods")
                .and_then(|m| m.as_array())
                .and_then(|a| a.first())
            {
                meta.id = clean(first.get("modId").and_then(|v| v.as_str()));
                meta.name = clean(first.get("displayName").and_then(|v| v.as_str()));
                meta.version = clean(first.get("version").and_then(|v| v.as_str()));
            }
            if let Some(deps) = value.get("dependencies").and_then(|d| d.as_table()) {
                meta.mc_hint = deps
                    .values()
                    .filter_map(|v| v.as_array())
                    .flatten()
                    .find(|d| d.get("modId").and_then(|v| v.as_str()) == Some("minecraft"))
                    .and_then(|d| d.get("versionRange").and_then(|v| v.as_str()))
                    .and_then(version_in_range);
            }
        } else {
            // Not strict TOML: fall back to the first key = "value" lines.
            let get = |key: &str| {
                text.lines().find_map(|l| {
                    let (k, v) = l.split_once('=')?;
                    (k.trim() == key).then(|| v.trim().trim_matches('"').to_string())
                })
            };
            meta.id = clean(get("modId").as_deref());
            meta.name = clean(get("displayName").as_deref());
            meta.version = clean(get("version").as_deref());
        }
        if meta.version.is_none() {
            meta.version = manifest_version(read);
        }
        return Some(meta);
    }
    None
}

/// Forge until Minecraft 1.12.
fn old_forge_metadata(read: &mut ReadEntry) -> Option<ModMetadata> {
    let json = serde_json::from_str::<Value>(&read("mcmod.info")?).ok()?;
    let first = json
        .as_array()
        .and_then(|a| a.first().cloned())
        .or_else(|| json["modList"].as_array().and_then(|a| a.first().cloned()))
        .unwrap_or(Value::Null);
    Some(ModMetadata {
        id: clean(first["modid"].as_str()),
        name: clean(first["name"].as_str()),
        version: clean(first["version"].as_str()),
        loader: Some(LoaderKind::Forge),
        mc_hint: clean(first["mcversion"].as_str()),
    })
}

// -- small parsers ---------------------------------------------------------------

/// `resourcePacks:["vanilla","file/Faithful.zip"]` from options.txt, or
/// `None` when the file/key is absent.
fn read_enabled_packs(options: &Path) -> Option<Vec<String>> {
    let text = fs::read_to_string(options).ok()?;
    let line = text
        .lines()
        .find_map(|l| l.strip_prefix("resourcePacks:"))?;
    serde_json::from_str::<Vec<String>>(line.trim()).ok()
}

/// `key=value` lines of a `.properties` file (comments skipped).
pub fn read_properties(path: &Path) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let Ok(text) = fs::read_to_string(path) else {
        return map;
    };
    for line in text.lines() {
        let line = line.trim_start();
        if line.starts_with('#') || line.starts_with('!') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let k = k.trim();
            if !k.is_empty() {
                map.insert(
                    k.to_string(),
                    v.trim().replace("\\:", ":").replace("\\=", "="),
                );
            }
        }
    }
    map
}

// ---------------------------------------------------------------------------
// Finding folders on this computer
// ---------------------------------------------------------------------------

/// Base directories to look in for launcher folders.
#[derive(Debug, Clone, Default)]
pub struct SearchRoots {
    /// The user's home directory.
    pub home: Option<PathBuf>,
    /// Roaming AppData on Windows, `~/.local/share` on Linux.
    pub data: Option<PathBuf>,
    /// Roaming AppData on Windows, `~/.config` on Linux.
    pub config: Option<PathBuf>,
}

impl SearchRoots {
    pub fn system() -> Self {
        SearchRoots {
            home: dirs::home_dir(),
            data: dirs::data_dir(),
            config: dirs::config_dir(),
        }
    }
}

/// Launcher game folders and instances found in their default locations.
pub fn find_candidates() -> Vec<FolderCandidate> {
    find_candidates_in(&SearchRoots::system())
}

/// [`find_candidates`] with explicit roots (tests).
pub fn find_candidates_in(roots: &SearchRoots) -> Vec<FolderCandidate> {
    // (relative path, launcher, is a folder of instances)
    const LOCATIONS: [(&str, LauncherKind, bool); 14] = [
        (".minecraft", LauncherKind::Official, false),
        ("minecraft", LauncherKind::Official, false), // macOS Application Support
        (
            "Library/Application Support/minecraft",
            LauncherKind::Official,
            false,
        ),
        (
            "curseforge/minecraft/Instances",
            LauncherKind::CurseForge,
            true,
        ),
        ("PrismLauncher/instances", LauncherKind::MultiMc, true),
        ("multimc/instances", LauncherKind::MultiMc, true),
        ("MultiMC/instances", LauncherKind::MultiMc, true),
        ("ModrinthApp/profiles", LauncherKind::ModrinthApp, true),
        (
            "com.modrinth.theseus/profiles",
            LauncherKind::ModrinthApp,
            true,
        ),
        (
            "gdlauncher_carbon/data/instances",
            LauncherKind::GdLauncher,
            true,
        ),
        ("gdlauncher_next/instances", LauncherKind::GdLauncher, true),
        ("ATLauncher/instances", LauncherKind::AtLauncher, true),
        (".atlauncher/instances", LauncherKind::AtLauncher, true),
        (
            "Documents/curseforge/minecraft/Instances",
            LauncherKind::CurseForge,
            true,
        ),
    ];
    let bases: Vec<&PathBuf> = [&roots.home, &roots.data, &roots.config]
        .into_iter()
        .flatten()
        .collect();
    let mut out: Vec<FolderCandidate> = Vec::new();
    let push =
        |out: &mut Vec<FolderCandidate>, path: PathBuf, launcher: LauncherKind, label: String| {
            let key = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if out
                .iter()
                .any(|c| fs::canonicalize(&c.path).unwrap_or_else(|_| c.path.clone()) == key)
            {
                return;
            }
            out.push(FolderCandidate {
                path,
                launcher,
                label,
            });
        };
    for (rel, launcher, instances) in LOCATIONS {
        for base in &bases {
            let path = base.join(rel);
            if !path.is_dir() {
                continue;
            }
            if instances {
                for inst in sorted_entries(&path) {
                    let name = file_name(&inst);
                    if !inst.is_dir() || name.starts_with('.') || name.starts_with('_') {
                        continue;
                    }
                    let label = format!("{} — {name}", launcher.label());
                    push(&mut out, inst, launcher, label);
                }
            } else if path.join("launcher_profiles.json").is_file()
                || path.join("options.txt").is_file()
            {
                let label = format!("{} — {}", launcher.label(), path.display());
                push(&mut out, path, launcher, label);
            }
        }
        if out.len() >= 60 {
            break;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Import
// ---------------------------------------------------------------------------

/// Create the (empty) installation for an import: validates the name and
/// version (fails fast, no copying yet).
pub fn create_installation_for(
    data_dir: &Path,
    scan: &ImportScan,
    request: &ImportRequest,
) -> Result<Installation, ImportError> {
    let version = request.mc_version.trim();
    if version.is_empty() {
        return Err(ImportError::MissingVersion);
    }
    let inst = installation::create_installation(
        data_dir,
        request.name.trim(),
        version,
        scan.kind == FolderKind::Server,
    )?;
    Ok(inst)
}

/// Copy the included items of `scan` into `inst` and record mods, packs,
/// server properties and the loader in its manifest. Cancellable between
/// files; the caller rolls the installation back on error.
pub fn copy_into(
    data_dir: &Path,
    inst: &mut Installation,
    scan: &ImportScan,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(ImportProgress),
) -> Result<ImportSummary, ImportError> {
    let dir = inst.dir(data_dir);
    let included: Vec<&ImportItem> = scan.items.iter().filter(|i| i.include).collect();
    let files_total: u64 = included.iter().map(|i| i.files).sum();
    let bytes_total: u64 = included.iter().map(|i| i.bytes).sum();
    disk_space::ensure(&dir, bytes_total).map_err(|source| ImportError::Copy {
        path: scan.root.clone(),
        source,
    })?;
    let mut summary = ImportSummary::default();
    let mut last_report = 0u64;

    for it in &included {
        if cancel.load(Ordering::SeqCst) {
            return Err(ImportError::Cancelled);
        }
        let dest = dir.join(&it.dest);
        let mut copy_file = |src: &Path, dst: &Path, summary: &mut ImportSummary| {
            if cancel.load(Ordering::SeqCst) {
                return Err(ImportError::Cancelled);
            }
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent).map_err(|source| ImportError::Copy {
                    path: parent.to_path_buf(),
                    source,
                })?;
            }
            let bytes = fs::copy(src, dst).map_err(|source| ImportError::Copy {
                path: src.to_path_buf(),
                source,
            })?;
            summary.files += 1;
            summary.bytes += bytes;
            if summary.files - last_report >= 8 || summary.files == files_total {
                last_report = summary.files;
                progress(ImportProgress {
                    files_done: summary.files,
                    files_total,
                    current: format!("Copying {}", it.label),
                });
            }
            Ok(())
        };
        if it.source.is_file() {
            copy_file(&it.source, &dest, &mut summary)?;
        } else {
            for entry in walkdir::WalkDir::new(&it.source) {
                let entry = entry.map_err(|err| ImportError::Copy {
                    path: it.source.clone(),
                    source: err.into(),
                })?;
                let rel = entry
                    .path()
                    .strip_prefix(&it.source)
                    .expect("walkdir stays under its root");
                let target = dest.join(rel);
                if entry.file_type().is_dir() {
                    fs::create_dir_all(&target).map_err(|source| ImportError::Copy {
                        path: target.clone(),
                        source,
                    })?;
                } else if entry.file_type().is_file() {
                    copy_file(entry.path(), &target, &mut summary)?;
                }
            }
        }
        match it.category {
            ImportCategory::Worlds => summary.worlds += 1,
            ImportCategory::Mods => summary.mods += 1,
            ImportCategory::ResourcePacks => summary.resource_packs += 1,
            _ => {}
        }
    }

    // Manifest.
    let now = installation::now_secs();
    let included_file = |category: ImportCategory, file: &str| {
        included
            .iter()
            .any(|i| i.category == category && file_name(&i.dest) == file)
    };
    for m in scan
        .mods
        .iter()
        .filter(|m| included_file(ImportCategory::Mods, &m.file))
    {
        inst.mods.push(m.entry(now));
    }
    for p in scan
        .resource_packs
        .iter()
        .filter(|p| included_file(ImportCategory::ResourcePacks, &p.file))
    {
        inst.resourcepacks.push(PackEntry {
            name: p.file.trim_end_matches(".zip").to_string(),
            source: ModSource::Local {
                original_path: scan
                    .game_dir
                    .join("resourcepacks")
                    .join(&p.file)
                    .display()
                    .to_string(),
            },
            file: p.file.clone(),
            added_at: now,
            enabled: p.enabled,
        });
    }
    if scan.kind == FolderKind::Server {
        let properties_copied = included.iter().any(|i| {
            i.category == ImportCategory::ServerFiles && file_name(&i.dest) == "server.properties"
        });
        if properties_copied {
            inst.server.properties = scan.server_properties.clone();
        }
    }
    if scan.loader.kind != LoaderKind::Vanilla {
        inst.loader = Some(ModLoader {
            kind: scan.loader.kind.id().to_string(),
            version: scan.loader.version.clone(),
        });
    }
    inst.imported_from = Some(scan.root.display().to_string());
    // Stay the same player in the imported worlds.
    inst.player = players::only_previous_player(data_dir, inst);
    installation::save_installation(data_dir, inst)?;
    progress(ImportProgress {
        files_done: files_total,
        files_total,
        current: "Done".to_string(),
    });
    Ok(summary)
}

/// Create the installation and copy everything included; on any error
/// (or cancel) the half-made installation is removed again.
pub fn import_folder(
    data_dir: &Path,
    scan: &ImportScan,
    request: &ImportRequest,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(ImportProgress),
) -> Result<(Installation, ImportSummary), ImportError> {
    let mut inst = create_installation_for(data_dir, scan, request)?;
    match copy_into(data_dir, &mut inst, scan, cancel, progress) {
        Ok(summary) => Ok((inst, summary)),
        Err(err) => {
            let _ = installation::delete_installation(data_dir, &inst.name);
            Err(err)
        }
    }
}

/// Human-readable byte size (`"1.4 MB"`).
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::AtomicU64;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mcm-import-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    pub(in crate::core) fn write_jar(path: &Path, entries: &[(&str, &str)]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        for (name, text) in entries {
            zip.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }

    fn fabric_jar(path: &Path, id: &str, name: &str, version: &str, mc: &str) {
        let json = format!(
            r#"{{"schemaVersion":1,"id":"{id}","name":"{name}","version":"{version}","depends":{{"minecraft":"~{mc}"}}}}"#
        );
        write_jar(path, &[("fabric.mod.json", &json)]);
    }

    fn world(path: &Path) {
        write(&path.join("level.dat"), "nbt");
        write(&path.join("region/r.0.0.mca"), "region");
    }

    #[test]
    fn parses_launcher_version_ids() {
        let cases = [
            ("1.21.1", Some("1.21.1"), LoaderKind::Vanilla, None),
            (
                "fabric-loader-0.16.5-1.21.1",
                Some("1.21.1"),
                LoaderKind::Fabric,
                Some("0.16.5"),
            ),
            (
                "quilt-loader-0.26.0-1.20.4",
                Some("1.20.4"),
                LoaderKind::Quilt,
                Some("0.26.0"),
            ),
            (
                "1.20.1-forge-47.2.0",
                Some("1.20.1"),
                LoaderKind::Forge,
                Some("47.2.0"),
            ),
            (
                "1.12.2-forge1.12.2-14.23.5.2860",
                Some("1.12.2"),
                LoaderKind::Forge,
                Some("14.23.5.2860"),
            ),
            (
                "1.7.10-Forge10.13.4.1614-1.7.10",
                Some("1.7.10"),
                LoaderKind::Forge,
                Some("10.13.4.1614"),
            ),
            (
                "neoforge-21.1.77",
                Some("1.21.1"),
                LoaderKind::NeoForge,
                Some("21.1.77"),
            ),
            (
                "forge-1.20.1-47.2.0",
                Some("1.20.1"),
                LoaderKind::Forge,
                Some("47.2.0"),
            ),
        ];
        for (id, mc, kind, ver) in cases {
            let (got_mc, loader) = parse_version_id(id);
            let loader = loader.unwrap_or_else(|| panic!("{id}: no loader"));
            assert_eq!(got_mc.as_deref(), mc, "{id}");
            assert_eq!(loader.kind, kind, "{id}");
            assert_eq!(loader.version.as_deref(), ver, "{id}");
        }
        assert_eq!(parse_version_id("My Custom Profile"), (None, None));
    }

    #[test]
    fn neoforge_versions_map_to_minecraft_versions() {
        assert_eq!(neoforge_mc_version("21.1.77").as_deref(), Some("1.21.1"));
        assert_eq!(neoforge_mc_version("21.0.5-beta").as_deref(), Some("1.21"));
        assert_eq!(neoforge_mc_version("20.4.237").as_deref(), Some("1.20.4"));
        assert_eq!(neoforge_mc_version("26.1.0.5").as_deref(), Some("26.1"));
        assert_eq!(neoforge_mc_version("26.1.1.3").as_deref(), Some("26.1.1"));
        assert_eq!(neoforge_mc_version("x"), None);
    }

    /// A Prism instance: metadata from mmc-pack.json + instance.cfg, mods
    /// named from their jars, packwiz index sources, worlds, configs.
    #[test]
    fn scans_a_prism_fabric_instance() {
        let root = temp_dir("prism").join("Fabulous");
        write(
            &root.join("instance.cfg"),
            "InstanceType=OneSix\nname=Fabulous Survival\n",
        );
        write(
            &root.join("mmc-pack.json"),
            r#"{"components":[{"uid":"net.minecraft","version":"1.21.1"},{"uid":"net.fabricmc.fabric-loader","version":"0.16.5"}],"formatVersion":1}"#,
        );
        let game = root.join(".minecraft");
        fabric_jar(
            &game.join("mods/sodium.jar"),
            "sodium",
            "Sodium",
            "0.6.0",
            "1.21.1",
        );
        fabric_jar(
            &game.join("mods/lithium.jar"),
            "lithium",
            "Lithium",
            "0.13.0",
            "1.21.1",
        );
        write(&game.join("mods/old.jar.disabled"), "x");
        write(
            &game.join("mods/.index/sodium.pw.toml"),
            "name = \"Sodium\"\nfilename = \"sodium.jar\"\n[update.modrinth]\nmod-id = \"AANobbMI\"\nversion = \"abc\"\n",
        );
        write(
            &game.join("options.txt"),
            "resourcePacks:[\"vanilla\",\"file/Faithful.zip\"]\n",
        );
        write(&game.join("resourcepacks/Faithful.zip"), "zip");
        write(&game.join("resourcepacks/Other.zip"), "zip");
        write(&game.join("config/sodium-options.json"), "{}");
        write(&game.join("shaderpacks/BSL.zip"), "zip");
        write(&game.join("screenshots/a.png"), "png");
        write(&game.join("logs/latest.log"), "log");
        world(&game.join("saves/My World"));
        fs::create_dir_all(game.join("saves/not a world")).unwrap();

        let scan = scan_folder(&root).unwrap();
        assert_eq!(scan.launcher, LauncherKind::MultiMc);
        assert_eq!(scan.kind, FolderKind::Client);
        assert_eq!(scan.game_dir, game);
        assert_eq!(scan.name, "Fabulous Survival");
        assert_eq!(scan.mc_version.as_deref(), Some("1.21.1"));
        assert_eq!(scan.loader.display(), "Fabric 0.16.5");
        let names: Vec<&str> = scan.mods.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["Lithium", "Sodium"]);
        let sodium = scan.mods.iter().find(|m| m.name == "Sodium").unwrap();
        assert_eq!(sodium.version.as_deref(), Some("0.6.0"));
        assert_eq!(
            sodium.source,
            ModSource::Modrinth {
                slug: "AANobbMI".into()
            }
        );
        assert!(matches!(
            scan.mods
                .iter()
                .find(|m| m.name == "Lithium")
                .unwrap()
                .source,
            ModSource::Local { .. }
        ));
        assert_eq!(scan.resource_packs.len(), 2);
        assert!(
            scan.resource_packs
                .iter()
                .find(|p| p.file == "Faithful.zip")
                .unwrap()
                .enabled
        );
        assert!(
            !scan
                .resource_packs
                .iter()
                .find(|p| p.file == "Other.zip")
                .unwrap()
                .enabled
        );
        assert_eq!(scan.worlds.len(), 1);
        assert_eq!(scan.worlds[0].folder, "My World");
        assert_eq!(
            scan.categories(),
            [
                ImportCategory::Mods,
                ImportCategory::ResourcePacks,
                ImportCategory::ShaderPacks,
                ImportCategory::Config,
                ImportCategory::Worlds,
                ImportCategory::Screenshots,
            ]
        );
        assert_eq!(
            scan.category_state(ImportCategory::Screenshots),
            Some(false)
        );
        assert!(scan.skipped.iter().any(|s| s.contains("disabled")));
        assert!(scan.skipped.iter().any(|s| s.starts_with("logs/")));
        // Fabric can be started, so there is nothing to warn about.
        assert!(!scan.warnings.iter().any(|w| w.contains("Fabric")));
    }

    #[test]
    fn imports_a_client_folder_and_records_the_manifest() {
        let src = temp_dir("client-src").join(".minecraft");
        write(
            &src.join("launcher_profiles.json"),
            r#"{"profiles":{"a":{"lastVersionId":"1.20.1-forge-47.2.0","lastUsed":"2025-01-02T00:00:00Z","type":"custom"},"b":{"lastVersionId":"1.19.2","lastUsed":"2024-01-01T00:00:00Z","type":"custom"},"c":{"lastVersionId":"latest-release","lastUsed":"2026-01-01T00:00:00Z","type":"latest-release"}}}"#,
        );
        write_jar(
            &src.join("mods/jei.jar"),
            &[
                (
                    "META-INF/mods.toml",
                    "modLoader=\"javafml\"\nloaderVersion=\"[47,)\"\n[[mods]]\nmodId=\"jei\"\nversion=\"${file.jarVersion}\"\ndisplayName=\"Just Enough Items\"\n[[dependencies.jei]]\nmodId=\"minecraft\"\nmandatory=true\nversionRange=\"[1.20.1,1.20.2)\"\n",
                ),
                ("META-INF/MANIFEST.MF", "Manifest-Version: 1.0\nImplementation-Version: 15.2.0.27\n"),
            ],
        );
        write(&src.join("options.txt"), "fov:0.5\n");
        write(&src.join("resourcepacks/Pack.zip"), "zip");
        world(&src.join("saves/Survival"));
        let uuid = "11111111-2222-4333-8444-555555555555";
        write(
            &src.join(format!("saves/Survival/playerdata/{uuid}.dat")),
            "nbt",
        );
        write(
            &src.join("usernamecache.json"),
            &format!(r#"{{"{uuid}":"Karin"}}"#),
        );
        write(&src.join("versions/1.20.1/1.20.1.jar"), "jar");

        let scan = scan_folder(&src).unwrap();
        assert_eq!(scan.launcher, LauncherKind::Official);
        assert_eq!(scan.name, "Imported Minecraft");
        assert_eq!(scan.mc_version.as_deref(), Some("1.20.1"));
        assert_eq!(scan.loader.display(), "Forge 47.2.0");
        let jei = &scan.mods[0];
        assert_eq!(jei.name, "Just Enough Items");
        assert_eq!(jei.version.as_deref(), Some("15.2.0.27"));
        assert_eq!(jei.loader, Some(LoaderKind::Forge));
        assert!(scan.skipped.iter().any(|s| s.starts_with("versions/")));

        let data = temp_dir("client-data");
        let cancel = AtomicBool::new(false);
        let mut events = Vec::new();
        let (inst, summary) = import_folder(
            &data,
            &scan,
            &ImportRequest {
                name: "My Forge".into(),
                mc_version: "1.20.1".into(),
            },
            &cancel,
            &mut |p| events.push(p),
        )
        .unwrap();
        assert_eq!(summary.mods, 1);
        assert_eq!(summary.worlds, 1);
        assert_eq!(summary.resource_packs, 1);
        assert_eq!(
            events.last().unwrap().files_done,
            events.last().unwrap().files_total
        );
        let dir = inst.dir(&data);
        assert!(dir.join("mods/jei.jar").is_file());
        assert!(dir.join("options.txt").is_file());
        assert!(dir.join("saves/Survival/region/r.0.0.mca").is_file());
        assert!(dir.join("resourcepacks/Pack.zip").is_file());
        assert!(!dir.join("versions").exists(), "versions are never copied");

        let loaded = installation::load_installation(&data, "My Forge").unwrap();
        assert_eq!(loaded.mc_version, "1.20.1");
        assert_eq!(loaded.mods.len(), 1);
        assert_eq!(loaded.mods[0].project_name, "Just Enough Items");
        assert_eq!(loaded.mods[0].file, "jei.jar");
        assert_eq!(loaded.resourcepacks[0].file, "Pack.zip");
        let player = loaded.player.as_ref().expect("the earlier player");
        assert_eq!((&*player.name, &*player.uuid), ("Karin", uuid));
        assert_eq!(
            loaded.loader,
            Some(ModLoader {
                kind: "forge".into(),
                version: Some("47.2.0".into())
            })
        );
        assert_eq!(
            loaded.imported_from.as_deref(),
            Some(src.display().to_string().as_str())
        );
        assert!(!loaded.server.enabled);
        // The source folder is untouched.
        assert!(src.join("mods/jei.jar").is_file());
    }

    #[test]
    fn scans_and_imports_a_vanilla_server() {
        let src = temp_dir("server").join("SMP");
        write(
            &src.join("server.properties"),
            "#Minecraft server properties\nserver-port=25570\nmotd=Hello\\: world\nlevel-name=world\n",
        );
        write(&src.join("eula.txt"), "eula=true\n");
        write(&src.join("ops.json"), "[]");
        write_jar(
            &src.join("server.jar"),
            &[("version.json", r#"{"id":"1.21.4","name":"1.21.4"}"#)],
        );
        world(&src.join("world"));
        world(&src.join("world_nether"));
        write(&src.join("logs/latest.log"), "log");

        let scan = scan_folder(&src).unwrap();
        assert_eq!(scan.kind, FolderKind::Server);
        assert_eq!(scan.name, "SMP");
        assert_eq!(scan.mc_version.as_deref(), Some("1.21.4"));
        assert_eq!(scan.version_source.as_deref(), Some("server jar"));
        assert_eq!(scan.loader.kind, LoaderKind::Vanilla);
        assert_eq!(scan.worlds.len(), 2);
        assert_eq!(
            scan.server_properties.get("motd").map(String::as_str),
            Some("Hello: world")
        );
        assert!(scan.skipped.iter().any(|s| s.contains("server.jar")));
        assert!(scan.warnings.is_empty(), "{:?}", scan.warnings);

        let data = temp_dir("server-data");
        let (inst, _) = import_folder(
            &data,
            &scan,
            &ImportRequest {
                name: scan.name.clone(),
                mc_version: "1.21.4".into(),
            },
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap();
        let dir = inst.dir(&data);
        assert!(inst.server.enabled);
        assert_eq!(
            inst.server
                .properties
                .get("server-port")
                .map(String::as_str),
            Some("25570")
        );
        assert!(dir.join("server/server.properties").is_file());
        assert!(dir.join("server/eula.txt").is_file());
        assert!(dir.join("server/world/level.dat").is_file());
        assert!(dir.join("server/world_nether/level.dat").is_file());
        assert!(
            !dir.join("server/server.jar").exists(),
            "jars are not copied"
        );
    }

    #[test]
    fn detects_forge_and_paper_servers() {
        let forge = temp_dir("forge-server");
        write(&forge.join("server.properties"), "server-port=25565\n");
        fs::create_dir_all(forge.join("libraries/net/minecraftforge/forge/1.20.1-47.3.0")).unwrap();
        write(&forge.join("run.bat"), "java @libraries/...");
        let scan = scan_folder(&forge).unwrap();
        assert_eq!(scan.mc_version.as_deref(), Some("1.20.1"));
        assert_eq!(scan.loader.display(), "Forge 47.3.0");

        let neo = temp_dir("neo-server");
        write(&neo.join("eula.txt"), "eula=true\n");
        fs::create_dir_all(neo.join("libraries/net/neoforged/neoforge/21.1.77")).unwrap();
        let scan = scan_folder(&neo).unwrap();
        assert_eq!(scan.mc_version.as_deref(), Some("1.21.1"));
        assert_eq!(scan.loader.kind, LoaderKind::NeoForge);

        let paper = temp_dir("paper-server");
        write(&paper.join("server.properties"), "level-name=world\n");
        write(&paper.join("paper-1.21.1-120.jar"), "not a zip");
        write(&paper.join("plugins/EssentialsX.jar"), "jar");
        let scan = scan_folder(&paper).unwrap();
        assert_eq!(scan.mc_version.as_deref(), Some("1.21.1"));
        assert_eq!(scan.loader.kind, LoaderKind::Paper);
        assert_eq!(
            scan.categories(),
            [ImportCategory::ServerFiles, ImportCategory::Plugins]
        );
        assert!(scan.warnings.iter().any(|w| w.contains("plugins")));
    }

    #[test]
    fn reads_curseforge_instances() {
        let root = temp_dir("cf").join("All the Mods");
        write(
            &root.join("minecraftinstance.json"),
            r#"{"name":"All the Mods 9","gameVersion":"1.20.1","baseModLoader":{"name":"forge-47.2.0"},"installedAddons":[{"addonID":238222,"name":"Just Enough Items (JEI)","installedFile":{"id":1,"fileName":"jei.jar","displayName":"jei-1.20.1-forge-15.2.0.27"}}]}"#,
        );
        write(&root.join("mods/jei.jar"), "not a zip");
        write(&root.join("options.txt"), "");
        let scan = scan_folder(&root).unwrap();
        assert_eq!(scan.launcher, LauncherKind::CurseForge);
        assert_eq!(scan.name, "All the Mods 9");
        assert_eq!(scan.mc_version.as_deref(), Some("1.20.1"));
        assert_eq!(scan.loader.display(), "Forge 47.2.0");
        assert_eq!(scan.mods[0].name, "Just Enough Items (JEI)");
        assert_eq!(scan.mods[0].source, ModSource::CurseForge { id: 238222 });
        assert_eq!(
            scan.mods[0].version.as_deref(),
            Some("jei-1.20.1-forge-15.2.0.27")
        );
    }

    #[test]
    fn version_is_guessed_from_mods_and_missing_version_is_reported() {
        let dir = temp_dir("guess");
        fabric_jar(&dir.join("mods/a.jar"), "a", "A", "1", "1.20.4");
        fabric_jar(&dir.join("mods/b.jar"), "b", "B", "1", "1.20.4");
        let scan = scan_folder(&dir).unwrap();
        assert_eq!(scan.mc_version.as_deref(), Some("1.20.4"));
        assert_eq!(scan.loader.kind, LoaderKind::Fabric);
        assert!(scan.warnings.iter().any(|w| w.contains("guessed")));

        let bare = temp_dir("bare");
        write(&bare.join("options.txt"), "");
        let scan = scan_folder(&bare).unwrap();
        assert_eq!(scan.mc_version, None);
        let data = temp_dir("bare-data");
        let err = import_folder(
            &data,
            &scan,
            &ImportRequest {
                name: "x".into(),
                mc_version: " ".into(),
            },
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(matches!(err, ImportError::MissingVersion));
    }

    #[test]
    fn an_import_that_would_fill_the_disk_is_refused() {
        let dir = temp_dir("huge");
        write(&dir.join("options.txt"), "");
        let mut scan = scan_folder(&dir).unwrap();
        scan.items[0].include = true;
        scan.items[0].bytes = 1 << 60;
        let data = temp_dir("huge-data");
        let request = ImportRequest {
            name: "x".into(),
            mc_version: "1.21.4".into(),
        };
        let never = AtomicBool::new(false);
        let err = import_folder(&data, &scan, &request, &never, &mut |_| {}).unwrap_err();
        assert!(err.to_string().contains("not enough disk space"), "{err}");
        assert!(!installation::installation_dir(&data, "x").exists());
    }

    #[test]
    fn rejects_folders_that_are_not_minecraft() {
        let dir = temp_dir("not-mc");
        write(&dir.join("notes.txt"), "hi");
        assert!(matches!(
            scan_folder(&dir),
            Err(ImportError::NotMinecraft(_))
        ));
        assert!(matches!(
            scan_folder(&dir.join("missing")),
            Err(ImportError::NotAFolder(_))
        ));
    }

    #[test]
    fn excluded_items_are_not_copied_and_cancel_rolls_back() {
        let src = temp_dir("excl");
        write(&src.join("options.txt"), "");
        world(&src.join("saves/A"));
        world(&src.join("saves/B"));
        write(&src.join("config/x.toml"), "x");
        let mut scan = scan_folder(&src).unwrap();
        for it in scan.items.iter_mut().filter(|i| i.label == "B") {
            it.include = false;
        }
        scan.set_category(ImportCategory::Config, false);
        assert_eq!(scan.category_state(ImportCategory::Worlds), None, "mixed");
        let data = temp_dir("excl-data");
        let req = ImportRequest {
            name: "Ex".into(),
            mc_version: "1.21.1".into(),
        };
        let (inst, summary) =
            import_folder(&data, &scan, &req, &AtomicBool::new(false), &mut |_| {}).unwrap();
        assert_eq!(summary.worlds, 1);
        let dir = inst.dir(&data);
        assert!(dir.join("saves/A/level.dat").is_file());
        assert!(!dir.join("saves/B").exists());
        assert!(!dir.join("config/x.toml").exists());

        let err =
            import_folder(&data, &scan, &req, &AtomicBool::new(true), &mut |_| {}).unwrap_err();
        assert!(matches!(err, ImportError::Cancelled));
        assert!(
            !installation::installation_dir(&data, "Ex-2").exists(),
            "rolled back"
        );
    }

    #[test]
    fn finds_launcher_folders_in_default_locations() {
        let home = temp_dir("home");
        let data = home.join("AppData");
        write(&data.join(".minecraft/launcher_profiles.json"), "{}");
        fs::create_dir_all(home.join("curseforge/minecraft/Instances/ATM9")).unwrap();
        fs::create_dir_all(data.join("PrismLauncher/instances/Fabulous")).unwrap();
        fs::create_dir_all(data.join("PrismLauncher/instances/.tmp")).unwrap();
        let found = find_candidates_in(&SearchRoots {
            home: Some(home.clone()),
            data: Some(data.clone()),
            config: Some(data.clone()),
        });
        let labels: Vec<&str> = found.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(found.len(), 3, "{labels:?}");
        assert_eq!(found[0].launcher, LauncherKind::Official);
        assert!(labels.contains(&"CurseForge — ATM9"));
        assert!(labels.contains(&"Prism Launcher / MultiMC — Fabulous"));
    }

    #[test]
    fn category_ids_round_trip() {
        for c in ImportCategory::ALL {
            let id = serde_json::to_value(c).unwrap();
            assert_eq!(ImportCategory::from_id(id.as_str().unwrap()), Some(c));
        }
        assert_eq!(
            ImportCategory::from_id("resource packs"),
            Some(ImportCategory::ResourcePacks)
        );
        assert_eq!(format_bytes(1536), "1.5 KB");
    }
}
