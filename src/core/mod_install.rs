//! Service that moves mods in and out of installations.
//!
//! An installed mod is a pair:
//!
//! - a file inside `data/installations/{name}/mods/`, and
//! - a [`ModEntry`] in the installation manifest (`mc-manager.json`).
//!
//! [`add_mod`] downloads the mod file through an injectable
//! [`ModDownloader`] (so unit tests never touch the network), verifies its
//! sha512 digest when one is known, moves the file into place and updates
//! the manifest atomically. [`remove_mod`] does the reverse, and
//! [`list_mods`] reports the installation's mods together with a
//! compatibility note (e.g. a mod whose file was deleted from disk).
//!
//! # Filename collisions
//!
//! - The *same* [`ModSource`] re-added under the same file name is an
//!   **upgrade**: the old file is replaced and the manifest entry is
//!   updated in place (`added_at` is preserved).
//! - A *different* source under the same file name is **kept**: the new
//!   file is renamed with a `-2` suffix (then `-3`, ... when needed) and a
//!   warning is returned.
//!
//! # Failure safety
//!
//! Downloads go to a `{file}.part` temp file first; the sha512 digest is
//! verified on the temp file before anything is moved. The manifest is only
//! saved *after* the mod file is in place, and the save itself is atomic
//! (temp file + rename, see [`save_installation`]) — so a failed download
//! or a hash mismatch can never leave a corrupt `mc-manager.json` or a
//! half-written mod file behind.
//!
//! [`ModSource`]: crate::model::installation::ModSource
//! [`save_installation`]: crate::model::installation::save_installation

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use sha2::{Digest, Sha512};
use thiserror::Error;

use super::disk_space;
use crate::model::installation::{
    installation_dir, load_installation, now_secs, save_installation, Installation,
    InstallationError, ModEntry, ModSource, PackEntry,
};
use crate::model::settings::Settings;
use crate::mods::catalog::{
    normalized_title, versions_from_curseforge, versions_from_modrinth, Catalog, CatalogVersionFile,
};
use crate::mods::curseforge::CurseForgeClient;
use crate::mods::ldtteam::LdtteamClient;
use crate::mods::modrinth::{base_game_version, ModrinthClient, MrVersion};

/// Errors produced by the mod install service.
#[derive(Debug, Error)]
pub enum ModInstallError {
    /// Errors from the installation registry (missing installation, I/O,
    /// manifest problems).
    #[error(transparent)]
    Installation(#[from] InstallationError),

    /// A raw I/O error outside the registry (temp-file handling).
    #[error(transparent)]
    Io(#[from] std::io::Error),

    /// The mod's file name is not a safe single path component.
    #[error("invalid mod file name {file:?}: {reason}")]
    InvalidModFile { file: String, reason: String },

    /// The downloader failed to fetch the file.
    #[error("download failed for {url}: {message}")]
    DownloadFailed { url: String, message: String },

    /// The downloaded file's sha512 digest did not match the expected one.
    #[error("sha512 mismatch for {url}: expected {expected}, got {actual}")]
    Sha512Mismatch {
        url: String,
        expected: String,
        actual: String,
    },

    /// No installed mod with that project name.
    #[error("mod {project_name:?} is not installed in installation {installation:?}")]
    ModNotFound {
        installation: String,
        project_name: String,
    },

    /// A second file of the same mod would stop the game from starting.
    #[error("{project_name} {version} is installed already; update it on the Installations tab")]
    AlreadyInstalled {
        project_name: String,
        version: String,
    },

    /// No installed resource pack with that name.
    #[error("resource pack {pack_name:?} is not installed in installation {installation:?}")]
    PackNotFound {
        installation: String,
        pack_name: String,
    },
}

/// A pluggable file fetcher for named/stateful downloaders (HTTP clients,
/// test fakes with recorded state, ...).
///
/// The service downloads into a temporary `{file}.part` file next to the
/// final destination and verifies the sha512 digest itself, so a downloader
/// only has to write the raw bytes of `url` to `dest`.
///
/// [`add_mod_with_downloader`] accepts `&mut dyn ModDownloader` directly;
/// [`add_mod`] takes any `FnMut` instead, so plain closures can be injected
/// without a wrapper type (unit tests write in-memory bytes and skip the
/// network entirely).
pub trait ModDownloader {
    /// Fetch `url` and write the file contents to `dest`.
    fn download(&mut self, url: &str, dest: &Path) -> Result<(), ModInstallError>;
}

/// A [`ModDownloader`] backed by a blocking HTTP(S) client.
///
/// Runs the download to completion on the calling thread — call it from
/// `tokio::task::spawn_blocking` (or similar), never from the egui main
/// thread.
#[derive(Clone)]
pub struct HttpModDownloader {
    client: reqwest::blocking::Client,
}

impl HttpModDownloader {
    /// Build a downloader with default transport settings.
    pub fn new() -> Result<Self, ModInstallError> {
        let client = reqwest::blocking::Client::builder().build().map_err(|e| {
            ModInstallError::DownloadFailed {
                url: String::new(),
                message: e.to_string(),
            }
        })?;
        Ok(Self { client })
    }
}

impl ModDownloader for HttpModDownloader {
    fn download(&mut self, url: &str, dest: &Path) -> Result<(), ModInstallError> {
        tracing::debug!(url, path = %dest.display(), "GET {url}");
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let response = match self.client.get(url).send() {
            Ok(response) => {
                tracing::debug!(url, status = %response.status(), "download response");
                response
            }
            Err(e) => {
                tracing::error!(url, error = %e, "mod download failed");
                return Err(ModInstallError::DownloadFailed {
                    url: url.to_string(),
                    message: e.to_string(),
                });
            }
        };
        if !response.status().is_success() {
            tracing::error!(url, status = %response.status(), "mod download returned an error status");
            return Err(ModInstallError::DownloadFailed {
                url: url.to_string(),
                message: format!("HTTP status {}", response.status()),
            });
        }
        disk_space::ensure_file(dest, response.content_length())?;
        let bytes = response.bytes().map_err(|e| {
            tracing::error!(url, error = %e, "failed to read mod download body");
            ModInstallError::DownloadFailed {
                url: url.to_string(),
                message: e.to_string(),
            }
        })?;
        fs::write(dest, bytes)?;
        Ok(())
    }
}

/// Outcome of [`add_mod`].
#[derive(Debug, Clone)]
pub struct AddModResult {
    /// The mod entry as persisted in the manifest (its `file` may have been
    /// renamed because of a filename collision).
    pub entry: ModEntry,
    /// True when an existing same-source mod was replaced in place
    /// (an upgrade).
    pub upgraded: bool,
    /// Non-fatal notices (e.g. the file was renamed because another source
    /// already uses the name).
    pub warnings: Vec<String>,
}

/// One row of [`list_mods`]: the manifest entry plus on-disk state.
#[derive(Debug, Clone)]
pub struct ModInfo {
    /// The manifest entry.
    pub entry: ModEntry,
    /// Where the mod file lives (or would live) under `mods/`.
    pub path: PathBuf,
    /// The mod file is missing from disk (the installation is broken).
    pub file_missing: bool,
    /// A human-readable note about using this mod with the installation
    /// (e.g. its file is missing). `None` when everything is fine.
    pub compatibility_note: Option<String>,
}

/// Add a mod to an installation.
///
/// Downloads `download_url` into
/// `data/installations/{installation_name}/mods/{file}` (via a
/// `{file}.part` temp file), verifies `expected_hash` (a raw sha512
/// digest) when provided, and appends or updates the `entry` in
/// `mc-manager.json` — the save bumps `updated_at` and is atomic.
///
/// Collision policy for `entry.file`:
///
/// - An existing entry with the **same file and same source** is upgraded:
///   the old file is replaced, the entry is updated in place (position and
///   `added_at` preserved), `upgraded` is `true`.
/// - An existing entry with the **same file but a different source** is
///   kept: the new file is renamed `stem-2.ext` (then `-3`, ... when
///   taken) and a warning is returned.
/// - A file present on disk without a manifest entry (an orphan) is simply
///   overwritten.
///
/// On any failure (bad download, hash mismatch, I/O) the manifest is left
/// untouched and no temp file is left behind.
///
/// `downloader` is called with the download URL and the temporary
/// destination path; any closure `FnMut(&str, &Path) -> Result<(),
/// ModInstallError>` works. For stateful/named downloaders see
/// [`add_mod_with_downloader`].
pub fn add_mod(
    data_dir: &Path,
    installation_name: &str,
    entry: ModEntry,
    download_url: &str,
    expected_hash: Option<[u8; 64]>,
    mut downloader: impl FnMut(&str, &Path) -> Result<(), ModInstallError>,
) -> Result<AddModResult, ModInstallError> {
    validate_mod_file_name(&entry.file)?;

    let mut installation = load_installation(data_dir, installation_name)?;
    let mods_dir = installation_dir(data_dir, &installation.name).join("mods");
    fs::create_dir_all(&mods_dir)?;

    // --- Filename collision policy ---------------------------------------
    let same_source_idx: Vec<usize> = installation
        .mods
        .iter()
        .enumerate()
        .filter(|(_, m)| m.file == entry.file && m.source == entry.source)
        .map(|(idx, _)| idx)
        .collect();
    let other_owner = installation
        .mods
        .iter()
        .find(|m| m.file == entry.file && m.source != entry.source);

    let mut warnings: Vec<String> = Vec::new();
    let (final_file, upgraded) = if !same_source_idx.is_empty() {
        // Same source, same file: upgrade in place.
        (entry.file.clone(), true)
    } else if let Some(owner) = other_owner {
        let renamed = free_mod_file_name(&installation, &entry.file, &mods_dir);
        warnings.push(format!(
            "file name {} is already used by {source}; saved the new file as {renamed}",
            entry.file,
            source = owner.source,
        ));
        (renamed, false)
    } else {
        (entry.file.clone(), false)
    };

    // --- Download (to a temp file) and verify -----------------------------
    let dest = mods_dir.join(&final_file);
    let tmp = mods_dir.join(format!("{final_file}.part"));
    fetch_verified(download_url, expected_hash, &tmp, &mut downloader)?;

    // --- Move into place ----------------------------------------------------
    if dest.exists() {
        // Old version (upgrade) or an orphan file not in the manifest.
        fs::remove_file(&dest)?;
    }
    if let Err(err) = fs::rename(&tmp, &dest) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }

    // --- Update the manifest (only now that the file is in place) ----------
    let mut persisted = entry;
    persisted.file = final_file;
    if upgraded {
        let idx = same_source_idx[0];
        persisted.added_at = installation.mods[idx].added_at;
        if same_source_idx.len() > 1 {
            // Defensive: never expected, but keep the first entry only.
            for dup in same_source_idx[1..].iter().rev() {
                installation.mods.remove(*dup);
            }
        }
        installation.mods[idx] = persisted.clone();
    } else {
        persisted.added_at = now_secs();
        installation.mods.push(persisted.clone());
    }

    save_installation(data_dir, &mut installation)?;

    Ok(AddModResult {
        entry: persisted,
        upgraded,
        warnings,
    })
}

/// [`add_mod`] for mods the user picks: refuses another version of an
/// installed mod, which is up to [`super::mod_update`].
pub fn add_mod_with_downloader(
    data_dir: &Path,
    installation_name: &str,
    entry: ModEntry,
    download_url: &str,
    expected_hash: Option<[u8; 64]>,
    downloader: &mut dyn ModDownloader,
) -> Result<AddModResult, ModInstallError> {
    let installation = load_installation(data_dir, installation_name)?;
    if let Some(installed) = installed_copy(data_dir, &installation, &entry) {
        if (&installed.file, &installed.version_number) != (&entry.file, &entry.version_number) {
            return Err(ModInstallError::AlreadyInstalled {
                project_name: installed.project_name.clone(),
                version: installed.version_number.clone(),
            });
        }
    }
    add_mod(
        data_dir,
        installation_name,
        entry,
        download_url,
        expected_hash,
        |url, dest| downloader.download(url, dest),
    )
}

/// Outcome of [`add_pack`].
#[derive(Debug, Clone)]
pub struct AddPackResult {
    /// The pack entry as persisted in the manifest (its `file` may have
    /// been renamed because of a filename collision).
    pub entry: PackEntry,
    /// True when an existing same-source pack was replaced in place.
    pub upgraded: bool,
    /// Non-fatal notices (e.g. the file was renamed because another source
    /// already uses the name).
    pub warnings: Vec<String>,
}

/// Add a resource pack to an installation — the resource-pack twin of
/// [`add_mod`], targeting `data/installations/{installation_name}/resourcepacks/`
/// and the manifest's `resourcepacks` list.
///
/// Same contract as [`add_mod`]: download to a `{file}.part` temp file,
/// verify `expected_hash` (raw sha512) when provided, move into place,
/// then update the manifest atomically. The filename collision policy is
/// identical (same source + file → upgrade in place; different source +
/// file → renamed `stem-2.ext` with a warning).
///
/// Launch flag: a newly added pack is recorded as **enabled** (it was just
/// selected, so the launcher should pass it at launch). An in-place
/// upgrade keeps the existing entry's `enabled` state, so upgrading a
/// pack never changes the user's launch configuration.
pub fn add_pack(
    data_dir: &Path,
    installation_name: &str,
    entry: PackEntry,
    download_url: &str,
    expected_hash: Option<[u8; 64]>,
    mut downloader: impl FnMut(&str, &Path) -> Result<(), ModInstallError>,
) -> Result<AddPackResult, ModInstallError> {
    validate_mod_file_name(&entry.file)?;

    let mut installation = load_installation(data_dir, installation_name)?;
    let packs_dir = installation_dir(data_dir, &installation.name).join("resourcepacks");
    fs::create_dir_all(&packs_dir)?;

    // --- Filename collision policy (same rules as add_mod) ----------------
    let same_source_idx: Vec<usize> = installation
        .resourcepacks
        .iter()
        .enumerate()
        .filter(|(_, p)| p.file == entry.file && p.source == entry.source)
        .map(|(idx, _)| idx)
        .collect();
    let other_owner = installation
        .resourcepacks
        .iter()
        .find(|p| p.file == entry.file && p.source != entry.source);

    let mut warnings: Vec<String> = Vec::new();
    let (final_file, upgraded) = if !same_source_idx.is_empty() {
        (entry.file.clone(), true)
    } else if let Some(owner) = other_owner {
        let renamed = free_pack_file_name(&installation, &entry.file, &packs_dir);
        warnings.push(format!(
            "file name {} is already used by {source}; saved the new file as {renamed}",
            entry.file,
            source = owner.source,
        ));
        (renamed, false)
    } else {
        (entry.file.clone(), false)
    };

    // --- Download (to a temp file) and verify -----------------------------
    let dest = packs_dir.join(&final_file);
    let tmp = packs_dir.join(format!("{final_file}.part"));
    fetch_verified(download_url, expected_hash, &tmp, &mut downloader)?;

    // --- Move into place ----------------------------------------------------
    if dest.exists() {
        // Old version (upgrade) or an orphan file not in the manifest.
        fs::remove_file(&dest)?;
    }
    if let Err(err) = fs::rename(&tmp, &dest) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }

    // --- Update the manifest (only now that the file is in place) ----------
    let mut persisted = entry;
    persisted.file = final_file;
    if upgraded {
        let idx = same_source_idx[0];
        persisted.added_at = installation.resourcepacks[idx].added_at;
        // An upgrade must not change the user's launch configuration.
        persisted.enabled = installation.resourcepacks[idx].enabled;
        installation.resourcepacks[idx] = persisted.clone();
    } else {
        persisted.added_at = now_secs();
        // The user just selected this pack: it is enabled at launch.
        persisted.enabled = true;
        installation.resourcepacks.push(persisted.clone());
    }

    save_installation(data_dir, &mut installation)?;

    Ok(AddPackResult {
        entry: persisted,
        upgraded,
        warnings,
    })
}

/// [`add_pack`] with a [`ModDownloader`] trait object (HTTP clients, test
/// fakes with recorded state, ...).
pub fn add_pack_with_downloader(
    data_dir: &Path,
    installation_name: &str,
    entry: PackEntry,
    download_url: &str,
    expected_hash: Option<[u8; 64]>,
    downloader: &mut dyn ModDownloader,
) -> Result<AddPackResult, ModInstallError> {
    add_pack(
        data_dir,
        installation_name,
        entry,
        download_url,
        expected_hash,
        |url, dest| downloader.download(url, dest),
    )
}

/// Remove the resource pack(s) with `pack_name` from an installation:
/// deletes their file(s) from `resourcepacks/` and removes the manifest
/// entries (atomic save). Returns the removed entries.
///
/// When several entries share the same name (e.g. the same pack installed
/// from two sources), all of them are removed. Mods are never touched.
pub fn remove_pack(
    data_dir: &Path,
    installation_name: &str,
    pack_name: &str,
) -> Result<Vec<PackEntry>, ModInstallError> {
    let pack_name = pack_name.trim();
    let mut installation = load_installation(data_dir, installation_name)?;
    let packs_dir = installation_dir(data_dir, &installation.name).join("resourcepacks");

    let (kept, removed): (Vec<PackEntry>, Vec<PackEntry>) = installation
        .resourcepacks
        .into_iter()
        .partition(|p| p.name != pack_name);
    if removed.is_empty() {
        return Err(ModInstallError::PackNotFound {
            installation: installation.name.clone(),
            pack_name: pack_name.to_string(),
        });
    }

    for pack in &removed {
        let _ = fs::remove_file(packs_dir.join(&pack.file));
    }
    installation.resourcepacks = kept;
    save_installation(data_dir, &mut installation)?;
    Ok(removed)
}

/// Remove the mod(s) with `project_name` from an installation: deletes
/// their file(s) from `mods/` and removes the manifest entries (atomic
/// save). Returns the removed entries.
///
/// When several entries share the same project name (e.g. the same mod
/// installed from two sources), all of them are removed.
pub fn remove_mod(
    data_dir: &Path,
    installation_name: &str,
    project_name: &str,
) -> Result<Vec<ModEntry>, ModInstallError> {
    let project_name = project_name.trim();
    let mut installation = load_installation(data_dir, installation_name)?;
    let mods_dir = installation_dir(data_dir, &installation.name).join("mods");

    let (kept, removed): (Vec<ModEntry>, Vec<ModEntry>) = installation
        .mods
        .into_iter()
        .partition(|m| m.project_name != project_name);
    if removed.is_empty() {
        return Err(ModInstallError::ModNotFound {
            installation: installation.name.clone(),
            project_name: project_name.to_string(),
        });
    }

    for mod_entry in &removed {
        let _ = fs::remove_file(mods_dir.join(&mod_entry.file));
    }
    installation.mods = kept;
    save_installation(data_dir, &mut installation)?;
    Ok(removed)
}

/// List the installation's mods with on-disk state.
///
/// `compatibility_note` is `Some` when the mod is not usable as-is (its
/// file is missing from `mods/`); `None` otherwise.
pub fn list_mods(
    data_dir: &Path,
    installation_name: &str,
) -> Result<Vec<ModInfo>, ModInstallError> {
    let installation = load_installation(data_dir, installation_name)?;
    let mods_dir = installation_dir(data_dir, &installation.name).join("mods");
    let mut infos = Vec::with_capacity(installation.mods.len());
    for entry in installation.mods {
        let path = mods_dir.join(&entry.file);
        let file_missing = !path.is_file();
        let compatibility_note = if file_missing {
            Some(format!(
                "{} is missing from mods/; re-add the mod to restore it",
                entry.file
            ))
        } else {
            None
        };
        infos.push(ModInfo {
            entry,
            path,
            file_missing,
            compatibility_note,
        });
    }
    Ok(infos)
}

// ---------------------------------------------------------------------------
// Outdated checks (async, injectable sources)
// ---------------------------------------------------------------------------

/// The outcome of comparing one installed mod with its source's newest
/// compatible version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateStatus {
    /// A newer compatible version exists on the source — an "Update"
    /// button is offered for this mod.
    Outdated,
    /// The installed version is the newest compatible one.
    UpToDate,
    /// The newest version could not be determined: a local mod (no
    /// project on a database), a CurseForge mod without an API key, an
    /// unreachable source, or no version for the installation's game
    /// version.
    Unknown,
}

/// One row of [`check_outdated`]: the installed entry, the comparison
/// result, and — when known — the newest compatible version to update to.
#[derive(Debug, Clone)]
pub struct OutdatedMod {
    /// The installed entry (as in the manifest).
    pub entry: ModEntry,
    /// The comparison result.
    pub status: UpdateStatus,
    /// The newest compatible version string (when the source could be
    /// queried at all).
    pub latest_version: Option<String>,
    /// The newest compatible version's downloadable file (when the source
    /// could be queried) — what an "Update" click downloads.
    pub latest_file: Option<CatalogVersionFile>,
}

impl OutdatedMod {
    /// `true` when a newer compatible version is available.
    pub fn is_outdated(&self) -> bool {
        matches!(self.status, UpdateStatus::Outdated)
    }
}

/// A source that can report a mod project's version files, newest first.
///
/// The production implementation ([`RealLatestVersionSource`]) wraps
/// Modrinth (always available) and CurseForge (only when the API key is
/// configured); unit tests inject a fake so the check logic can be tested
/// without a network.
#[async_trait]
pub trait LatestVersionSource: Send + Sync {
    /// Whether this source can answer for `entry`'s project. `false` for
    /// local mods and for CurseForge without an API key — the mod's
    /// report then says [`UpdateStatus::Unknown`].
    fn source_available(&self, entry: &ModEntry) -> bool;

    /// `entry`'s project's newest compatible version files, **newest
    /// first**, already filtered to the installation's `game_version`
    /// (empty when the source is unknown/unreachable or the project has
    /// no version for that game version).
    async fn latest_versions(
        &self,
        entry: &ModEntry,
        game_version: &str,
    ) -> Vec<CatalogVersionFile>;
}

/// The production [`LatestVersionSource`]: Modrinth (public API, always
/// available) plus CurseForge (only when a key is configured).
#[derive(Clone)]
pub struct RealLatestVersionSource {
    modrinth: ModrinthClient,
    curseforge: CurseForgeClient,
    ldtteam: LdtteamClient,
}

impl Default for RealLatestVersionSource {
    fn default() -> Self {
        Self::new()
    }
}

impl RealLatestVersionSource {
    /// A source with a Modrinth client and no CurseForge key.
    pub fn new() -> Self {
        Self {
            modrinth: ModrinthClient::new(),
            curseforge: CurseForgeClient::with_api_key(None),
            ldtteam: LdtteamClient::new(),
        }
    }

    /// Build from the app's settings (`curseforge_api_key` enables the
    /// CurseForge side).
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            modrinth: ModrinthClient::new(),
            curseforge: CurseForgeClient::from_settings(settings),
            ldtteam: LdtteamClient::new(),
        }
    }
}

#[async_trait]
impl LatestVersionSource for RealLatestVersionSource {
    fn source_available(&self, entry: &ModEntry) -> bool {
        match entry.source {
            ModSource::Modrinth { .. } | ModSource::Ldtteam { .. } => true,
            ModSource::CurseForge { .. } => self.curseforge.is_available(),
            ModSource::Local { .. } => false,
        }
    }

    async fn latest_versions(
        &self,
        entry: &ModEntry,
        game_version: &str,
    ) -> Vec<CatalogVersionFile> {
        match &entry.source {
            ModSource::Modrinth { slug } => match self
                .modrinth
                .project_versions(slug, Some(game_version))
                .await
            {
                Ok(mut versions) => {
                    // Only files flagged *primary* count as the mod itself
                    // (source archives & co are non-primary and excluded).
                    versions.retain(MrVersion::is_primary);
                    versions_from_modrinth(&entry.project_name, slug, &versions)
                }
                Err(err) => {
                    tracing::warn!(
                        slug = %slug,
                        error = %err,
                        "update check: Modrinth version fetch failed"
                    );
                    Vec::new()
                }
            },
            ModSource::CurseForge { id } => {
                let Ok(files) = self
                    .curseforge
                    .project_versions(*id, Some(base_game_version(game_version.trim())))
                    .await
                else {
                    tracing::warn!(id, "update check: CurseForge version fetch failed");
                    return Vec::new();
                };
                // The CurseForge API lists files newest first by *date*
                // and carries one `gameVersion` per file; keep the ones
                // that support the installation's game version (base
                // equivalence for candidate/snapshot versions), then sort
                // by the highest `versionNumber` — that is what
                // "latest" means for the update check.
                let mapped = versions_from_curseforge(&entry.project_name, *id, &files);
                let base = base_game_version(game_version.trim());
                let mut kept: Vec<CatalogVersionFile> = mapped
                    .into_iter()
                    .filter(|vf| {
                        vf.game_versions.iter().any(|vg| {
                            let vg = vg.trim();
                            !vg.is_empty() && (vg == game_version || base_game_version(vg) == base)
                        })
                    })
                    .collect();
                kept.sort_by(|a, b| {
                    cf_version_key(&b.version_number)
                        .cmp(&cf_version_key(&a.version_number))
                        .then_with(|| b.version_number.cmp(&a.version_number))
                });
                kept
            }
            ModSource::Ldtteam { artifact } => self
                .ldtteam
                .updates(artifact, &entry.version_number, game_version)
                .await
                .unwrap_or_else(|err| {
                    tracing::warn!(artifact, error = %err, "update check: LDTTeam failed");
                    Vec::new()
                }),
            ModSource::Local { .. } => Vec::new(),
        }
    }
}

/// Best-effort sort key for a CurseForge `versionNumber` string
/// (free-form, e.g. `"1.21.1-v3.4"` or `"3.4"`): the leading numeric
/// segments compare numerically (so `1.2.10` > `1.2.9`), everything
/// after the first non-numeric segment is ignored. Callers fall back to
/// a plain string comparison on ties.
fn cf_version_key(version_number: &str) -> Vec<u32> {
    let mut key = Vec::new();
    for part in version_number.split(['.', '-', '_']) {
        match part.trim().parse::<u32>() {
            Ok(n) => key.push(n),
            Err(_) if part.trim().is_empty() => {}
            Err(_) => break,
        }
    }
    key
}

/// Check which of the installation's mods have a newer compatible
/// version on their source.
///
/// One report is produced per installed mod (in manifest order):
///
/// - **Modrinth** mods: the project's versions are fetched and the
///   newest *primary* file for the installation's game version is
///   compared with the installed version string;
/// - **CurseForge** mods: the same, when a CurseForge API key is
///   configured in `data_dir`'s settings — **without a key the status is
///   [`UpdateStatus::Unknown`]** ("sources without a key report
///   unknown");
/// - **local** mods (a file from the user's machine): always
///   [`UpdateStatus::Unknown`].
///
/// Run the same logic against a fake source with [`check_outdated_with`]
/// (unit tests).
pub async fn check_outdated(data_dir: &Path, installation: &Installation) -> Vec<OutdatedMod> {
    let settings = Settings::load(data_dir);
    let source = RealLatestVersionSource::from_settings(&settings);
    check_outdated_with(installation, &source).await
}

/// [`check_outdated`] with an explicit [`LatestVersionSource`] (the
/// production one is built from the data dir's settings by
/// [`check_outdated`]).
pub async fn check_outdated_with(
    installation: &Installation,
    source: &dyn LatestVersionSource,
) -> Vec<OutdatedMod> {
    let mut reports = Vec::with_capacity(installation.mods.len());
    for entry in &installation.mods {
        reports.push(check_one_outdated(entry, installation, source).await);
    }
    reports
}

pub(super) async fn check_one_outdated(
    entry: &ModEntry,
    installation: &Installation,
    source: &dyn LatestVersionSource,
) -> OutdatedMod {
    let unknown = || OutdatedMod {
        entry: entry.clone(),
        status: UpdateStatus::Unknown,
        latest_version: None,
        latest_file: None,
    };
    if !source.source_available(entry) {
        return unknown();
    }
    let versions = source
        .latest_versions(entry, &installation.mc_version)
        .await;
    let loader = installation.active_loader();
    match versions.iter().find(|file| file.supports_loader(loader)) {
        Some(latest) => OutdatedMod {
            entry: entry.clone(),
            status: if entry.version_number == latest.version_number {
                UpdateStatus::UpToDate
            } else {
                UpdateStatus::Outdated
            },
            latest_version: Some(latest.version_number.clone()),
            latest_file: Some(latest.clone()),
        },
        None => unknown(),
    }
}

// ---------------------------------------------------------------------------
// Dependency resolution (pure)
// ---------------------------------------------------------------------------

/// The project identity of a mod entry, as used to match dependencies:
/// the Modrinth slug, the CurseForge id (as a string), LDTTeam's name, or `None` for
/// local mods (they have no identity on a database).
pub fn entry_slug(entry: &ModEntry) -> Option<String> {
    match &entry.source {
        ModSource::Modrinth { slug } => Some(slug.clone()),
        ModSource::CurseForge { id } => Some(id.to_string()),
        ModSource::Ldtteam { artifact } => Some(artifact.clone()),
        ModSource::Local { .. } => None,
    }
}

/// The outcome of [`resolve_dependencies`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DependencyResolution {
    /// The slugs to install, in resolution order (the selected mods first,
    /// then their dependencies, level by level). Already-installed slugs
    /// and duplicates are excluded.
    pub to_install: Vec<String>,
    /// Dependency slugs that are already present in the installation
    /// (not installed again).
    pub skipped: Vec<String>,
    /// Dependency slugs that could not be resolved — referenced by a mod's
    /// `dependencies` but no entry for them was provided.
    pub unresolvable: Vec<String>,
}

/// Pure, cycle-safe transitive closure over a mod dependency graph.
///
/// Arguments:
///
/// - `roots`: the mods the user selected, in priority order. Each
///   root's `dependencies` lists the slugs of its required dependencies.
/// - `candidates`: every resolvable entry, by slug — the roots plus the
///   dependencies already fetched (each with its own `dependencies`). A
///   dependency is *resolvable* when it has a key in this map.
/// - `installed`: slugs already present in the installation — those are
///   never installed again (reported in
///   [`DependencyResolution::skipped`]) and not expanded (their own
///   dependencies were already satisfied when they were installed).
/// - `max_depth`: the longest dependency chain to follow, in edges. The
///   roots are at depth 0, so `max_depth = 3` installs the roots plus
///   three levels of dependencies and stops there — runaway chains
///   cannot run away.
///
/// The walk is **cycle-safe** (a slug that has already been visited is
/// never walked again, so `a -> b -> a` terminates) and breadth-first, so
/// a slug's depth is the length of the shortest dependency chain to it —
/// the depth cap cannot exclude a dependency that is reachable within
/// `max_depth` levels. Dependencies without a key in `candidates` are
/// reported in [`DependencyResolution::unresolvable`]. Every output list
/// is deduplicated, preserving first-seen order.
pub fn resolve_dependencies(
    roots: &[ModEntry],
    candidates: &BTreeMap<String, ModEntry>,
    installed: &BTreeSet<String>,
    max_depth: usize,
) -> DependencyResolution {
    let mut to_install: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut unresolvable: Vec<String> = Vec::new();
    let mut visited: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<(String, usize)> = VecDeque::new();

    let remember = |list: &mut Vec<String>, slug: &str| {
        if !list.iter().any(|s| s == slug) {
            list.push(slug.to_string());
        }
    };

    for root in roots {
        let Some(slug) = entry_slug(root) else {
            continue;
        };
        if visited.contains(&slug) {
            continue;
        }
        visited.insert(slug.clone());
        if installed.contains(&slug) {
            remember(&mut skipped, &slug);
            continue; // satisfied by the installation; not expanded
        }
        queue.push_back((slug, 0));
    }

    // Breadth-first walk; a slug is recorded when it is dequeued.
    while let Some((slug, depth)) = queue.pop_front() {
        remember(&mut to_install, &slug);
        let Some(entry) = candidates.get(&slug) else {
            continue;
        };
        if depth >= max_depth {
            continue; // the chain stops here (runaway guard)
        }
        for dep in &entry.dependencies {
            if visited.contains(dep) {
                continue; // cycle or diamond: already handled
            }
            visited.insert(dep.clone());
            if installed.contains(dep) {
                remember(&mut skipped, dep);
                continue; // satisfied by the installation; not expanded
            }
            match candidates.get(dep) {
                Some(_) => queue.push_back((dep.clone(), depth + 1)),
                None => remember(&mut unresolvable, dep),
            }
        }
    }

    DependencyResolution {
        to_install,
        skipped,
        unresolvable,
    }
}

/// The longest required-dependency chain to follow, in edges, from the
/// selected mod (depth 0).
const MAX_DEPENDENCY_DEPTH: usize = 3;

/// What the selected mods need besides themselves.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RequiredMods {
    /// The files to install along with the selection.
    pub files: Vec<CatalogVersionFile>,
    /// Names of those that are installed already.
    pub skipped: Vec<String>,
    /// Names of those without a compatible file.
    pub unresolvable: Vec<String>,
}

/// Find everything `roots` require, directly or through other mods.
/// `installed` mods are never fetched, also when they came from another
/// source, but what a root needs is looked up even when an older build of
/// the root is installed.
pub async fn find_required_mods(
    catalog: &Catalog,
    game_version: Option<&str>,
    roots: &[CatalogVersionFile],
    installed: &[ModEntry],
) -> RequiredMods {
    let slug_of = |entry: &ModEntry| {
        entry_slug(entry).unwrap_or_else(|| normalized_title(&entry.project_name))
    };
    // Title -> slug and slug -> name of every mod seen so far.
    let mut titles: BTreeMap<String, String> = BTreeMap::new();
    let mut names: BTreeMap<String, String> = BTreeMap::new();
    let chosen: Vec<ModEntry> = roots.iter().map(CatalogVersionFile::mod_entry).collect();
    for entry in installed.iter().chain(&chosen) {
        titles.insert(normalized_title(&entry.project_name), slug_of(entry));
        names.insert(slug_of(entry), entry.project_name.clone());
    }
    let root_slugs: BTreeSet<String> = chosen.iter().map(slug_of).collect();
    let installed: BTreeSet<String> = installed.iter().map(slug_of).collect();
    let installed: BTreeSet<String> = installed.difference(&root_slugs).cloned().collect();

    // 1. Breadth-first: fetch the file of every reachable dependency.
    let mut files: BTreeMap<String, CatalogVersionFile> = BTreeMap::new();
    // Dependency as listed (Modrinth: the project id) -> slug.
    let mut slugs: BTreeMap<String, String> = BTreeMap::new();
    let mut visited = root_slugs.clone();
    let mut queue: VecDeque<(CatalogVersionFile, usize)> =
        roots.iter().map(|root| (root.clone(), 0)).collect();
    while let Some((parent, depth)) = queue.pop_front() {
        if depth >= MAX_DEPENDENCY_DEPTH {
            continue;
        }
        for slug in &parent.dependencies {
            if installed.contains(slug) || !visited.insert(slug.clone()) {
                continue; // installed, a cycle or a diamond
            }
            let file = match catalog.dependency_file(&parent, slug, game_version).await {
                Ok(file) => file,
                Err(name) => {
                    tracing::warn!(slug, name, "dependency resolution: no version file found");
                    names.insert(slug.clone(), name);
                    continue;
                }
            };
            let title = normalized_title(&file.project_name);
            let known = titles
                .entry(title)
                .or_insert_with(|| slug_of(&file.mod_entry()))
                .clone();
            names.insert(known.clone(), file.project_name.clone());
            slugs.insert(slug.clone(), known.clone());
            if known != *slug && (installed.contains(&known) || !visited.insert(known.clone())) {
                continue;
            }
            queue.push_back((file.clone(), depth + 1));
            files.insert(known, file);
        }
    }

    // 2. The pure resolver computes the final list over the fetched files.
    let with_dependencies = |file: &CatalogVersionFile| {
        let mut entry = file.mod_entry();
        entry.dependencies = file
            .dependencies
            .iter()
            .map(|listed| slugs.get(listed).unwrap_or(listed).clone())
            .collect();
        entry
    };
    let root_entries: Vec<ModEntry> = roots.iter().map(with_dependencies).collect();
    let candidates: BTreeMap<String, ModEntry> = files
        .values()
        .map(with_dependencies)
        .chain(root_entries.iter().cloned())
        .filter_map(|entry| Some((entry_slug(&entry)?, entry)))
        .collect();
    let resolution =
        resolve_dependencies(&root_entries, &candidates, &installed, MAX_DEPENDENCY_DEPTH);
    let named = |slugs: Vec<String>| -> Vec<String> {
        let name = |slug: String| names.get(&slug).cloned().unwrap_or(slug);
        slugs.into_iter().map(name).collect()
    };
    RequiredMods {
        files: resolution
            .to_install
            .iter()
            .filter(|slug| !root_slugs.contains(*slug))
            .filter_map(|slug| files.get(slug).cloned())
            .collect(),
        skipped: named(resolution.skipped),
        unresolvable: named(resolution.unresolvable),
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Download `url` to `dest` and check its hash. A failure leaves no file.
pub(super) fn fetch_verified(
    url: &str,
    expected_hash: Option<[u8; 64]>,
    dest: &Path,
    downloader: &mut impl FnMut(&str, &Path) -> Result<(), ModInstallError>,
) -> Result<(), ModInstallError> {
    let _ = fs::remove_file(dest); // stale temp from a crashed run
    let checked = downloader(url, dest).and_then(|()| {
        let Some(expected) = expected_hash else {
            return Ok(());
        };
        let actual = compute_sha512(dest)?;
        if actual == expected {
            return Ok(());
        }
        Err(ModInstallError::Sha512Mismatch {
            url: url.to_string(),
            expected: hex_encode(&expected),
            actual: hex_encode(&actual),
        })
    });
    if checked.is_err() {
        let _ = fs::remove_file(dest);
    }
    checked
}

/// Tells the user which required mods have to be added by hand.
pub fn missing_required_note(missing: &[String]) -> String {
    if missing.is_empty() {
        return String::new();
    }
    format!(
        " Required mods that could not be found: {}. The game may not start without them.",
        missing.join(", ")
    )
}

/// The installed mod, with its file in place, that `entry` is a version of.
pub fn installed_copy<'a>(
    data_dir: &Path,
    installation: &'a Installation,
    entry: &ModEntry,
) -> Option<&'a ModEntry> {
    let mods_dir = installation.dir(data_dir).join("mods");
    let slug = entry_slug(entry);
    installation.mods.iter().find(|installed| {
        let same_project = slug.is_some() && entry_slug(installed) == slug
            || installed
                .project_name
                .eq_ignore_ascii_case(&entry.project_name);
        same_project && mods_dir.join(&installed.file).is_file()
    })
}

/// Reject file names that are not a safe single path component.
fn validate_mod_file_name(file: &str) -> Result<(), ModInstallError> {
    if file.is_empty() {
        return Err(invalid_mod_file(file, "must not be empty"));
    }
    if file.len() > 255 {
        return Err(invalid_mod_file(
            file,
            "longer than 255 characters (file system limit)",
        ));
    }
    if file == "." || file == ".." {
        return Err(invalid_mod_file(file, "is a reserved path"));
    }
    if file.contains(['/', '\\', '\0']) {
        return Err(invalid_mod_file(file, "must not contain path separators"));
    }
    Ok(())
}

fn invalid_mod_file(file: &str, reason: &str) -> ModInstallError {
    ModInstallError::InvalidModFile {
        file: file.to_string(),
        reason: reason.to_string(),
    }
}

/// `requested`, or the first free `stem-N.ext` (N = 2, 3, ...) that is used
/// neither by a manifest entry nor by a file on disk.
fn free_mod_file_name(installation: &Installation, requested: &str, mods_dir: &Path) -> String {
    if !name_taken(requested, installation, mods_dir) {
        return requested.to_string();
    }
    next_free_file_name(requested, |candidate| {
        name_taken(candidate, installation, mods_dir)
    })
}

/// [`free_mod_file_name`] for the `resourcepacks/` directory.
fn free_pack_file_name(installation: &Installation, requested: &str, packs_dir: &Path) -> String {
    if !pack_name_taken(requested, installation, packs_dir) {
        return requested.to_string();
    }
    next_free_file_name(requested, |candidate| {
        pack_name_taken(candidate, installation, packs_dir)
    })
}

fn pack_name_taken(name: &str, installation: &Installation, packs_dir: &Path) -> bool {
    installation.resourcepacks.iter().any(|p| p.file == name) || packs_dir.join(name).exists()
}

/// Shared `stem-N.ext` collision-suffix loop for the add_mod/add_pack
/// rename policy.
fn next_free_file_name(requested: &str, mut is_taken: impl FnMut(&str) -> bool) -> String {
    let path = Path::new(requested);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(requested);
    let ext = path.extension().and_then(|e| e.to_str());
    let mut n = 2u32;
    loop {
        let candidate = match ext {
            Some(ext) => format!("{stem}-{n}.{ext}"),
            None => format!("{stem}-{n}"),
        };
        if !is_taken(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

fn name_taken(name: &str, installation: &Installation, mods_dir: &Path) -> bool {
    installation.mods.iter().any(|m| m.file == name) || mods_dir.join(name).exists()
}

/// sha512 digest of a file, streamed in chunks.
fn compute_sha512(path: &Path) -> Result<[u8; 64], ModInstallError> {
    let mut file = fs::File::open(path)?;
    let mut digest = Sha512::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
    }
    let bytes: [u8; 64] = digest.finalize().to_vec().try_into().map_err(|_| {
        InstallationError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "sha512 digest is 64 bytes",
        ))
    })?;
    Ok(bytes)
}

/// Lowercase hex encoding.
fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

// ---------------------------------------------------------------------------
// Tests (offline: fake downloaders + temp dirs)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::installation::{
        create_installation, installations_root, ModSource, PackEntry,
    };
    use crate::mods::catalog::{CatalogHit, CatalogKind, CatalogSource, LinkedProject};
    use crate::mods::link::{LinkKind, LinkSite, ProjectLink};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    /// A fresh, unique, empty data dir (with the installations root).
    fn temp_data_dir() -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let thread = std::thread::current().id();
        let dir = std::env::temp_dir().join(format!(
            "mc-manager-mod-install-test-{}-{:?}-{n}",
            std::process::id(),
            thread
        ));
        fs::create_dir_all(installations_root(&dir)).unwrap();
        dir
    }

    fn cleanup(dir: &Path) {
        let _ = fs::remove_dir_all(dir);
    }

    fn mods_dir(data: &Path, name: &str) -> PathBuf {
        installation_dir(data, name).join("mods")
    }

    fn modrinth_sodium(version: &str, file: &str) -> ModEntry {
        ModEntry {
            source: ModSource::Modrinth {
                slug: "sodium".into(),
            },
            project_name: "Sodium".into(),
            version_number: version.into(),
            file: file.into(),
            dependencies: Vec::new(),
            added_at: 1_700_000_000,
        }
    }

    fn curseforge_sodium(file: &str) -> ModEntry {
        ModEntry {
            source: ModSource::CurseForge { id: 238624 },
            project_name: "Sodium".into(),
            version_number: "0.6.0".into(),
            file: file.into(),
            dependencies: Vec::new(),
            added_at: 1_700_000_000,
        }
    }

    /// A fake downloader serving in-memory bytes; records the URLs it was
    /// called with.
    #[derive(Default)]
    struct FakeStore {
        files: HashMap<String, Vec<u8>>,
        calls: Vec<String>,
    }

    impl FakeStore {
        fn with(&mut self, url: &str, bytes: &[u8]) -> &mut Self {
            self.files.insert(url.to_string(), bytes.to_vec());
            self
        }
    }

    impl ModDownloader for FakeStore {
        fn download(&mut self, url: &str, dest: &Path) -> Result<(), ModInstallError> {
            self.calls.push(url.to_string());
            match self.files.get(url) {
                Some(bytes) => fs::write(dest, bytes).map_err(ModInstallError::Io),
                None => Err(ModInstallError::DownloadFailed {
                    url: url.to_string(),
                    message: "no such file in the fake store".into(),
                }),
            }
        }
    }

    fn sha512_of(data: &[u8]) -> [u8; 64] {
        Sha512::digest(data).to_vec().try_into().unwrap()
    }

    /// Borrow the fake store as a downloader closure for [`add_mod`].
    fn dl<'a>(
        store: &'a mut FakeStore,
    ) -> impl FnMut(&str, &Path) -> Result<(), ModInstallError> + 'a {
        move |url, dest| store.download(url, dest)
    }

    #[test]
    fn add_creates_file_and_entry() {
        let dir = temp_data_dir();
        create_installation(&dir, "test", "1.21.11", false).unwrap();

        let mut store = FakeStore::default();
        store.with("https://cdn.example/sodium-0.6.0.jar", b"mod-bytes-v1");
        let result = add_mod(
            &dir,
            "test",
            modrinth_sodium("0.6.0", "sodium-0.6.0.jar"),
            "https://cdn.example/sodium-0.6.0.jar",
            None,
            dl(&mut store),
        )
        .unwrap();

        assert!(!result.upgraded);
        assert!(result.warnings.is_empty());
        assert_eq!(result.entry.file, "sodium-0.6.0.jar");
        assert_eq!(
            fs::read(mods_dir(&dir, "test").join("sodium-0.6.0.jar")).unwrap(),
            b"mod-bytes-v1"
        );
        assert_eq!(
            store.calls,
            vec!["https://cdn.example/sodium-0.6.0.jar".to_string()]
        );

        let inst = load_installation(&dir, "test").unwrap();
        assert_eq!(inst.mods.len(), 1);
        assert_eq!(inst.mods[0].project_name, "Sodium");
        assert_eq!(inst.mods[0].version_number, "0.6.0");
        assert_eq!(
            inst.mods[0].source,
            ModSource::Modrinth {
                slug: "sodium".into()
            }
        );
        assert!(inst.mods[0].added_at > 0);
        assert!(inst.updated_at >= inst.created_at);
        cleanup(&dir);
    }

    #[test]
    fn readd_same_source_upgrades_in_place() {
        let dir = temp_data_dir();
        create_installation(&dir, "test", "1.21.11", false).unwrap();

        let mut store = FakeStore::default();
        store
            .with("https://cdn.example/v1", b"v1")
            .with("https://cdn.example/v2", b"v2");

        let first = add_mod(
            &dir,
            "test",
            modrinth_sodium("0.6.0", "sodium.jar"),
            "https://cdn.example/v1",
            None,
            dl(&mut store),
        )
        .unwrap();
        assert!(!first.upgraded);
        let added_at_before = first.entry.added_at;

        let second = add_mod(
            &dir,
            "test",
            modrinth_sodium("0.7.0", "sodium.jar"),
            "https://cdn.example/v2",
            None,
            dl(&mut store),
        )
        .unwrap();
        assert!(second.upgraded);
        assert!(second.warnings.is_empty());
        assert_eq!(second.entry.version_number, "0.7.0");
        // added_at is preserved across an in-place upgrade.
        assert_eq!(second.entry.added_at, added_at_before);
        assert_eq!(
            fs::read(mods_dir(&dir, "test").join("sodium.jar")).unwrap(),
            b"v2"
        );

        let inst = load_installation(&dir, "test").unwrap();
        assert_eq!(inst.mods.len(), 1);
        assert_eq!(inst.mods[0].version_number, "0.7.0");
        assert_eq!(inst.mods[0].file, "sodium.jar");
        cleanup(&dir);
    }

    #[test]
    fn collision_from_other_source_renames_with_warning() {
        let dir = temp_data_dir();
        create_installation(&dir, "test", "1.21.11", false).unwrap();

        let mut store = FakeStore::default();
        store
            .with("https://cdn.example/mr", b"modrinth-bytes")
            .with("https://cdn.example/cf", b"curseforge-bytes")
            .with("https://cdn.example/loc", b"local-bytes");

        add_mod(
            &dir,
            "test",
            modrinth_sodium("0.6.0", "sodium-0.6.0.jar"),
            "https://cdn.example/mr",
            None,
            dl(&mut store),
        )
        .unwrap();

        let second = add_mod(
            &dir,
            "test",
            curseforge_sodium("sodium-0.6.0.jar"),
            "https://cdn.example/cf",
            None,
            dl(&mut store),
        )
        .unwrap();
        assert!(!second.upgraded);
        assert_eq!(second.entry.file, "sodium-0.6.0-2.jar");
        assert_eq!(second.warnings.len(), 1);
        assert!(
            second.warnings[0].contains("sodium-0.6.0-2.jar"),
            "{}",
            second.warnings[0]
        );
        assert!(
            second.warnings[0].contains("modrinth:sodium"),
            "{}",
            second.warnings[0]
        );

        // A third source colliding with the same name goes to -3.
        let local = ModEntry {
            source: ModSource::Local {
                original_path: r"C:\mods\sodium-0.6.0.jar".into(),
            },
            project_name: "Sodium".into(),
            version_number: "0.6.0".into(),
            file: "sodium-0.6.0.jar".into(),
            dependencies: Vec::new(),
            added_at: 1,
        };
        let third = add_mod(
            &dir,
            "test",
            local,
            "https://cdn.example/loc",
            None,
            dl(&mut store),
        )
        .unwrap();
        assert_eq!(third.entry.file, "sodium-0.6.0-3.jar");

        let base = mods_dir(&dir, "test");
        assert_eq!(
            fs::read(base.join("sodium-0.6.0.jar")).unwrap(),
            b"modrinth-bytes"
        );
        assert_eq!(
            fs::read(base.join("sodium-0.6.0-2.jar")).unwrap(),
            b"curseforge-bytes"
        );
        assert_eq!(
            fs::read(base.join("sodium-0.6.0-3.jar")).unwrap(),
            b"local-bytes"
        );

        let inst = load_installation(&dir, "test").unwrap();
        assert_eq!(inst.mods.len(), 3);
        assert_eq!(inst.mods[0].file, "sodium-0.6.0.jar");
        assert_eq!(inst.mods[1].file, "sodium-0.6.0-2.jar");
        assert_eq!(inst.mods[2].file, "sodium-0.6.0-3.jar");
        cleanup(&dir);
    }

    #[test]
    fn sha512_is_verified_when_provided() {
        let dir = temp_data_dir();
        create_installation(&dir, "hash", "1.21.11", false).unwrap();
        let bytes = b"precious mod bytes";

        let mut store = FakeStore::default();
        store.with("https://cdn.example/h", bytes);
        let result = add_mod(
            &dir,
            "hash",
            modrinth_sodium("0.6.0", "sodium.jar"),
            "https://cdn.example/h",
            Some(sha512_of(bytes)),
            dl(&mut store),
        )
        .unwrap();
        assert!(!result.upgraded);
        assert_eq!(
            fs::read(mods_dir(&dir, "hash").join("sodium.jar")).unwrap(),
            bytes
        );
        cleanup(&dir);
    }

    #[test]
    fn sha512_mismatch_is_rejected_without_side_effects() {
        let dir = temp_data_dir();
        create_installation(&dir, "hash", "1.21.11", false).unwrap();
        let bytes = b"corrupted mod bytes";
        let expected = sha512_of(b"something else");

        let mut store = FakeStore::default();
        store.with("https://cdn.example/h", bytes);
        let err = add_mod(
            &dir,
            "hash",
            modrinth_sodium("0.6.0", "sodium.jar"),
            "https://cdn.example/h",
            Some(expected),
            dl(&mut store),
        )
        .unwrap_err();
        match err {
            ModInstallError::Sha512Mismatch {
                expected: got_expected,
                actual,
                ..
            } => {
                assert_eq!(got_expected, hex_encode(&expected));
                assert_eq!(actual, hex_encode(&sha512_of(bytes)));
            }
            other => panic!("expected Sha512Mismatch, got {other:?}"),
        }

        // No file, no temp file, no manifest entry — and the manifest is
        // still a valid document.
        assert!(!mods_dir(&dir, "hash").join("sodium.jar").exists());
        assert!(!mods_dir(&dir, "hash").join("sodium.jar.part").exists());
        let inst = load_installation(&dir, "hash").unwrap();
        assert!(inst.mods.is_empty());
        cleanup(&dir);
    }

    #[test]
    fn upgrade_with_bad_hash_keeps_old_file_and_entry() {
        let dir = temp_data_dir();
        create_installation(&dir, "up", "1.21.11", false).unwrap();
        let old = b"old mod";
        let new = b"bad new mod";

        let mut store = FakeStore::default();
        store
            .with("https://cdn.example/old", old)
            .with("https://cdn.example/new", new);
        add_mod(
            &dir,
            "up",
            modrinth_sodium("0.6.0", "sodium.jar"),
            "https://cdn.example/old",
            None,
            dl(&mut store),
        )
        .unwrap();

        let err = add_mod(
            &dir,
            "up",
            modrinth_sodium("0.7.0", "sodium.jar"),
            "https://cdn.example/new",
            Some(sha512_of(b"not this")),
            dl(&mut store),
        )
        .unwrap_err();
        assert!(matches!(err, ModInstallError::Sha512Mismatch { .. }));

        // The failed upgrade must not have touched the working install.
        assert_eq!(
            fs::read(mods_dir(&dir, "up").join("sodium.jar")).unwrap(),
            old
        );
        assert!(!mods_dir(&dir, "up").join("sodium.jar.part").exists());
        let inst = load_installation(&dir, "up").unwrap();
        assert_eq!(inst.mods.len(), 1);
        assert_eq!(inst.mods[0].version_number, "0.6.0");
        cleanup(&dir);
    }

    #[test]
    fn remove_deletes_file_and_entry() {
        let dir = temp_data_dir();
        create_installation(&dir, "test", "1.21.11", false).unwrap();
        let mut store = FakeStore::default();
        store.with("https://cdn.example/s", b"sodium");
        add_mod(
            &dir,
            "test",
            modrinth_sodium("0.6.0", "sodium.jar"),
            "https://cdn.example/s",
            None,
            dl(&mut store),
        )
        .unwrap();

        // Force an old updated_at so the bump caused by the save is
        // observable.
        let mut inst = load_installation(&dir, "test").unwrap();
        inst.updated_at = 1_000;
        save_installation(&dir, &mut inst).unwrap();

        let removed = remove_mod(&dir, "test", "Sodium").unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].file, "sodium.jar");
        assert!(!mods_dir(&dir, "test").join("sodium.jar").exists());

        let inst = load_installation(&dir, "test").unwrap();
        assert!(inst.mods.is_empty());
        assert!(inst.updated_at > 1_000);

        match remove_mod(&dir, "test", "Sodium") {
            Err(ModInstallError::ModNotFound {
                installation,
                project_name,
            }) => {
                assert_eq!(installation, "test");
                assert_eq!(project_name, "Sodium");
            }
            other => panic!("expected ModNotFound, got {other:?}"),
        }
        match remove_mod(&dir, "nope", "Sodium") {
            Err(ModInstallError::Installation(InstallationError::NotFound(name))) => {
                assert_eq!(name, "nope")
            }
            other => panic!("expected NotFound, got {other:?}"),
        }
        cleanup(&dir);
    }

    #[test]
    fn remove_same_project_name_removes_all_matches() {
        let dir = temp_data_dir();
        create_installation(&dir, "test", "1.21.11", false).unwrap();

        let mut store = FakeStore::default();
        store
            .with("https://cdn.example/mr", b"mr")
            .with("https://cdn.example/cf", b"cf");
        add_mod(
            &dir,
            "test",
            modrinth_sodium("0.6.0", "sodium.jar"),
            "https://cdn.example/mr",
            None,
            dl(&mut store),
        )
        .unwrap();
        add_mod(
            &dir,
            "test",
            curseforge_sodium("sodium-0.6.0.jar"),
            "https://cdn.example/cf",
            None,
            dl(&mut store),
        )
        .unwrap();

        let removed = remove_mod(&dir, "test", "Sodium").unwrap();
        assert_eq!(removed.len(), 2);
        assert!(!mods_dir(&dir, "test").join("sodium.jar").exists());
        assert!(!mods_dir(&dir, "test").join("sodium-0.6.0-2.jar").exists());
        assert!(load_installation(&dir, "test").unwrap().mods.is_empty());
        cleanup(&dir);
    }

    #[test]
    fn list_mods_with_compatibility_note() {
        let dir = temp_data_dir();
        create_installation(&dir, "test", "1.21.11", false).unwrap();

        let mut store = FakeStore::default();
        store
            .with("https://cdn.example/a", b"aa")
            .with("https://cdn.example/b", b"bb");
        add_mod(
            &dir,
            "test",
            modrinth_sodium("0.6.0", "a.jar"),
            "https://cdn.example/a",
            None,
            dl(&mut store),
        )
        .unwrap();
        add_mod(
            &dir,
            "test",
            curseforge_sodium("b.jar"),
            "https://cdn.example/b",
            None,
            dl(&mut store),
        )
        .unwrap();

        let mods = list_mods(&dir, "test").unwrap();
        assert_eq!(mods.len(), 2);
        assert!(mods
            .iter()
            .all(|m| !m.file_missing && m.compatibility_note.is_none()));
        assert!(mods[0].path.ends_with("a.jar"));

        // Delete one file on disk → the compatibility note appears.
        fs::remove_file(mods_dir(&dir, "test").join("a.jar")).unwrap();
        let mods = list_mods(&dir, "test").unwrap();
        let broken = mods.iter().find(|m| m.entry.file == "a.jar").unwrap();
        assert!(broken.file_missing);
        assert!(broken.compatibility_note.is_some());
        assert!(broken
            .compatibility_note
            .as_ref()
            .unwrap()
            .contains("a.jar"));
        let fine = mods.iter().find(|m| m.entry.file == "b.jar").unwrap();
        assert!(!fine.file_missing);
        assert!(fine.compatibility_note.is_none());

        match list_mods(&dir, "ghost") {
            Err(ModInstallError::Installation(InstallationError::NotFound(name))) => {
                assert_eq!(name, "ghost")
            }
            other => panic!("expected NotFound, got {other:?}"),
        }
        cleanup(&dir);
    }

    #[test]
    fn failed_add_leaves_valid_manifest_and_no_leftovers() {
        let dir = temp_data_dir();
        create_installation(&dir, "test", "1.21.11", false).unwrap();

        let mut store = FakeStore::default();
        store.with("https://cdn.example/ok", b"good");
        add_mod(
            &dir,
            "test",
            modrinth_sodium("0.6.0", "ok.jar"),
            "https://cdn.example/ok",
            None,
            dl(&mut store),
        )
        .unwrap();

        // A downloader that writes a partial file and then fails: the
        // service must clean up the temp file.
        let err = add_mod(
            &dir,
            "test",
            modrinth_sodium("0.7.0", "bad.jar"),
            "https://cdn.example/fail",
            None,
            |url, dest| {
                fs::write(dest, b"partial").ok();
                Err(ModInstallError::DownloadFailed {
                    url: url.to_string(),
                    message: "boom".into(),
                })
            },
        )
        .unwrap_err();
        assert!(matches!(err, ModInstallError::DownloadFailed { .. }));

        // The manifest is still a valid, readable document with only the
        // good mod, and no temp files are left anywhere in the
        // installation.
        let inst = load_installation(&dir, "test").unwrap();
        assert_eq!(inst.mods.len(), 1);
        assert_eq!(inst.mods[0].file, "ok.jar");
        let inst_dir = installation_dir(&dir, "test");
        let leftovers: Vec<String> = walkdir::WalkDir::new(&inst_dir)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".part") || n.contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
        cleanup(&dir);
    }

    #[test]
    fn add_rejects_unsafe_file_names() {
        let dir = temp_data_dir();
        create_installation(&dir, "test", "1.21.11", false).unwrap();
        for bad in ["", "a/b.jar", "a\\b.jar", ".", ".."] {
            let err = add_mod(
                &dir,
                "test",
                modrinth_sodium("0.6.0", bad),
                "https://cdn.example/x",
                None,
                |_, _| Ok(()),
            )
            .unwrap_err();
            assert!(
                matches!(err, ModInstallError::InvalidModFile { .. }),
                "{bad}"
            );
        }
        assert!(load_installation(&dir, "test").unwrap().mods.is_empty());
        assert!(mods_dir(&dir, "test").read_dir().unwrap().next().is_none());
        cleanup(&dir);
    }

    #[test]
    fn add_overwrites_orphan_file_on_disk() {
        let dir = temp_data_dir();
        create_installation(&dir, "test", "1.21.11", false).unwrap();
        fs::write(mods_dir(&dir, "test").join("orphan.jar"), b"stale").unwrap();

        let mut store = FakeStore::default();
        store.with("https://cdn.example/o", b"fresh");
        let result = add_mod(
            &dir,
            "test",
            modrinth_sodium("0.6.0", "orphan.jar"),
            "https://cdn.example/o",
            None,
            dl(&mut store),
        )
        .unwrap();
        assert!(!result.upgraded);
        assert!(result.warnings.is_empty());
        assert_eq!(
            fs::read(mods_dir(&dir, "test").join("orphan.jar")).unwrap(),
            b"fresh"
        );
        assert_eq!(load_installation(&dir, "test").unwrap().mods.len(), 1);
        cleanup(&dir);
    }

    #[test]
    fn upgrade_recovers_missing_file() {
        let dir = temp_data_dir();
        create_installation(&dir, "test", "1.21.11", false).unwrap();

        let mut store = FakeStore::default();
        store
            .with("https://cdn.example/v1", b"v1")
            .with("https://cdn.example/v2", b"v2");
        add_mod(
            &dir,
            "test",
            modrinth_sodium("0.6.0", "sodium.jar"),
            "https://cdn.example/v1",
            None,
            dl(&mut store),
        )
        .unwrap();
        fs::remove_file(mods_dir(&dir, "test").join("sodium.jar")).unwrap();

        let result = add_mod(
            &dir,
            "test",
            modrinth_sodium("0.7.0", "sodium.jar"),
            "https://cdn.example/v2",
            None,
            dl(&mut store),
        )
        .unwrap();
        assert!(result.upgraded);
        assert!(result.warnings.is_empty());
        assert_eq!(
            fs::read(mods_dir(&dir, "test").join("sodium.jar")).unwrap(),
            b"v2"
        );
        assert_eq!(load_installation(&dir, "test").unwrap().mods.len(), 1);
        cleanup(&dir);
    }

    #[test]
    fn add_missing_installation_is_not_found() {
        let dir = temp_data_dir();
        let err = add_mod(
            &dir,
            "ghost",
            modrinth_sodium("0.6.0", "sodium.jar"),
            "https://cdn.example/x",
            None,
            |_, _| Ok(()),
        )
        .unwrap_err();
        match err {
            ModInstallError::Installation(InstallationError::NotFound(name)) => {
                assert_eq!(name, "ghost")
            }
            other => panic!("expected NotFound, got {other:?}"),
        }
        cleanup(&dir);
    }

    #[test]
    fn add_mod_with_downloader_trait_object_works() {
        let dir = temp_data_dir();
        create_installation(&dir, "test", "1.21.11", false).unwrap();

        let mut store = FakeStore::default();
        store.with("https://cdn.example/t", b"trait-bytes");
        let result = add_mod_with_downloader(
            &dir,
            "test",
            modrinth_sodium("0.6.0", "t.jar"),
            "https://cdn.example/t",
            None,
            &mut store,
        )
        .unwrap();
        assert!(!result.upgraded);
        assert!(result.warnings.is_empty());
        assert_eq!(
            fs::read(mods_dir(&dir, "test").join("t.jar")).unwrap(),
            b"trait-bytes"
        );
        assert_eq!(
            load_installation(&dir, "test").unwrap().mods[0].file,
            "t.jar"
        );

        // Another version would be a second file of the same mod.
        let newer = modrinth_sodium("0.7.0", "t-2.jar");
        let url = "https://cdn.example/t";
        let err = add_mod_with_downloader(&dir, "test", newer, url, None, &mut store);
        assert!(matches!(err, Err(ModInstallError::AlreadyInstalled { .. })));
        assert_eq!(fs::read_dir(mods_dir(&dir, "test")).unwrap().count(), 1);
        cleanup(&dir);
    }

    /// A one-shot mock HTTP server: first response 200 with a body, second
    /// 404. Proves the real downloader works end to end (no public network).
    #[test]
    fn http_downloader_fetches_and_reports_http_errors() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let body = b"http mod bytes";

        let server = std::thread::spawn(move || {
            use std::io::{Read, Write};
            let mut first = true;
            for stream in listener.incoming().take(2) {
                let mut stream = stream.unwrap();
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf); // drain the request head
                let (head, payload) = if first {
                    first = false;
                    (
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        ),
                        body.to_vec(),
                    )
                } else {
                    (
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_string(),
                        Vec::new(),
                    )
                };
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&payload);
            }
        });

        let mut dl = HttpModDownloader::new().unwrap();
        let dest = std::env::temp_dir().join(format!(
            "mc-manager-http-dl-{}-{:?}.bin",
            std::process::id(),
            std::thread::current().id()
        ));
        let url = format!("http://{addr}/mod.jar");

        dl.download(&url, &dest).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), body);
        let _ = fs::remove_file(&dest);

        match dl.download(&url, &dest) {
            Err(ModInstallError::DownloadFailed { message, .. }) => {
                assert!(message.contains("404"), "{message}");
            }
            other => panic!("expected DownloadFailed for 404, got {other:?}"),
        }
        server.join().unwrap();
    }

    // -- add_pack ---------------------------------------------------------

    fn packs_dir(data: &Path, name: &str) -> PathBuf {
        installation_dir(data, name).join("resourcepacks")
    }

    fn modrinth_pack(file: &str) -> PackEntry {
        PackEntry {
            name: "Faithful Pack".into(),
            source: ModSource::Modrinth {
                slug: "faithful".into(),
            },
            file: file.into(),
            added_at: 1_700_000_000,
            enabled: true,
        }
    }

    fn curseforge_pack(name: &str, file: &str) -> PackEntry {
        PackEntry {
            name: name.into(),
            source: ModSource::CurseForge { id: 905345 },
            file: file.into(),
            added_at: 1_700_000_000,
            enabled: true,
        }
    }

    #[test]
    fn add_pack_writes_file_and_manifest_entry() {
        let dir = temp_data_dir();
        create_installation(&dir, "P", "1.21.11", false).unwrap();

        let mut store = FakeStore::default();
        store.with("http://cdn/pack.zip", b"pack-bytes");
        let result = add_pack(
            &dir,
            "P",
            modrinth_pack("faithful.zip"),
            "http://cdn/pack.zip",
            None,
            |url, dest| store.download(url, dest),
        )
        .unwrap();
        assert!(!result.upgraded);
        assert!(result.warnings.is_empty());
        assert_eq!(result.entry.file, "faithful.zip");
        assert!(result.entry.added_at > 0);

        let file = packs_dir(&dir, "P").join("faithful.zip");
        assert_eq!(fs::read(&file).unwrap(), b"pack-bytes");
        let inst = load_installation(&dir, "P").unwrap();
        assert_eq!(inst.resourcepacks.len(), 1);
        assert_eq!(inst.resourcepacks[0].name, "Faithful Pack");
        // A freshly selected pack is recorded as enabled at launch.
        assert!(inst.resourcepacks[0].enabled);
        assert_eq!(inst.enabled_resourcepacks().len(), 1);
        assert!(inst.mods.is_empty(), "packs must not touch mods");
        cleanup(&dir);
    }

    #[test]
    fn add_pack_upgrade_preserves_existing_enabled_state() {
        let dir = temp_data_dir();
        create_installation(&dir, "P", "1.21.11", false).unwrap();
        add_pack(
            &dir,
            "P",
            modrinth_pack("faithful.zip"),
            "http://cdn/pack.zip",
            None,
            |_url, dest| fs::write(dest, b"v1").map_err(ModInstallError::Io),
        )
        .unwrap();
        // The user disabled the pack (launch configuration).
        let mut inst = load_installation(&dir, "P").unwrap();
        inst.resourcepacks[0].enabled = false;
        save_installation(&dir, &mut inst).unwrap();

        // Re-adding the same pack upgrades it in place but must keep the
        // pack disabled.
        let result = add_pack(
            &dir,
            "P",
            modrinth_pack("faithful.zip"),
            "http://cdn/pack.zip",
            None,
            |_url, dest| fs::write(dest, b"v2").map_err(ModInstallError::Io),
        )
        .unwrap();
        assert!(result.upgraded);
        assert!(!result.entry.enabled, "upgrade keeps the disabled state");
        let inst = load_installation(&dir, "P").unwrap();
        assert_eq!(inst.resourcepacks.len(), 1);
        assert!(!inst.resourcepacks[0].enabled);
        assert!(inst.enabled_resourcepacks().is_empty());
        cleanup(&dir);
    }

    #[test]
    fn add_pack_upgrades_in_place_and_renames_cross_source_collisions() {
        let dir = temp_data_dir();
        create_installation(&dir, "P", "1.21.11", false).unwrap();
        add_pack(
            &dir,
            "P",
            modrinth_pack("faithful.zip"),
            "http://cdn/pack.zip",
            None,
            |_url, dest| fs::write(dest, b"v1").map_err(ModInstallError::Io),
        )
        .unwrap();
        let original_added_at = load_installation(&dir, "P").unwrap().resourcepacks[0].added_at;

        // Same source + same file: in-place upgrade, added_at preserved.
        let result = add_pack(
            &dir,
            "P",
            modrinth_pack("faithful.zip"),
            "http://cdn/pack.zip",
            None,
            |_url, dest| fs::write(dest, b"v2").map_err(ModInstallError::Io),
        )
        .unwrap();
        assert!(result.upgraded);
        assert_eq!(result.entry.added_at, original_added_at);
        let inst = load_installation(&dir, "P").unwrap();
        assert_eq!(inst.resourcepacks.len(), 1, "no duplicate entry");
        assert_eq!(
            fs::read(packs_dir(&dir, "P").join("faithful.zip")).unwrap(),
            b"v2"
        );

        // Different source + same file: renamed with a warning.
        let cf_pack = curseforge_pack("Faithful Pack", "faithful.zip");
        let result = add_pack(
            &dir,
            "P",
            cf_pack,
            "http://cdn/cf-pack.zip",
            None,
            |_url, dest| fs::write(dest, b"cf-bytes").map_err(ModInstallError::Io),
        )
        .unwrap();
        assert_eq!(result.entry.file, "faithful-2.zip");
        assert_eq!(result.warnings.len(), 1);
        assert!(result.warnings[0].contains("faithful-2.zip"));
        let inst = load_installation(&dir, "P").unwrap();
        assert_eq!(inst.resourcepacks.len(), 2);
        assert!(packs_dir(&dir, "P").join("faithful-2.zip").is_file());
        cleanup(&dir);
    }

    #[test]
    fn add_pack_hash_mismatch_leaves_no_side_effects() {
        let dir = temp_data_dir();
        create_installation(&dir, "P", "1.21.11", false).unwrap();
        let before = load_installation(&dir, "P").unwrap().updated_at;

        let result = add_pack(
            &dir,
            "P",
            modrinth_pack("pack.zip"),
            "http://cdn/pack.zip",
            Some([0xabu8; 64]),
            |_url, dest| fs::write(dest, b"different").map_err(ModInstallError::Io),
        );
        assert!(matches!(
            result,
            Err(ModInstallError::Sha512Mismatch { .. })
        ));

        assert!(!packs_dir(&dir, "P").join("pack.zip").exists());
        assert!(!packs_dir(&dir, "P").join("pack.zip.part").exists());
        let inst = load_installation(&dir, "P").unwrap();
        assert!(inst.resourcepacks.is_empty(), "manifest untouched");
        assert_eq!(inst.updated_at, before, "updated_at untouched");
        cleanup(&dir);
    }

    #[test]
    fn remove_pack_deletes_file_and_entry() {
        let dir = temp_data_dir();
        create_installation(&dir, "P", "1.21.11", false).unwrap();
        let mut store = FakeStore::default();
        store.with("http://cdn/pack.zip", b"pack-bytes");
        add_pack(
            &dir,
            "P",
            modrinth_pack("faithful.zip"),
            "http://cdn/pack.zip",
            None,
            |url, dest| store.download(url, dest),
        )
        .unwrap();

        // Force an old updated_at so the bump caused by the save is
        // observable.
        let mut inst = load_installation(&dir, "P").unwrap();
        inst.updated_at = 1_000;
        save_installation(&dir, &mut inst).unwrap();

        let removed = remove_pack(&dir, "P", "Faithful Pack").unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].file, "faithful.zip");
        assert!(!packs_dir(&dir, "P").join("faithful.zip").exists());

        let inst = load_installation(&dir, "P").unwrap();
        assert!(inst.resourcepacks.is_empty());
        assert!(inst.updated_at > 1_000);

        // Removing the same name again is a typed error.
        match remove_pack(&dir, "P", "Faithful Pack") {
            Err(ModInstallError::PackNotFound {
                installation,
                pack_name,
            }) => {
                assert_eq!(installation, "P");
                assert_eq!(pack_name, "Faithful Pack");
            }
            other => panic!("expected PackNotFound, got {other:?}"),
        }
        // A missing installation is a typed error too.
        match remove_pack(&dir, "nope", "Faithful Pack") {
            Err(ModInstallError::Installation(InstallationError::NotFound(name))) => {
                assert_eq!(name, "nope")
            }
            other => panic!("expected NotFound, got {other:?}"),
        }
        cleanup(&dir);
    }

    #[test]
    fn remove_pack_same_name_removes_all_matches_and_leaves_mods_alone() {
        let dir = temp_data_dir();
        create_installation(&dir, "P", "1.21.11", false).unwrap();

        // A mod that happens to share the pack's display name must survive.
        let mut store = FakeStore::default();
        store
            .with("http://cdn/pack.zip", b"pack-bytes")
            .with("http://cdn/cf-pack.zip", b"cf-bytes")
            .with("http://cdn/mod.jar", b"mod-bytes");
        add_pack(
            &dir,
            "P",
            modrinth_pack("faithful.zip"),
            "http://cdn/pack.zip",
            None,
            |url, dest| store.download(url, dest),
        )
        .unwrap();
        add_pack(
            &dir,
            "P",
            curseforge_pack("Faithful Pack", "faithful.zip"),
            "http://cdn/cf-pack.zip",
            None,
            |url, dest| store.download(url, dest),
        )
        .unwrap();
        add_mod(
            &dir,
            "P",
            modrinth_sodium("0.6.0", "sodium.jar"),
            "http://cdn/mod.jar",
            None,
            dl(&mut store),
        )
        .unwrap();
        assert_eq!(load_installation(&dir, "P").unwrap().resourcepacks.len(), 2);
        assert_eq!(load_installation(&dir, "P").unwrap().mods.len(), 1);

        let removed = remove_pack(&dir, "P", "Faithful Pack").unwrap();
        assert_eq!(removed.len(), 2, "both sources with that name are removed");
        assert!(!packs_dir(&dir, "P").join("faithful.zip").exists());
        assert!(!packs_dir(&dir, "P").join("faithful-2.zip").exists());

        let inst = load_installation(&dir, "P").unwrap();
        assert!(inst.resourcepacks.is_empty());
        assert_eq!(inst.mods.len(), 1, "remove_pack must not touch mods");
        assert_eq!(inst.mods[0].file, "sodium.jar");
        assert!(mods_dir(&dir, "P").join("sodium.jar").is_file());
        cleanup(&dir);
    }

    #[test]
    fn remove_pack_trims_the_name_and_reports_what_is_gone() {
        let dir = temp_data_dir();
        create_installation(&dir, "P", "1.21.11", false).unwrap();
        add_pack(
            &dir,
            "P",
            modrinth_pack("faithful.zip"),
            "http://cdn/pack.zip",
            None,
            |_url, dest| fs::write(dest, b"pack-bytes").map_err(ModInstallError::Io),
        )
        .unwrap();

        let removed = remove_pack(&dir, "P", "  Faithful Pack  ").unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].name, "Faithful Pack");
        assert!(load_installation(&dir, "P")
            .unwrap()
            .resourcepacks
            .is_empty());
        cleanup(&dir);
    }

    // -- outdated checks (fake source) --------------------------------------

    /// A fake latest-version source for the `check_outdated` tests.
    #[derive(Default)]
    struct FakeLatestSource {
        /// `entry_slug` -> version files, newest first.
        versions: HashMap<String, Vec<CatalogVersionFile>>,
        /// Slugs the source refuses to answer for (e.g. CurseForge
        /// without an API key).
        unavailable: std::collections::HashSet<String>,
    }

    impl FakeLatestSource {
        fn with_versions(mut self, slug: &str, versions: Vec<CatalogVersionFile>) -> Self {
            self.versions.insert(slug.to_string(), versions);
            self
        }

        fn without(slug: &str) -> Self {
            Self {
                versions: HashMap::new(),
                unavailable: std::collections::HashSet::from([slug.to_string()]),
            }
        }
    }

    fn version_file(slug: &str, version: &str) -> CatalogVersionFile {
        CatalogVersionFile {
            file_name: format!("{slug}-{version}.jar"),
            download_url: format!("http://cdn.example/{slug}-{version}.jar"),
            version_number: version.to_string(),
            display_name: None,
            game_versions: vec!["1.21.11".to_string()],
            loaders: Vec::new(),
            size_bytes: Some(100),
            sha512: None,
            source: ModSource::Modrinth {
                slug: slug.to_string(),
            },
            project_name: slug.to_string(),
            dependencies: Vec::new(),
        }
    }

    #[async_trait]
    impl LatestVersionSource for FakeLatestSource {
        fn source_available(&self, entry: &ModEntry) -> bool {
            entry_slug(entry)
                .map(|s| !self.unavailable.contains(&s))
                .unwrap_or(false)
        }

        async fn latest_versions(
            &self,
            entry: &ModEntry,
            _game_version: &str,
        ) -> Vec<CatalogVersionFile> {
            entry_slug(entry)
                .and_then(|s| self.versions.get(&s))
                .cloned()
                .unwrap_or_default()
        }
    }

    #[tokio::test]
    async fn check_outdated_detects_outdated_and_up_to_date() {
        let mut installation = Installation::new("test", "1.21.11", false);
        installation
            .mods
            .push(modrinth_sodium("0.6.0", "sodium-0.6.0.jar"));
        // The CurseForge entry (slug "238624") is already at its newest.
        installation.mods.push(curseforge_sodium("other-0.6.0.jar"));

        let source = FakeLatestSource::default()
            .with_versions(
                "sodium",
                vec![
                    version_file("sodium", "0.7.0"),
                    version_file("sodium", "0.6.0"),
                ],
            )
            .with_versions("238624", vec![version_file("cf", "0.6.0")]);

        let reports = check_outdated_with(&installation, &source).await;
        assert_eq!(reports.len(), 2, "one report per mod, in manifest order");

        // The Modrinth mod has a newer version (the newest file wins).
        assert_eq!(reports[0].status, UpdateStatus::Outdated);
        assert!(reports[0].is_outdated());
        assert_eq!(reports[0].latest_version.as_deref(), Some("0.7.0"));
        assert_eq!(
            reports[0].latest_file.as_ref().unwrap().file_name,
            "sodium-0.7.0.jar"
        );

        // The CurseForge mod is at its newest version.
        assert_eq!(reports[1].status, UpdateStatus::UpToDate);
        assert!(!reports[1].is_outdated());
        assert_eq!(reports[1].latest_version.as_deref(), Some("0.6.0"));
    }

    /// A CurseForge source: project 1 "Library" needs 2 "Viewer" and 3
    /// "Closed", whose author allows no downloads.
    struct FakeCurseForge;

    #[async_trait]
    impl CatalogSource for FakeCurseForge {
        fn name(&self) -> &'static str {
            "CurseForge"
        }

        async fn search(&self, _: &str, _: Option<&str>, _: CatalogKind) -> Vec<CatalogHit> {
            Vec::new()
        }

        async fn get_versions(&self, hit: &CatalogHit) -> Vec<CatalogVersionFile> {
            let dependencies = match hit.version_key.as_str() {
                "1" => vec!["2".to_string(), "3".to_string()],
                "2" => Vec::new(),
                _ => return Vec::new(),
            };
            vec![curseforge_file(&hit.title, &hit.version_key, dependencies)]
        }

        async fn lookup(
            &self,
            link: &ProjectLink,
            _: CatalogKind,
        ) -> Result<Option<LinkedProject>, String> {
            assert!(link.numeric_id && link.site == LinkSite::CurseForge);
            let title = match link.project.as_str() {
                "1" => "Library",
                "2" => "Viewer",
                _ => "Closed",
            };
            let hit = CatalogHit {
                title: title.into(),
                version_key: link.project.clone(),
                ..Default::default()
            };
            let kind = LinkKind::Mod;
            Ok(Some(LinkedProject { kind, hit }))
        }
    }

    fn curseforge_file(title: &str, id: &str, dependencies: Vec<String>) -> CatalogVersionFile {
        CatalogVersionFile {
            source: ModSource::CurseForge {
                id: id.parse().unwrap(),
            },
            project_name: title.into(),
            dependencies,
            ..version_file(id, "1")
        }
    }

    #[tokio::test]
    async fn required_curseforge_mods_are_found_by_id_and_matched_by_name() {
        let catalog = Catalog::new(vec![std::sync::Arc::new(FakeCurseForge)]);
        let root = [curseforge_file("Colony", "9", vec!["1".into()])];
        let find = |installed: Vec<ModEntry>| {
            let (catalog, root) = (&catalog, &root);
            async move { find_required_mods(catalog, Some("1.21.11"), root, &installed).await }
        };
        let names = |found: &RequiredMods| -> Vec<String> {
            found.files.iter().map(|f| f.project_name.clone()).collect()
        };

        let found = find(Vec::new()).await;
        assert_eq!(names(&found), ["Library", "Viewer"]);
        assert_eq!(found.unresolvable, ["Closed"], "by name, not by id");

        // "Viewer" is there already, from Modrinth.
        let mut viewer = version_file("viewer", "1").mod_entry();
        viewer.project_name = "Viewer".into();
        let found = find(vec![viewer]).await;
        assert_eq!(names(&found), ["Library"]);
        assert_eq!(found.skipped, ["Viewer"]);

        // Nothing fits another Minecraft version: no file is better than a
        // wrong one.
        let other = find_required_mods(&catalog, Some("1.20.1"), &root, &[]).await;
        assert!(other.files.is_empty());
        assert_eq!(other.unresolvable, ["Library"]);
    }

    #[tokio::test]
    async fn check_outdated_skips_builds_for_other_loaders() {
        let mut installation = Installation::new("test", "1.21.11", false);
        installation
            .mods
            .push(modrinth_sodium("0.6.0", "sodium-0.6.0.jar"));
        installation.loader = Some(crate::model::installation::ModLoader {
            kind: "neoforge".into(),
            version: None,
        });
        let build = |version: &str, loader: &str| CatalogVersionFile {
            loaders: vec![loader.into()],
            ..version_file("sodium", version)
        };
        let source = FakeLatestSource::default().with_versions(
            "sodium",
            vec![build("0.7.0", "fabric"), build("0.6.0", "neoforge")],
        );
        let reports = check_outdated_with(&installation, &source).await;
        assert_eq!(reports[0].status, UpdateStatus::UpToDate);
        assert_eq!(reports[0].latest_version.as_deref(), Some("0.6.0"));
    }

    #[tokio::test]
    async fn check_outdated_reports_unknown_for_unavailable_and_local() {
        let mut installation = Installation::new("test", "1.21.11", false);
        installation.mods.push(curseforge_sodium("cf.jar"));
        let local = ModEntry {
            source: ModSource::Local {
                original_path: r"C:\mods\x.jar".into(),
            },
            project_name: "Local Mod".into(),
            version_number: "1.0".into(),
            file: "local.jar".into(),
            dependencies: Vec::new(),
            added_at: 1,
        };
        installation.mods.push(local);

        // The CurseForge source is unavailable (no API key).
        let source = FakeLatestSource::without("238624");
        let reports = check_outdated_with(&installation, &source).await;

        assert_eq!(
            reports[0].status,
            UpdateStatus::Unknown,
            "keyless source -> unknown"
        );
        assert!(reports[0].latest_version.is_none());
        assert!(reports[0].latest_file.is_none());
        assert!(
            reports[0].latest_file.is_none(),
            "unknown mods are not updatable"
        );

        assert_eq!(
            reports[1].status,
            UpdateStatus::Unknown,
            "local mod -> unknown"
        );
    }

    #[tokio::test]
    async fn check_outdated_reports_unknown_when_no_compatible_version() {
        let mut installation = Installation::new("test", "1.21.11", false);
        installation
            .mods
            .push(modrinth_sodium("0.6.0", "sodium-0.6.0.jar"));
        // The source knows the project but has no version for the game
        // version (empty list) — the mod is not updatable, not an error.
        let source = FakeLatestSource::default().with_versions("sodium", Vec::new());
        let reports = check_outdated_with(&installation, &source).await;
        assert_eq!(reports[0].status, UpdateStatus::Unknown);
        assert!(reports[0].latest_file.is_none());
    }

    #[test]
    fn cf_version_key_orders_numeric_segments() {
        // Numeric segments compare numerically (1.2.10 > 1.2.9); ties
        // fall back to string order (v4.0 > v3.4).
        let mut vs = vec!["1.2.9", "1.2.10", "1.21.1-v3.4", "1.21.1-v4.0"];
        vs.sort_by(|a, b| {
            cf_version_key(b)
                .cmp(&cf_version_key(a))
                .then_with(|| b.cmp(a))
        });
        assert_eq!(vs, vec!["1.21.1-v4.0", "1.21.1-v3.4", "1.2.10", "1.2.9"]);
    }

    // -- dependency resolution (pure) -----------------------------------------

    fn dep_entry(slug: &str, project: &str, deps: &[&str]) -> ModEntry {
        ModEntry {
            source: ModSource::Modrinth {
                slug: slug.to_string(),
            },
            project_name: project.to_string(),
            version_number: "1.0".into(),
            file: format!("{slug}.jar"),
            dependencies: deps.iter().map(|s| s.to_string()).collect(),
            added_at: 1,
        }
    }

    /// The `candidates` map from a set of entries (slug -> entry).
    fn dep_map(entries: Vec<ModEntry>) -> BTreeMap<String, ModEntry> {
        entries
            .into_iter()
            .filter_map(|e| entry_slug(&e).map(|s| (s, e)))
            .collect()
    }

    #[test]
    fn resolve_cycle_a_b_a_terminates_without_infinite_loop() {
        let candidates = dep_map(vec![
            dep_entry("a", "A", &["b"]),
            dep_entry("b", "B", &["a"]),
        ]);
        let res = resolve_dependencies(
            &[dep_entry("a", "A", &["b"])],
            &candidates,
            &BTreeSet::new(),
            3,
        );
        assert_eq!(res.to_install, vec!["a", "b"]);
        assert!(res.skipped.is_empty());
        assert!(res.unresolvable.is_empty());

        // A self-loop is just as safe.
        let candidates = dep_map(vec![dep_entry("a", "A", &["a"])]);
        let res = resolve_dependencies(
            &[dep_entry("a", "A", &["a"])],
            &candidates,
            &BTreeSet::new(),
            3,
        );
        assert_eq!(res.to_install, vec!["a"]);
    }

    #[test]
    fn resolve_skips_deps_already_installed() {
        // b is installed: it is reported as skipped, not re-installed.
        let candidates = dep_map(vec![
            dep_entry("a", "A", &["b", "c"]),
            dep_entry("c", "C", &[]),
        ]);
        let installed = BTreeSet::from(["b".to_string()]);
        let res = resolve_dependencies(
            &[dep_entry("a", "A", &["b", "c"])],
            &candidates,
            &installed,
            3,
        );
        assert_eq!(res.to_install, vec!["a", "c"]);
        assert_eq!(res.skipped, vec!["b"], "installed deps are reported");
        assert!(res.unresolvable.is_empty());

        // An installed dep is not expanded either: nothing behind it is
        // installed (its own dependencies were satisfied when it was
        // installed).
        let candidates = dep_map(vec![dep_entry("a", "A", &["b"])]);
        let res = resolve_dependencies(&[dep_entry("a", "A", &["b"])], &candidates, &installed, 3);
        assert_eq!(res.to_install, vec!["a"], "nothing behind an installed dep");
        assert_eq!(res.skipped, vec!["b"]);

        // A selected root that is already installed is a skip in the
        // resolution (the main file is still upgraded by the add flow).
        let candidates = dep_map(vec![dep_entry("b", "B", &[])]);
        let res = resolve_dependencies(&[dep_entry("b", "B", &[])], &candidates, &installed, 3);
        assert!(res.to_install.is_empty());
        assert_eq!(res.skipped, vec!["b"]);
    }

    #[test]
    fn resolve_depth_limit_stops_runaway_chain() {
        // a -> b -> c -> d -> e -> f, all resolvable, nothing installed.
        let chain = vec![
            dep_entry("a", "A", &["b"]),
            dep_entry("b", "B", &["c"]),
            dep_entry("c", "C", &["d"]),
            dep_entry("d", "D", &["e"]),
            dep_entry("e", "E", &["f"]),
            dep_entry("f", "F", &[]),
        ];
        let candidates = dep_map(chain.clone());
        // From the single root `a`, roots plus three levels of
        // dependencies: a, b, c, d — e and f are never installed, and
        // the walk terminates.
        let res = resolve_dependencies(&chain[..1], &candidates, &BTreeSet::new(), 3);
        assert_eq!(res.to_install, vec!["a", "b", "c", "d"]);
        assert!(res.skipped.is_empty());
        assert!(
            res.unresolvable.is_empty(),
            "a cut chain is not unresolvable"
        );

        // max_depth = 0: only the roots.
        let res = resolve_dependencies(&chain[..1], &candidates, &BTreeSet::new(), 0);
        assert_eq!(res.to_install, vec!["a"]);
    }

    #[test]
    fn resolve_diamond_installs_shared_dep_once_and_reports_unresolvable() {
        let candidates = dep_map(vec![
            dep_entry("a", "A", &["b", "c", "missing"]),
            dep_entry("b", "B", &["d"]),
            dep_entry("c", "C", &["d"]),
            dep_entry("d", "D", &[]),
        ]);
        let res = resolve_dependencies(
            &[dep_entry("a", "A", &["b", "c", "missing"])],
            &candidates,
            &BTreeSet::new(),
            3,
        );
        // `d` (needed by both b and c) is installed exactly once.
        assert_eq!(res.to_install, vec!["a", "b", "c", "d"]);
        assert_eq!(res.unresolvable, vec!["missing"]);
        assert!(res.skipped.is_empty());
    }

    #[test]
    fn resolve_depth_uses_shortest_path() {
        // e is 4 levels away via b -> c -> f but only 2 levels away via d.
        // With max_depth = 3 the shortest path must decide: e is installed
        // (a walk that committed to the long path first would drop it).
        let candidates = dep_map(vec![
            dep_entry("a", "A", &["d", "b"]),
            dep_entry("b", "B", &["c"]),
            dep_entry("c", "C", &["f"]),
            dep_entry("d", "D", &["e"]),
            dep_entry("e", "E", &[]),
            dep_entry("f", "F", &["e"]),
        ]);
        let res = resolve_dependencies(
            &[dep_entry("a", "A", &["d", "b"])],
            &candidates,
            &BTreeSet::new(),
            3,
        );
        assert_eq!(res.to_install, vec!["a", "d", "b", "e", "c", "f"]);
        assert!(res.unresolvable.is_empty());
    }

    #[test]
    fn resolve_ignores_local_roots_without_slug() {
        // A local mod has no project slug: it cannot be tracked in the
        // slug-based resolution (its file is installed by the add flow).
        let local = ModEntry {
            source: ModSource::Local {
                original_path: "x.jar".into(),
            },
            project_name: "L".into(),
            version_number: "1".into(),
            file: "local.jar".into(),
            dependencies: Vec::new(),
            added_at: 1,
        };
        let res = resolve_dependencies(&[local], &BTreeMap::new(), &BTreeSet::new(), 3);
        assert!(res.to_install.is_empty());
        assert!(res.skipped.is_empty());
        assert!(res.unresolvable.is_empty());
    }

    #[test]
    fn entry_slug_maps_sources() {
        assert_eq!(
            entry_slug(&modrinth_sodium("0.6.0", "sodium.jar")).as_deref(),
            Some("sodium")
        );
        assert_eq!(
            entry_slug(&curseforge_sodium("cf.jar")).as_deref(),
            Some("238624")
        );
        let local = ModEntry {
            source: ModSource::Local {
                original_path: "x.jar".into(),
            },
            project_name: "L".into(),
            version_number: "1".into(),
            file: "local.jar".into(),
            dependencies: Vec::new(),
            added_at: 1,
        };
        assert!(
            entry_slug(&local).is_none(),
            "local mods have no project slug"
        );
    }
}
