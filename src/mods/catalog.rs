//! Unified mod catalog: one search/lookup surface over the app's mod
//! databases (Modrinth, CurseForge) and LDTTeam's own server.
//!
//! A [`CatalogSource`] is a single database backend (search hits plus a
//! version-file lookup). [`Catalog`] holds the enabled sources — Modrinth is
//! always enabled, as is LDTTeam (see [`super::ldtteam`]); CurseForge only when `settings.curseforge_api_key` is
//! set — and [`Catalog::search_all`] queries them **concurrently**
//! (`futures::future::join_all`, the concurrent-join idiom on the shared
//! tokio runtime), then [`merge_catalog_hits`] combines the per-source hit
//! lists into one:
//!
//! - every hit carries a `source` badge ("Modrinth" / "CurseForge"),
//! - hits are **deduplicated** by case-insensitive normalized title (when
//!   the same project exists on several databases, the entry with the most
//!   downloads wins; ties go to Modrinth), and
//! - the merged list is **sorted by downloads, descending**.
//!
//! [`Catalog::get_versions`] resolves a hit's downloadable version files via
//! the source the hit came from (matched by source name). Version lists
//! come back newest-first from both APIs, so [`pick_version`] picks the
//! newest file that supports the requested Minecraft game version (with
//! candidate/snapshot base-equivalence, see
//! [`super::modrinth::base_game_version`]), falling back to the newest
//! overall when nothing is known to be compatible.
//!
//! A pasted project page link (`https://www.curseforge.com/minecraft/
//! mc-mods/minecolonies`, `https://modrinth.com/mod/sodium`) is recognised
//! by [`Catalog::search`] (see [`super::link`]) and resolved directly
//! through [`CatalogSource::lookup`] instead of being text-searched.
//!
//! Sources fail soft: a failed search or version fetch logs a warning and
//! yields an empty list, so one database being unreachable never breaks the
//! other.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use futures::future::join_all;

use crate::model::installation::ModSource;
use crate::model::settings::Settings;
use crate::mods::curseforge::{
    CfFile, CfMod, CfProjectType, CurseForgeClient, MOD_CLASS_ID, REQUIRED_DEPENDENCY,
    RESOURCE_PACK_CLASS_ID,
};
use crate::mods::ldtteam::{self, LdtteamSource};
use crate::mods::link::{parse_project_links, LinkKind, LinkSite, ProjectLink};
use crate::mods::modrinth::{
    base_game_version, required_client_dependencies, ModrinthClient, ModrinthError, MrProject,
    MrProjectType, MrSearchResult, MrVersion,
};

// ---------------------------------------------------------------------------
// Kinds and types
// ---------------------------------------------------------------------------

/// What the catalog searches for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CatalogKind {
    #[default]
    Mod,
    ResourcePack,
}

impl CatalogKind {
    /// The wire value (Modrinth `project_type` facet / CurseForge class).
    pub fn as_str(self) -> &'static str {
        match self {
            CatalogKind::Mod => "mod",
            CatalogKind::ResourcePack => "resourcepack",
        }
    }

    /// Human label for UI text ("Search mods" / "Search resource packs").
    pub fn label(self) -> &'static str {
        match self {
            CatalogKind::Mod => "mods",
            CatalogKind::ResourcePack => "resource packs",
        }
    }
}

impl std::fmt::Display for CatalogKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One project found by a catalog search, independent of its source.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatalogHit {
    /// Deduplication and selection identity: [`normalized_title`] of
    /// `title` (case-insensitive, whitespace-normalized).
    pub key: String,
    /// Human-readable project name (e.g. "Sodium").
    pub title: String,
    /// One-line description (newlines stripped, truncated).
    pub description: String,
    /// Total download count (the source's own counter).
    pub downloads: u64,
    /// CDN icon URL, when the source provides one (the UI draws a
    /// placeholder tile instead of loading it).
    pub icon_url: Option<String>,
    /// The source badge ("Modrinth" / "CurseForge") — also how
    /// [`Catalog::get_versions`] routes the hit back to its source.
    pub source: String,
    /// Stable identifier for resolving versions (Modrinth slug, CurseForge
    /// numeric id as a string).
    pub version_key: String,
    /// Minecraft versions the project supports, as far as the search
    /// response tells (may be partial or empty).
    pub game_versions: Vec<String>,
    /// Mod loaders the project targets (`"fabric"`, `"neoforge"`, …),
    /// when known.
    pub loaders: Vec<String>,
}

impl CatalogHit {
    /// Whether the hit lists `game_version` (release candidates count as
    /// their release, see [`crate::mods::modrinth::base_game_version`]).
    pub fn supports_game(&self, game_version: &str) -> bool {
        use crate::mods::modrinth::base_game_version;
        let base = base_game_version(game_version);
        self.game_versions
            .iter()
            .any(|v| v == game_version || base_game_version(v) == base)
    }

    /// Whether the project has files for `loader` (`None` = any). Projects
    /// that name no loader count as compatible.
    pub fn supports_loader(&self, loader: Option<&str>) -> bool {
        lists_loader(&self.loaders, loader)
    }

    /// The Minecraft version to switch an installation to so it can use
    /// this hit: the newest full release (`1.21.1`, `26.3`) the hit lists.
    /// Snapshots, pre-releases and release candidates are skipped, so
    /// `None` when the hit lists no release at all (or nothing).
    pub fn suggested_game_version(&self) -> Option<String> {
        self.game_versions
            .iter()
            .filter_map(|v| release_version_key(v).map(|key| (key, v)))
            .max_by(|a, b| a.0.cmp(&b.0))
            .map(|(_, v)| v.trim().to_string())
    }

    /// A short "1.21.1, 1.20.1 +3 more" summary of the supported
    /// Minecraft versions (empty when unknown).
    pub fn game_versions_summary(&self, max: usize) -> String {
        let shown: Vec<&str> = self
            .game_versions
            .iter()
            .take(max)
            .map(String::as_str)
            .collect();
        let rest = self.game_versions.len().saturating_sub(max);
        if rest > 0 {
            format!("{} +{rest} more", shown.join(", "))
        } else {
            shown.join(", ")
        }
    }

    /// "Supports Minecraft 1.21.1, 1.20.1 +3 more · NeoForge, Forge" —
    /// what the project supports, for hits that do not support the
    /// installation's version.
    pub fn support_line(&self) -> String {
        let versions = self.game_versions_summary(4);
        let mut line = if versions.is_empty() {
            "Supported Minecraft versions unknown".to_string()
        } else {
            format!("Supports Minecraft {versions}")
        };
        if !self.loaders.is_empty() {
            let loaders: Vec<&str> = self.loaders.iter().map(|l| loader_label(l)).collect();
            line.push_str(&format!(" · {}", loaders.join(", ")));
        }
        line
    }
}

/// The numeric parts of a full-release Minecraft version id (`"1.21.1"`
/// → `[1, 21, 1]`, `"26.3"` → `[26, 3]`), for ordering releases. `None`
/// for snapshots (`"24w14a"`), pre-releases/candidates (`"1.21-rc1"`,
/// `"26.3-rc-2"`) and anything else that is not dot-separated numbers
/// with at least two parts. Year-based ids (`26.x`) sort after `1.x`,
/// which matches their release order.
pub fn release_version_key(version: &str) -> Option<Vec<u32>> {
    let version = version.trim();
    let parts: Option<Vec<u32>> = version
        .split('.')
        .map(|p| {
            if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) {
                p.parse().ok()
            } else {
                None
            }
        })
        .collect();
    parts.filter(|p| p.len() >= 2)
}

/// Whether moving from Minecraft `from` to `to` goes back to an older
/// release (worlds saved by a newer version may not open in an older
/// one). `false` when either id is not a full release (unknown order).
pub fn is_downgrade(from: &str, to: &str) -> bool {
    match (
        release_version_key(base_game_version(from)),
        release_version_key(base_game_version(to)),
    ) {
        (Some(from), Some(to)) => to < from,
        _ => false,
    }
}

fn lists_loader(loaders: &[String], wanted: Option<&str>) -> bool {
    wanted.is_none_or(|wanted| loaders.is_empty() || loaders.iter().any(|l| l == wanted))
}

/// Display name of a mod loader id (`"neoforge"` → `"NeoForge"`).
pub fn loader_label(id: &str) -> &str {
    match id {
        "fabric" => "Fabric",
        "forge" => "Forge",
        "neoforge" => "NeoForge",
        "quilt" => "Quilt",
        other => other,
    }
}

/// A source that could not be searched (the other sources' hits are still
/// returned).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFailure {
    /// The source badge ("Modrinth" / "CurseForge").
    pub source: &'static str,
    /// The raw error text.
    pub message: String,
}

impl SourceFailure {
    /// One friendly line for the UI, e.g. "Modrinth is not responding
    /// right now (HTTP 522)".
    pub fn summary(&self) -> String {
        let status = self
            .message
            .split_once("HTTP ")
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .filter(|code| code.len() == 3 && code.chars().all(|c| c.is_ascii_digit()));
        match status {
            Some(code @ ("401" | "403")) => {
                format!(
                    "{} rejected the request (HTTP {code}) — check the API key",
                    self.source
                )
            }
            Some(code) => format!("{} is not responding right now (HTTP {code})", self.source),
            None => format!("{} could not be reached", self.source),
        }
    }
}

/// The outcome of [`Catalog::search`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatalogSearch {
    /// Hits compatible with the requested game version (merged, sorted).
    pub hits: Vec<CatalogHit>,
    /// Projects whose name matches the query but that do **not** support
    /// the requested game version (only filled when a version was given).
    /// They explain "why can't I find X?" and are not installable here.
    pub other_versions: Vec<CatalogHit>,
    /// Sources that failed (after retries).
    pub failures: Vec<SourceFailure>,
    /// The query was a project link: the hit (if any) is that exact
    /// project.
    pub from_link: bool,
    /// Keys of the hits that links in the query point to, so the UI can tick
    /// them right away.
    pub linked: Vec<String>,
    /// A plain-language note about a link query ("that link is a modpack",
    /// "CurseForge links need an API key — searched Modrinth instead").
    pub notice: Option<String>,
}

impl CatalogSearch {
    fn merged_with(mut self, other: CatalogSearch) -> CatalogSearch {
        let add = |hits: &mut Vec<CatalogHit>, more: Vec<CatalogHit>| {
            for hit in more {
                if hits.iter().all(|known| known.key != hit.key) {
                    hits.push(hit);
                }
            }
        };
        add(&mut self.hits, other.hits);
        add(&mut self.other_versions, other.other_versions);
        for failure in other.failures {
            if !self.failures.contains(&failure) {
                self.failures.push(failure);
            }
        }
        self.from_link |= other.from_link;
        self.linked.extend(other.linked);
        let notices = [self.notice, other.notice].into_iter().flatten();
        let notices: Vec<String> = notices.collect();
        self.notice = (!notices.is_empty()).then(|| notices.join("\n"));
        self
    }
}

/// A project resolved by [`CatalogSource::lookup`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedProject {
    pub hit: CatalogHit,
    /// What the project actually is, according to the database.
    pub kind: LinkKind,
}

/// At most this many [`CatalogSearch::other_versions`] entries.
pub const MAX_OTHER_VERSION_HITS: usize = 5;

/// Lowercase letters and digits only: `"Mine Colonies!"` → `"minecolonies"`.
fn compact(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// How far a title is from the query (0 = same name once compacted);
/// only meaningful for titles that [`title_matches_query`].
fn title_distance(title: &str, query: &str) -> usize {
    compact(title).len().abs_diff(compact(query).len())
}

/// Whether a project title plainly matches what the user typed (the
/// compacted query is part of the compacted title, or vice versa).
pub fn title_matches_query(title: &str, query: &str) -> bool {
    let (title, query) = (compact(title), compact(query));
    !query.is_empty() && !title.is_empty() && (title.contains(&query) || query.contains(&title))
}

/// One downloadable version file of a [`CatalogHit`].
///
/// Everything needed to install it: the file name, the download URL, the
/// raw sha512 digest (verified by `core::mod_install` when present) and the
/// manifest fields ([`ModSource`], project name, version number).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogVersionFile {
    /// File name to store the download under.
    pub file_name: String,
    /// Where to download it from.
    pub download_url: String,
    /// The version string (e.g. `"mc26.3-0.9.2-neoforge"` / `"0.5.8"`).
    pub version_number: String,
    /// Author-given display name (e.g. "Sodium 0.5.8 for Fabric 1.20.4"),
    /// when the source provides one.
    pub display_name: Option<String>,
    /// Minecraft versions this file supports (may be empty).
    pub game_versions: Vec<String>,
    /// Mod loaders this file is built for (empty when unknown).
    pub loaders: Vec<String>,
    /// Size in bytes, when known.
    pub size_bytes: Option<u64>,
    /// Raw sha512 digest of the file, when the source provides one
    /// (CurseForge does not, so its files install without verification).
    pub sha512: Option<[u8; 64]>,
    /// Where the project lives (goes into the manifest entry).
    pub source: ModSource,
    /// Human-readable project name (goes into the manifest entry).
    pub project_name: String,
    /// Slugs (or project ids) of the file's **required, client-relevant**
    /// dependencies, in the naming of the file's own source.
    pub dependencies: Vec<String>,
}

impl CatalogVersionFile {
    /// Whether the file lists `game_version` (release candidates count as
    /// their release, like [`pick_version`]).
    pub fn supports_game(&self, game_version: &str) -> bool {
        let game_version = game_version.trim();
        let base = base_game_version(game_version);
        self.game_versions.iter().any(|vg| {
            let vg = vg.trim();
            vg == game_version || base_game_version(vg) == base
        })
    }

    /// Whether the file runs on `loader` (`None` = any).
    pub fn supports_loader(&self, loader: Option<&str>) -> bool {
        lists_loader(&self.loaders, loader)
    }

    /// The [`crate::model::installation::ModEntry`] this file would be
    /// installed as (`added_at` is set by the installer).
    pub fn mod_entry(&self) -> crate::model::installation::ModEntry {
        crate::model::installation::ModEntry {
            source: self.source.clone(),
            project_name: self.project_name.clone(),
            version_number: self.version_number.clone(),
            file: self.file_name.clone(),
            dependencies: Vec::new(),
            added_at: 0,
        }
    }

    /// The [`crate::model::installation::PackEntry`] this file would be
    /// installed as (`added_at` is set by the installer, and the pack is
    /// recorded as enabled at launch — selecting it is what enables it).
    pub fn pack_entry(&self) -> crate::model::installation::PackEntry {
        crate::model::installation::PackEntry {
            name: self.project_name.clone(),
            source: self.source.clone(),
            file: self.file_name.clone(),
            added_at: 0,
            enabled: true,
        }
    }
}

// ---------------------------------------------------------------------------
// Source trait + implementations
// ---------------------------------------------------------------------------

/// A single mod database backend.
///
/// Both methods fail soft: they never error, an unreachable database
/// simply yields an empty list (a warning is logged).
#[async_trait]
pub trait CatalogSource: Send + Sync {
    /// The source badge (e.g. "Modrinth").
    fn name(&self) -> &'static str;

    /// Search for projects of `kind` matching `query`, optionally limited
    /// to projects that support `game_version`.
    async fn search(
        &self,
        query: &str,
        game_version: Option<&str>,
        kind: CatalogKind,
    ) -> Vec<CatalogHit>;

    /// Like [`CatalogSource::search`], but reports a failed search as an
    /// error instead of an empty list (so the UI can tell "no results"
    /// from "the database is down"). The default never fails.
    async fn try_search(
        &self,
        query: &str,
        game_version: Option<&str>,
        _loader: Option<&str>,
        kind: CatalogKind,
    ) -> Result<Vec<CatalogHit>, String> {
        Ok(self.search(query, game_version, kind).await)
    }

    /// The hit's downloadable version files, newest first.
    async fn get_versions(&self, hit: &CatalogHit) -> Vec<CatalogVersionFile>;

    /// Whether [`CatalogSource::get_versions`] leaves out older files.
    fn lists_newest_only(&self) -> bool {
        false
    }

    /// [`CatalogSource::get_versions`] for one Minecraft version. Sources
    /// that list only their newest files override it, because files for an
    /// older version may not be among those.
    async fn get_versions_for(
        &self,
        hit: &CatalogHit,
        _game_version: &str,
    ) -> Vec<CatalogVersionFile> {
        self.get_versions(hit).await
    }

    /// Look one project up by the slug or id of a pasted link (`kind` is
    /// what the link says the page is for, `wanted` what the browser
    /// adds). `Ok(None)` when the database has no such project; the
    /// default (sources without direct lookup) never finds one.
    async fn lookup(
        &self,
        link: &ProjectLink,
        wanted: CatalogKind,
    ) -> Result<Option<LinkedProject>, String> {
        let _ = (link, wanted);
        Ok(None)
    }

    /// The exact build of required dependency `slug` that `parent` names.
    /// The default (sources that only name the project) has none.
    async fn pinned_dependency(
        &self,
        _parent: &CatalogVersionFile,
        _slug: &str,
    ) -> Option<CatalogVersionFile> {
        None
    }
}

/// The Modrinth backend — always enabled (public API, no key).
#[derive(Clone)]
pub struct ModrinthSource {
    client: ModrinthClient,
}

impl Default for ModrinthSource {
    fn default() -> Self {
        Self::new()
    }
}

impl ModrinthSource {
    pub fn new() -> Self {
        Self {
            client: ModrinthClient::new(),
        }
    }

    /// With a custom HTTP client (tests).
    pub fn with_client(http: reqwest::Client) -> Self {
        Self {
            client: ModrinthClient::with_client(http),
        }
    }
}

#[async_trait]
impl CatalogSource for ModrinthSource {
    fn name(&self) -> &'static str {
        "Modrinth"
    }

    async fn search(
        &self,
        query: &str,
        game_version: Option<&str>,
        kind: CatalogKind,
    ) -> Vec<CatalogHit> {
        self.try_search(query, game_version, None, kind)
            .await
            .unwrap_or_default()
    }

    async fn try_search(
        &self,
        query: &str,
        game_version: Option<&str>,
        loader: Option<&str>,
        kind: CatalogKind,
    ) -> Result<Vec<CatalogHit>, String> {
        let project_type = match kind {
            CatalogKind::Mod => MrProjectType::Mod,
            CatalogKind::ResourcePack => MrProjectType::ResourcePack,
        };
        match self
            .client
            .search(query, project_type, game_version, loader)
            .await
        {
            Ok(hits) => Ok(hits.iter().map(hit_from_modrinth).collect()),
            Err(err) => {
                tracing::warn!(query, error = %err, "catalog: Modrinth search failed");
                Err(err.to_string())
            }
        }
    }

    async fn get_versions(&self, hit: &CatalogHit) -> Vec<CatalogVersionFile> {
        match self.client.project_versions(&hit.version_key, None).await {
            Ok(versions) => versions_from_modrinth(&hit.title, &hit.version_key, &versions),
            Err(err) => {
                tracing::warn!(
                    slug = %hit.version_key,
                    error = %err,
                    "catalog: Modrinth version fetch failed"
                );
                Vec::new()
            }
        }
    }

    async fn lookup(
        &self,
        link: &ProjectLink,
        _wanted: CatalogKind,
    ) -> Result<Option<LinkedProject>, String> {
        if link.numeric_id || link.project.is_empty() {
            return Ok(None);
        }
        match self.client.project(&link.project).await {
            Ok(project) => Ok(Some(LinkedProject {
                kind: modrinth_project_kind(&project.project_type),
                hit: hit_from_modrinth_project(&project),
            })),
            Err(ModrinthError::HttpStatus { status: 404, .. }) => Ok(None),
            Err(err) => {
                tracing::warn!(project = %link.project, error = %err, "catalog: Modrinth lookup failed");
                Err(err.to_string())
            }
        }
    }
}

/// The CurseForge backend — enabled only when an API key is configured.
#[derive(Clone)]
pub struct CurseForgeSource {
    client: CurseForgeClient,
}

impl CurseForgeSource {
    pub fn new() -> Self {
        Self {
            client: CurseForgeClient::with_api_key(None),
        }
    }

    pub fn with_client(http: reqwest::Client, api_key: Option<String>) -> Self {
        Self {
            client: CurseForgeClient::with_client(http, api_key),
        }
    }

    async fn versions(
        &self,
        hit: &CatalogHit,
        game_version: Option<&str>,
    ) -> Vec<CatalogVersionFile> {
        let Ok(id) = hit.version_key.parse::<u64>() else {
            tracing::warn!(
                version_key = %hit.version_key,
                "catalog: malformed CurseForge project id"
            );
            return Vec::new();
        };
        match self.client.project_versions(id, game_version).await {
            Ok(files) => versions_from_curseforge(&hit.title, id, &files),
            Err(err) => {
                tracing::warn!(id, error = %err, "catalog: CurseForge version fetch failed");
                Vec::new()
            }
        }
    }
}

impl Default for CurseForgeSource {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl CatalogSource for CurseForgeSource {
    fn name(&self) -> &'static str {
        "CurseForge"
    }

    async fn search(
        &self,
        query: &str,
        game_version: Option<&str>,
        kind: CatalogKind,
    ) -> Vec<CatalogHit> {
        self.try_search(query, game_version, None, kind)
            .await
            .unwrap_or_default()
    }

    async fn try_search(
        &self,
        query: &str,
        game_version: Option<&str>,
        loader: Option<&str>,
        kind: CatalogKind,
    ) -> Result<Vec<CatalogHit>, String> {
        let project_type = match kind {
            CatalogKind::Mod => CfProjectType::Mod,
            CatalogKind::ResourcePack => CfProjectType::ResourcePack,
        };
        match self
            .client
            .search(query, project_type, game_version, loader)
            .await
        {
            Ok(hits) => Ok(hits.iter().map(hit_from_curseforge).collect()),
            Err(err) => {
                tracing::warn!(query, error = %err, "catalog: CurseForge search failed");
                Err(err.to_string())
            }
        }
    }

    async fn get_versions(&self, hit: &CatalogHit) -> Vec<CatalogVersionFile> {
        self.versions(hit, None).await
    }

    fn lists_newest_only(&self) -> bool {
        true
    }

    async fn get_versions_for(
        &self,
        hit: &CatalogHit,
        game_version: &str,
    ) -> Vec<CatalogVersionFile> {
        self.versions(hit, Some(base_game_version(game_version)))
            .await
    }

    async fn lookup(
        &self,
        link: &ProjectLink,
        wanted: CatalogKind,
    ) -> Result<Option<LinkedProject>, String> {
        if link.project.is_empty() {
            return Ok(None);
        }
        let found = if link.numeric_id {
            let id: u64 = link
                .project
                .parse()
                .map_err(|_| "bad project id".to_string())?;
            self.client.project(id).await
        } else {
            let class_id = match link.kind {
                LinkKind::Mod => Some(MOD_CLASS_ID),
                LinkKind::ResourcePack => Some(RESOURCE_PACK_CLASS_ID),
                // Unsupported types are reported from the link already;
                // unknown: any class, preferring what the browser adds.
                LinkKind::Unsupported(_) | LinkKind::Unknown => None,
            };
            let prefer = Some(match wanted {
                CatalogKind::Mod => MOD_CLASS_ID,
                CatalogKind::ResourcePack => RESOURCE_PACK_CLASS_ID,
            });
            self.client
                .project_by_slug(&link.project, class_id, prefer)
                .await
        };
        match found {
            Ok(found) => Ok(found.map(|m| LinkedProject {
                kind: curseforge_class_kind(m.class_id),
                hit: hit_from_curseforge(&m),
            })),
            Err(err) => {
                tracing::warn!(project = %link.project, error = %err, "catalog: CurseForge lookup failed");
                Err(err.to_string())
            }
        }
    }
}

/// A Modrinth `project_type` as a link kind.
pub fn modrinth_project_kind(project_type: &str) -> LinkKind {
    match project_type {
        "mod" => LinkKind::Mod,
        "resourcepack" => LinkKind::ResourcePack,
        "modpack" => LinkKind::Unsupported("modpack"),
        "shader" => LinkKind::Unsupported("shader pack"),
        "datapack" => LinkKind::Unsupported("data pack"),
        "plugin" => LinkKind::Unsupported("server plugin"),
        _ => LinkKind::Unknown,
    }
}

/// A CurseForge `classId` as a link kind (unknown class → `Unknown`,
/// which is accepted as whatever the browser adds).
pub fn curseforge_class_kind(class_id: Option<u64>) -> LinkKind {
    match class_id {
        Some(MOD_CLASS_ID) => LinkKind::Mod,
        Some(RESOURCE_PACK_CLASS_ID) => LinkKind::ResourcePack,
        Some(4471) => LinkKind::Unsupported("modpack"),
        Some(6552) => LinkKind::Unsupported("shader pack"),
        Some(17) => LinkKind::Unsupported("world"),
        Some(6945) => LinkKind::Unsupported("data pack"),
        Some(5) => LinkKind::Unsupported("server plugin"),
        Some(4546) => LinkKind::Unsupported("customization"),
        Some(4559) => LinkKind::Unsupported("add-on"),
        _ => LinkKind::Unknown,
    }
}

// ---------------------------------------------------------------------------
// Source mapping (pure, unit-tested against recorded fixtures)
// ---------------------------------------------------------------------------

/// Map a Modrinth search hit to the unified shape.
pub fn hit_from_modrinth(result: &MrSearchResult) -> CatalogHit {
    CatalogHit {
        key: normalized_title(&result.title),
        title: result.title.clone(),
        description: one_line(&result.description, 140),
        downloads: result.downloads,
        icon_url: result.icon_url.clone(),
        source: "Modrinth".to_string(),
        version_key: result.slug.clone(),
        // Modrinth lists versions oldest first; show the newest first.
        game_versions: result.versions.iter().rev().cloned().collect(),
        loaders: result.loaders(),
    }
}

/// Map a Modrinth project document (a link lookup) to the unified shape.
pub fn hit_from_modrinth_project(project: &MrProject) -> CatalogHit {
    CatalogHit {
        key: normalized_title(&project.title),
        title: project.title.clone(),
        description: one_line(&project.description, 140),
        downloads: project.downloads,
        icon_url: project.icon_url.clone(),
        source: "Modrinth".to_string(),
        version_key: project.slug.clone(),
        // Ascending in the API; newest first like search hits.
        game_versions: project.game_versions.iter().rev().cloned().collect(),
        loaders: project.loaders.clone(),
    }
}

/// Map Modrinth version objects (newest first) to unified version files.
/// Versions without a downloadable primary file are skipped.
pub fn versions_from_modrinth(
    title: &str,
    slug: &str,
    versions: &[MrVersion],
) -> Vec<CatalogVersionFile> {
    versions
        .iter()
        .filter_map(|version| {
            let file_name = version.file_name()?.to_string();
            let download_url = version.download_url()?.to_string();
            Some(CatalogVersionFile {
                file_name,
                download_url,
                version_number: version.version_number.clone(),
                display_name: version.name.clone(),
                game_versions: version.game_versions.clone(),
                loaders: version.loaders.clone(),
                size_bytes: version.file_size(),
                sha512: version.sha512().and_then(hex_to_sha512),
                source: ModSource::Modrinth {
                    slug: slug.to_string(),
                },
                project_name: title.to_string(),
                dependencies: required_client_dependencies(version),
            })
        })
        .collect()
}

/// Map a CurseForge search hit to the unified shape.
pub fn hit_from_curseforge(mod_: &CfMod) -> CatalogHit {
    CatalogHit {
        key: normalized_title(&mod_.name),
        title: mod_.name.clone(),
        description: one_line(&mod_.summary, 140),
        downloads: mod_.downloads,
        icon_url: mod_.icon_url().map(str::to_string),
        source: "CurseForge".to_string(),
        version_key: mod_.id.to_string(),
        game_versions: mod_.game_versions(),
        loaders: mod_.loaders(),
    }
}

/// Map CurseForge files (newest first) to unified version files.
/// Files without a download URL (the author disallows third-party
/// downloads) are skipped; the file name falls back to a generated
/// `cf-{id}-{file id}.jar` name. CurseForge provides no sha512, so
/// `sha512` stays `None` (the installer skips verification then).
pub fn versions_from_curseforge(title: &str, id: u64, files: &[CfFile]) -> Vec<CatalogVersionFile> {
    files
        .iter()
        .filter(|file| file.is_available != Some(false))
        .filter_map(|file| {
            let download_url = file.download_url()?.to_string();
            let file_name = file
                .file_name()
                .map(str::to_string)
                .unwrap_or_else(|| format!("cf-{id}-{}.jar", file.id));
            Some(CatalogVersionFile {
                file_name,
                download_url,
                version_number: file.version_number(),
                display_name: Some(file.display_name().to_string()).filter(|n| !n.is_empty()),
                game_versions: file.minecraft_versions(),
                loaders: file.loaders(),
                size_bytes: file.file_size(),
                sha512: None,
                source: ModSource::CurseForge { id },
                project_name: title.to_string(),
                dependencies: file
                    .dependencies
                    .iter()
                    .filter(|dependency| dependency.relation_type == REQUIRED_DEPENDENCY)
                    .map(|dependency| dependency.mod_id.to_string())
                    .collect(),
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Merge / dedupe / sort + version picking (pure, unit-tested)
// ---------------------------------------------------------------------------

/// Case-insensitive, whitespace-normalized title used for deduplication:
/// `"  Sodium   Engine "` → `"sodium engine"`.
pub fn normalized_title(title: &str) -> String {
    title
        .trim()
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Reduce a (possibly markdown) description to a single line: whitespace
/// runs collapse to one space, and the result is truncated to
/// `max_chars` characters (with a trailing `…`).
pub fn one_line(text: &str, max_chars: usize) -> String {
    let flat: Vec<&str> = text.split_whitespace().collect();
    let joined = flat.join(" ");
    if joined.chars().count() <= max_chars {
        return joined;
    }
    let mut out: String = joined.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Merge per-source hit lists into one list:
///
/// - deduplicate by `key` (the normalized title) — when the same project
///   appears on several sources, the entry with the most downloads wins,
///   and exact ties prefer Modrinth over CurseForge;
/// - sort by downloads, descending (ties: title, then source name, so the
///   output is deterministic).
pub fn merge_catalog_hits(hits: impl IntoIterator<Item = CatalogHit>) -> Vec<CatalogHit> {
    let mut best: BTreeMap<String, CatalogHit> = BTreeMap::new();
    for hit in hits {
        match best.get_mut(&hit.key) {
            None => {
                best.insert(hit.key.clone(), hit);
            }
            Some(existing) => {
                let replace = hit.downloads > existing.downloads
                    || (hit.downloads == existing.downloads
                        && source_priority(&hit.source) < source_priority(&existing.source));
                if replace {
                    *existing = hit;
                }
            }
        }
    }
    let mut merged: Vec<CatalogHit> = best.into_values().collect();
    merged.sort_by(|a, b| {
        b.downloads
            .cmp(&a.downloads)
            .then_with(|| a.key.cmp(&b.key))
            .then_with(|| a.source.cmp(&b.source))
    });
    merged
}

/// Of the same project on several sources, keep the entries that support the
/// newest Minecraft release: an abandoned copy with more downloads must not
/// hide the maintained one.
fn newest_game_support(hits: Vec<CatalogHit>) -> Vec<CatalogHit> {
    let newest = |hit: &CatalogHit| {
        hit.suggested_game_version()
            .and_then(|version| release_version_key(&version))
    };
    let mut best: BTreeMap<String, Option<Vec<u32>>> = BTreeMap::new();
    for hit in &hits {
        let entry = best.entry(hit.key.clone()).or_default();
        *entry = newest(hit).max(entry.take());
    }
    hits.into_iter()
        .filter(|hit| newest(hit) == best[&hit.key])
        .collect()
}

/// Rank used for deduplication ties (lower wins).
fn source_priority(source: &str) -> u32 {
    match source {
        "Modrinth" => 0,
        "CurseForge" => 1,
        _ => 2,
    }
}

/// Pick the version file to install from a newest-first version list:
/// the newest file that supports `game_version` (exact or
/// candidate/snapshot base-equivalence), or the newest overall when no
/// game version is given or nothing is known to be compatible.
pub fn pick_version<'a>(
    versions: &'a [CatalogVersionFile],
    game_version: Option<&str>,
) -> Option<&'a CatalogVersionFile> {
    let first = versions.first()?;
    let game_version = game_version.filter(|v| !v.trim().is_empty());
    let Some(game_version) = game_version else {
        return Some(first);
    };
    let base = base_game_version(game_version.trim());
    versions
        .iter()
        .find(|vf| {
            vf.game_versions.iter().any(|vg| {
                let vg = vg.trim();
                vg == game_version || base_game_version(vg) == base
            })
        })
        .or(Some(first))
}

/// Parse a 128-char lowercase/uppercase hex sha512 into its raw digest.
/// `None` for any other length or non-hex input.
pub fn hex_to_sha512(hex: &str) -> Option<[u8; 64]> {
    let hex = hex.trim();
    if hex.len() != 128 {
        return None;
    }
    let mut out = [0u8; 64];
    for (i, chunk) in hex.as_bytes().chunks(2).enumerate() {
        out[i] = u8::from_str_radix(std::str::from_utf8(chunk).ok()?, 16).ok()?;
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Catalog
// ---------------------------------------------------------------------------

/// The browser kind a link kind belongs to (`None`: unknown/unsupported).
fn link_catalog_kind(kind: LinkKind) -> Option<CatalogKind> {
    match kind {
        LinkKind::Mod => Some(CatalogKind::Mod),
        LinkKind::ResourcePack => Some(CatalogKind::ResourcePack),
        LinkKind::Unsupported(_) | LinkKind::Unknown => None,
    }
}

/// "That's a resource pack — add it from Browse Resource Packs instead."
fn wrong_browser_notice(actual: LinkKind) -> String {
    match actual {
        LinkKind::ResourcePack => {
            "That link is for a resource pack. Add it from Browse Resource Packs instead."
                .to_string()
        }
        _ => "That link is for a mod. Add it from Browse Mods instead.".to_string(),
    }
}

/// The enabled catalog sources.
#[derive(Clone)]
pub struct Catalog {
    sources: Vec<Arc<dyn CatalogSource>>,
    /// Only offer projects and files for this mod loader.
    loader: Option<String>,
}

impl Catalog {
    /// Build a catalog from explicit sources (tests, custom setups).
    pub fn new(sources: Vec<Arc<dyn CatalogSource>>) -> Self {
        Self {
            sources,
            loader: None,
        }
    }

    /// Build the app catalog from settings: Modrinth and LDTTeam are always enabled;
    /// CurseForge only when `settings.curseforge_api_key` is set.
    pub fn from_settings(settings: &Settings) -> Self {
        let mut sources: Vec<Arc<dyn CatalogSource>> = vec![
            Arc::new(ModrinthSource::new()),
            Arc::new(LdtteamSource::default()),
        ];
        let cf = CurseForgeClient::from_settings(settings);
        if cf.is_available() {
            sources.push(Arc::new(CurseForgeSource { client: cf }));
        }
        Self::new(sources)
    }

    /// Only offer mods for `loader`. Not for resource packs, which belong to
    /// no loader.
    pub fn with_loader(mut self, loader: Option<&str>) -> Self {
        self.loader = loader.map(str::to_string);
        self
    }

    /// No sources at all (an empty catalog never returns hits).
    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }

    /// The enabled source badges, in catalog order.
    pub fn source_names(&self) -> Vec<&'static str> {
        self.sources.iter().map(|s| s.name()).collect()
    }

    /// Search all enabled sources **concurrently** (a `join_all` over one
    /// task per source on the shared tokio runtime) and merge the results
    /// (see [`merge_catalog_hits`]).
    pub async fn search_all(
        &self,
        query: &str,
        game_version: Option<&str>,
        kind: CatalogKind,
    ) -> Vec<CatalogHit> {
        let futures: Vec<_> = self
            .sources
            .iter()
            .map(|source| {
                let query = query.to_string();
                let game_version = game_version.map(str::to_string);
                Box::pin(async move { source.search(&query, game_version.as_deref(), kind).await })
            })
            .collect();
        let per_source = join_all(futures).await;
        merge_catalog_hits(per_source.into_iter().flatten())
    }

    /// Search all enabled sources concurrently and report, besides the
    /// merged compatible hits, which sources failed and — when
    /// `game_version` is set — which projects match the query by name but
    /// do not support that version (an extra unfiltered search per
    /// source, run in parallel).
    ///
    /// Project page links as the query (see [`super::link`]) look those
    /// projects up instead (see [`Catalog::search_link`]).
    pub async fn search(
        &self,
        query: &str,
        game_version: Option<&str>,
        kind: CatalogKind,
    ) -> CatalogSearch {
        let links = parse_project_links(query);
        if links.is_empty() {
            return self.search_text(query, game_version, kind).await;
        }
        let several = links.len() > 1;
        let searches = links.iter().map(|link| async move {
            let mut search = self.search_link(link, game_version, kind).await;
            if let (true, [hit]) = (search.from_link, search.hits.as_slice()) {
                search.linked = vec![hit.key.clone()];
            }
            if let Some(notice) = search.notice.as_mut().filter(|_| several) {
                *notice = format!("{}: {notice}", link.project);
            }
            search
        });
        let mut found = join_all(searches).await.into_iter();
        let first = found.next().unwrap_or_default();
        found.fold(first, CatalogSearch::merged_with)
    }

    /// Resolve a pasted project link to that one project:
    ///
    /// - Modrinth / CurseForge links are looked up by slug or id on that
    ///   database; the project lands in `hits` (or in `other_versions`
    ///   when it does not support `game_version`, so the "Switch to
    ///   version?" offer applies). Wrong project types (a modpack, or a
    ///   resource pack in the mod browser) are explained in `notice`.
    /// - A CurseForge link without a CurseForge key: the same slug is
    ///   tried on Modrinth (many projects share slugs), else its words
    ///   are searched; `notice` says so.
    /// - Other websites: the name in the link is searched.
    pub async fn search_link(
        &self,
        link: &ProjectLink,
        game_version: Option<&str>,
        kind: CatalogKind,
    ) -> CatalogSearch {
        let game_version = game_version.map(str::trim).filter(|v| !v.is_empty());
        let words = link.search_words();
        if let LinkKind::Unsupported(_) = link.kind {
            return CatalogSearch {
                from_link: true,
                notice: Some(format!(
                    "That link is for {}. MC Manager can only add mods and resource packs here.",
                    link.kind.with_article()
                )),
                ..CatalogSearch::default()
            };
        }
        if link.project.is_empty() {
            return CatalogSearch {
                from_link: true,
                notice: Some(format!(
                    "That {} link doesn't point to a project page. Open the {} page and copy its address.",
                    link.site.label(),
                    kind.label().trim_end_matches('s'),
                )),
                ..CatalogSearch::default()
            };
        }
        if let Some(wanted) = link_catalog_kind(link.kind) {
            if wanted != kind {
                return CatalogSearch {
                    from_link: true,
                    notice: Some(wrong_browser_notice(link.kind)),
                    ..CatalogSearch::default()
                };
            }
        }

        let source = link
            .site
            .source_name()
            .and_then(|name| self.sources.iter().find(|s| s.name() == name));

        let Some(source) = source else {
            if let Some(search) = self.search_publisher(link, game_version, kind).await {
                return search;
            }
            return match &link.site {
                LinkSite::CurseForge if !link.numeric_id => {
                    let key_hint =
                        "CurseForge links need a CurseForge API key (add one in Settings).";
                    // Same slug on Modrinth?
                    if let Some(modrinth) = self.sources.iter().find(|s| s.name() == "Modrinth") {
                        let as_modrinth = ProjectLink {
                            site: LinkSite::Modrinth,
                            ..link.clone()
                        };
                        if let Ok(Some(project)) = modrinth.lookup(&as_modrinth, kind).await {
                            let title = project.hit.title.clone();
                            let mut search =
                                self.place_linked(project, game_version, kind, "Modrinth");
                            search.notice = Some(match search.notice {
                                Some(problem) => format!("{key_hint} {problem}"),
                                None => {
                                    format!("{key_hint} Found “{title}” on Modrinth instead.")
                                }
                            });
                            return search;
                        }
                    }
                    self.fallback_text(
                        &words,
                        game_version,
                        kind,
                        format!("{key_hint} Showing Modrinth results for “{words}” instead."),
                    )
                    .await
                }
                LinkSite::CurseForge => CatalogSearch {
                    from_link: true,
                    notice: Some(
                        "CurseForge links need a CurseForge API key (add one in Settings). \
                             Search for the mod by name instead."
                            .to_string(),
                    ),
                    ..CatalogSearch::default()
                },
                other => {
                    if words.is_empty() {
                        CatalogSearch {
                            from_link: true,
                            notice: Some(format!(
                                "MC Manager can't read links from {}. Paste a Modrinth or CurseForge link, or search by name.",
                                other.label()
                            )),
                            ..CatalogSearch::default()
                        }
                    } else {
                        let notice = format!(
                            "MC Manager can't read links from {}, so it searched for “{words}” instead.",
                            other.label()
                        );
                        self.fallback_text(&words, game_version, kind, notice).await
                    }
                }
            };
        };

        match source.lookup(link, kind).await {
            Ok(Some(project)) => self.place_linked(project, game_version, kind, source.name()),
            Ok(None) => CatalogSearch {
                from_link: true,
                notice: Some(format!(
                    "{} has no project “{}”. Check the link, or search by name.",
                    source.name(),
                    link.project
                )),
                ..CatalogSearch::default()
            },
            Err(message) => CatalogSearch {
                from_link: true,
                failures: vec![SourceFailure {
                    source: source.name(),
                    message,
                }],
                ..CatalogSearch::default()
            },
        }
    }

    /// Look a link the app cannot read itself up on the authors' own server.
    async fn search_publisher(
        &self,
        link: &ProjectLink,
        game_version: Option<&str>,
        kind: CatalogKind,
    ) -> Option<CatalogSearch> {
        let publisher = self.source_named(ldtteam::SOURCE_NAME)?;
        // A failure is logged there; the other sources may still find it.
        let project = publisher.lookup(link, kind).await.ok()??;
        let title = project.hit.title.clone();
        let mut search = self.place_linked(project, game_version, kind, publisher.name());
        search.notice.get_or_insert_with(|| {
            format!(
                "Found “{title}” on its authors' own server ({}).",
                publisher.name()
            )
        });
        Some(search)
    }

    fn source_named(&self, name: &str) -> Option<&Arc<dyn CatalogSource>> {
        self.sources.iter().find(|source| source.name() == name)
    }

    /// A text search for a link's words, with `notice` explaining why.
    async fn fallback_text(
        &self,
        words: &str,
        game_version: Option<&str>,
        kind: CatalogKind,
        notice: String,
    ) -> CatalogSearch {
        let mut search = if words.is_empty() {
            CatalogSearch::default()
        } else {
            self.search_text(words, game_version, kind).await
        };
        search.notice = Some(notice);
        search
    }

    /// Put a looked-up project into a link search result: a compatible
    /// one in `hits`, one for other Minecraft versions in
    /// `other_versions`; wrong types only produce a notice.
    fn place_linked(
        &self,
        project: LinkedProject,
        game_version: Option<&str>,
        kind: CatalogKind,
        source: &str,
    ) -> CatalogSearch {
        let mut search = CatalogSearch {
            from_link: true,
            ..CatalogSearch::default()
        };
        let LinkedProject { hit, kind: actual } = project;
        if let LinkKind::Unsupported(_) = actual {
            search.notice = Some(format!(
                "“{}” on {source} is {}. MC Manager can only add mods and resource packs here.",
                hit.title,
                actual.with_article()
            ));
            return search;
        }
        if link_catalog_kind(actual).is_some_and(|k| k != kind) {
            search.notice = Some(format!("“{}”: {}", hit.title, wrong_browser_notice(actual)));
            return search;
        }
        if !hit.supports_loader(self.loader.as_deref()) {
            let supported: Vec<&str> = hit.loaders.iter().map(|l| loader_label(l)).collect();
            search.notice = Some(format!(
                "“{}” on {source} has no {} version (only {}).",
                hit.title,
                self.loader.as_deref().map(loader_label).unwrap_or_default(),
                supported.join(", ")
            ));
            return search;
        }
        match game_version {
            // Projects that list no versions at all (rare) are offered
            // anyway; the version picker decides.
            Some(gv) if !hit.game_versions.is_empty() && !hit.supports_game(gv) => {
                search.other_versions.push(hit)
            }
            _ => search.hits.push(hit),
        }
        search
    }

    /// Plain text search (see [`Catalog::search`]).
    async fn search_text(
        &self,
        query: &str,
        game_version: Option<&str>,
        kind: CatalogKind,
    ) -> CatalogSearch {
        let game_version = game_version.map(str::trim).filter(|v| !v.is_empty());
        let filtered = join_all(self.sources.iter().map(|source| {
            let query = query.to_string();
            let game_version = game_version.map(str::to_string);
            Box::pin(async move {
                (
                    source.name(),
                    source
                        .try_search(
                            &query,
                            game_version.as_deref(),
                            self.loader.as_deref(),
                            kind,
                        )
                        .await,
                )
            })
        }));
        let unfiltered = async {
            match game_version {
                Some(_) => {
                    join_all(self.sources.iter().map(|source| {
                        let query = query.to_string();
                        Box::pin(async move {
                            source
                                .try_search(&query, None, self.loader.as_deref(), kind)
                                .await
                        })
                    }))
                    .await
                }
                None => Vec::new(),
            }
        };
        let (filtered, unfiltered) = futures::join!(filtered, unfiltered);

        let loader = self.loader.as_deref();
        let mut result = CatalogSearch::default();
        let mut hits = Vec::new();
        for (source, outcome) in filtered {
            match outcome {
                // Not every source can filter by loader itself.
                Ok(found) => hits.extend(found.into_iter().filter(|h| h.supports_loader(loader))),
                Err(message) => result.failures.push(SourceFailure { source, message }),
            }
        }
        result.hits = merge_catalog_hits(hits);
        // The mod itself before its more popular add-ons (stable sort).
        result
            .hits
            .sort_by_key(|hit| compact(&hit.title) != compact(query));
        if let Some(game_version) = game_version {
            let others = unfiltered.into_iter().flatten().flatten().collect();
            let others = merge_catalog_hits(newest_game_support(others));
            let mut others: Vec<CatalogHit> = others
                .into_iter()
                .filter(|hit| {
                    !result.hits.iter().any(|h| h.key == hit.key)
                        && !hit.supports_game(game_version)
                        && hit.supports_loader(loader)
                        && title_matches_query(&hit.title, query)
                })
                .collect();
            // Closest names first ("colonies" → "MineColonies" before
            // "MineColonies: Block Party"); stable, so ties keep the
            // download order.
            others.sort_by_key(|hit| title_distance(&hit.title, query));
            others.truncate(MAX_OTHER_VERSION_HITS);
            result.other_versions = others;
        }
        result
    }

    /// Resolve a hit's version files through the source it came from
    /// (matched by the hit's `source` badge). Unknown source → empty list.
    pub async fn get_versions(&self, hit: &CatalogHit) -> Vec<CatalogVersionFile> {
        match self.source_named(&hit.source) {
            Some(source) => {
                let mut versions = source.get_versions(hit).await;
                versions.retain(|file| file.supports_loader(self.loader.as_deref()));
                versions
            }
            None => Vec::new(),
        }
    }

    /// [`Catalog::get_versions`], with all files for `game_version` first
    /// when the source would leave some out.
    pub async fn get_all_versions(
        &self,
        hit: &CatalogHit,
        game_version: &str,
    ) -> Vec<CatalogVersionFile> {
        let mut files = Vec::new();
        let source = self.source_named(&hit.source);
        if let Some(source) = source.filter(|source| source.lists_newest_only()) {
            files = source.get_versions_for(hit, game_version).await;
            files.retain(|file| file.supports_loader(self.loader.as_deref()));
        }
        for file in self.get_versions(hit).await {
            if !files.contains(&file) {
                files.push(file);
            }
        }
        files
    }

    /// The file to install for required dependency `slug` of `parent`: the
    /// build its source pins, else the newest one there for `game_version`.
    /// `Err` is the best known name of a mod without such a file.
    pub async fn dependency_file(
        &self,
        parent: &CatalogVersionFile,
        slug: &str,
        game_version: Option<&str>,
    ) -> Result<CatalogVersionFile, String> {
        let unknown = || slug.to_string();
        let (site, badge) = match parent.source {
            ModSource::Ldtteam { .. } => {
                let source = self.source_named(ldtteam::SOURCE_NAME);
                let source = source.ok_or_else(unknown)?;
                let pinned = source.pinned_dependency(parent, slug).await;
                return pinned.ok_or_else(unknown);
            }
            ModSource::CurseForge { .. } => (LinkSite::CurseForge, "CurseForge"),
            ModSource::Modrinth { .. } | ModSource::Local { .. } => {
                (LinkSite::Modrinth, "Modrinth")
            }
        };
        // Both name dependencies by project id; the project's page has the
        // title, and the slug that Modrinth mods are recorded under.
        let link = ProjectLink {
            numeric_id: site == LinkSite::CurseForge,
            site,
            kind: LinkKind::Mod,
            project: slug.to_string(),
        };
        let source = self.source_named(badge).ok_or_else(unknown)?;
        let hit = match source.lookup(&link, CatalogKind::Mod).await {
            Ok(Some(linked)) => linked.hit,
            Ok(None) | Err(_) => CatalogHit {
                key: normalized_title(slug),
                title: slug.to_string(),
                source: badge.to_string(),
                version_key: slug.to_string(),
                ..Default::default()
            },
        };
        let versions = match game_version {
            Some(game_version) => source.get_versions_for(&hit, game_version).await,
            None => source.get_versions(&hit).await,
        };
        // Never a file for another version or loader: it stops the game.
        let fits = |file: &CatalogVersionFile| {
            file.supports_loader(self.loader.as_deref())
                && game_version.is_none_or(|version| file.supports_game(version))
        };
        versions.into_iter().find(fits).ok_or(hit.title)
    }
}

// ---------------------------------------------------------------------------
// Tests (offline: fake sources + recorded fixtures)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const FIXTURES_MR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/modrinth");
    const FIXTURES_CF: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/curseforge");

    fn fixture(dir: &str, name: &str) -> String {
        let path = std::path::Path::new(dir).join(name);
        std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
    }

    /// A fake source with canned hits/versions; counts its search calls.
    struct FakeSource {
        source_name: &'static str,
        hits: Vec<CatalogHit>,
        versions: Vec<CatalogVersionFile>,
        search_calls: Arc<AtomicUsize>,
    }

    impl FakeSource {
        fn hit(source: &'static str, title: &str, downloads: u64, version_key: &str) -> CatalogHit {
            CatalogHit {
                key: normalized_title(title),
                title: title.to_string(),
                description: format!("desc {title}"),
                downloads,
                icon_url: None,
                source: source.to_string(),
                version_key: version_key.to_string(),
                ..Default::default()
            }
        }

        fn version(project: &str, slug: &str, number: &str, games: &[&str]) -> CatalogVersionFile {
            CatalogVersionFile {
                file_name: format!("{slug}-{number}.jar"),
                download_url: format!("http://example.test/{slug}-{number}.jar"),
                version_number: number.to_string(),
                display_name: None,
                game_versions: games.iter().map(|g| g.to_string()).collect(),
                loaders: Vec::new(),
                size_bytes: Some(1000),
                sha512: None,
                source: ModSource::Modrinth {
                    slug: slug.to_string(),
                },
                project_name: project.to_string(),
                dependencies: Vec::new(),
            }
        }
    }

    #[async_trait]
    impl CatalogSource for FakeSource {
        fn name(&self) -> &'static str {
            self.source_name
        }

        async fn search(
            &self,
            _query: &str,
            _game_version: Option<&str>,
            _kind: CatalogKind,
        ) -> Vec<CatalogHit> {
            self.search_calls.fetch_add(1, Ordering::SeqCst);
            self.hits.clone()
        }

        async fn get_versions(&self, _hit: &CatalogHit) -> Vec<CatalogVersionFile> {
            self.versions.clone()
        }
    }

    // -- pure helpers -------------------------------------------------------

    #[test]
    fn normalized_title_is_case_insensitive_and_whitespace_collapsed() {
        assert_eq!(normalized_title("Sodium"), "sodium");
        assert_eq!(normalized_title("  Sodium   Engine "), "sodium engine");
        assert_eq!(normalized_title("SODIUM\tENGINE\n"), "sodium engine");
        assert_eq!(normalized_title(""), "");
    }

    #[test]
    fn one_line_flattens_and_truncates() {
        assert_eq!(one_line("a  b\n\nc", 40), "a b c");
        let long = "x".repeat(200);
        let out = one_line(&long, 50);
        assert_eq!(out.chars().count(), 50);
        assert!(out.ends_with('…'));
        assert_eq!(one_line("short", 40), "short");
    }

    #[test]
    fn hex_to_sha512_parses_and_rejects() {
        let hex: String = "a".repeat(128);
        let bytes = hex_to_sha512(&hex).unwrap();
        assert!(bytes.iter().all(|b| *b == 0xaa));

        assert!(hex_to_sha512("").is_none());
        assert!(hex_to_sha512(&"ab".repeat(63)).is_none(), "126 chars");
        assert!(hex_to_sha512(&"ab".repeat(65)).is_none(), "130 chars");
        assert!(hex_to_sha512(&"z".repeat(128)).is_none(), "non-hex");
        // Mixed case is accepted.
        let mixed = "AB".repeat(64);
        assert!(hex_to_sha512(&mixed).is_some());
    }

    // -- merge / dedupe / sort ------------------------------------------------

    #[test]
    fn merge_dedupes_by_normalized_title_keeping_more_downloads() {
        let a = FakeSource::hit("Modrinth", "Sodium", 100, "sodium");
        let b1 = FakeSource::hit("CurseForge", "sodium", 500, "233241");
        let b2 = FakeSource::hit("CurseForge", "Lithium", 200, "lithium");
        let merged = merge_catalog_hits([a, b1, b2]);
        assert_eq!(merged.len(), 2, "the two Sodium hits collapse to one");
        assert_eq!(merged[0].title, "sodium");
        assert_eq!(merged[0].downloads, 500, "the more-downloaded entry wins");
        assert_eq!(merged[0].source, "CurseForge");
        assert_eq!(merged[0].version_key, "233241");
        assert_eq!(merged[1].title, "Lithium");
    }

    #[test]
    fn merge_tie_prefers_modrinth() {
        let a = FakeSource::hit("Modrinth", "Sodium", 100, "sodium");
        let b = FakeSource::hit("CurseForge", "Sodium", 100, "233241");
        let merged = merge_catalog_hits([b, a]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].source, "Modrinth");
        assert_eq!(merged[0].version_key, "sodium");
    }

    #[test]
    fn merge_sorts_by_downloads_descending_deterministically() {
        let hits = [
            FakeSource::hit("Modrinth", "C Mod", 5, "c"),
            FakeSource::hit("CurseForge", "A Mod", 50, "a"),
            FakeSource::hit("Modrinth", "Z Mod", 50, "z"),
            FakeSource::hit("CurseForge", "B Mod", 500, "b"),
        ];
        let merged = merge_catalog_hits(hits);
        assert_eq!(
            merged.iter().map(|h| h.title.as_str()).collect::<Vec<_>>(),
            ["B Mod", "A Mod", "Z Mod", "C Mod"],
            "downloads desc; ties by (normalized) title asc"
        );
        assert_eq!(
            merged.iter().map(|h| h.downloads).collect::<Vec<_>>(),
            [500, 50, 50, 5]
        );
    }

    // -- catalog: concurrent search + routing ---------------------------------

    #[tokio::test]
    async fn search_all_queries_every_source_and_merges() {
        let calls = Arc::new(AtomicUsize::new(0));
        let a = Arc::new(FakeSource {
            source_name: "Modrinth",
            hits: vec![FakeSource::hit("Modrinth", "Sodium", 10, "sodium")],
            versions: vec![],
            search_calls: Arc::clone(&calls),
        }) as Arc<dyn CatalogSource>;
        let b_calls = Arc::clone(&calls);
        let b = Arc::new(FakeSource {
            source_name: "CurseForge",
            hits: vec![
                FakeSource::hit("CurseForge", "Lithium", 900, "lithium"),
                FakeSource::hit("CurseForge", "Sodium", 10, "233241"),
            ],
            versions: vec![],
            search_calls: b_calls,
        }) as Arc<dyn CatalogSource>;

        let catalog = Catalog::new(vec![a, b]);
        let merged = catalog
            .search_all("sodium", Some("1.21.11"), CatalogKind::Mod)
            .await;

        assert_eq!(calls.load(Ordering::SeqCst), 2, "both sources were queried");
        // Lithium (900) first, then the deduplicated Sodium (10, Modrinth
        // wins the download tie).
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].title, "Lithium");
        assert_eq!(merged[1].title, "Sodium");
        assert_eq!(merged[1].source, "Modrinth");
        assert_eq!(merged[1].key, "sodium");
    }

    #[tokio::test]
    async fn the_mod_itself_comes_first_and_its_maintained_copy_wins() {
        let hit = |source, title: &str, downloads, game: &str| CatalogHit {
            game_versions: vec![game.into()],
            ..FakeSource::hit(source, title, downloads, title)
        };
        let fake = |source_name, hits| -> Arc<dyn CatalogSource> {
            Arc::new(VersionedSource {
                name: source_name,
                hits,
                fail: false,
            })
        };
        let catalog = Catalog::new(vec![
            fake(
                "Modrinth",
                vec![
                    hit("Modrinth", "Colonies", 900, "1.18.2"),
                    hit("Modrinth", "Colonies Addon", 500, "1.21.1"),
                ],
            ),
            fake("LDTTeam", vec![hit("LDTTeam", "Colonies", 0, "1.21.1")]),
        ]);
        let found = catalog
            .search("colonies", Some("1.21.1"), CatalogKind::Mod)
            .await;
        assert_eq!(found.hits[0].source, "LDTTeam");
        assert_eq!(found.hits[1].title, "Colonies Addon");
        let other = catalog
            .search("colonies", Some("26.4"), CatalogKind::Mod)
            .await;
        assert_eq!(other.other_versions[0].source, "LDTTeam");
    }

    #[tokio::test]
    async fn a_loader_hides_projects_and_files_for_other_loaders() {
        let with_loaders = |title: &str, loaders: &[&str]| CatalogHit {
            loaders: loaders.iter().map(|l| l.to_string()).collect(),
            game_versions: vec!["1.21.1".into()],
            ..FakeSource::hit("Modrinth", title, 1, title)
        };
        let file = |number: &str, loaders: &[&str]| CatalogVersionFile {
            loaders: loaders.iter().map(|l| l.to_string()).collect(),
            ..FakeSource::version("jei", "jei", number, &["1.21.1"])
        };
        let catalog = Catalog::new(vec![Arc::new(FakeSource {
            source_name: "Modrinth",
            hits: vec![
                with_loaders("jei", &["fabric", "neoforge"]),
                with_loaders("jei fabric", &["fabric"]),
                with_loaders("jei unknown", &[]),
            ],
            versions: vec![file("2-fabric", &["fabric"]), file("1-neo", &["neoforge"])],
            search_calls: Arc::new(AtomicUsize::new(0)),
        })])
        .with_loader(Some("neoforge"));

        let out = catalog
            .search("jei", Some("1.21.1"), CatalogKind::Mod)
            .await;
        let mut titles: Vec<&str> = out.hits.iter().map(|h| h.title.as_str()).collect();
        titles.sort();
        assert_eq!(titles, ["jei", "jei unknown"]);
        let versions = catalog.get_versions(&with_loaders("jei", &[])).await;
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0].version_number, "1-neo");

        let project = LinkedProject {
            hit: with_loaders("Old", &["forge"]),
            kind: LinkKind::Mod,
        };
        let linked = catalog.place_linked(project, Some("1.21.1"), CatalogKind::Mod, "Modrinth");
        assert!(linked.hits.is_empty());
        assert_eq!(
            linked.notice.as_deref(),
            Some("“Old” on Modrinth has no NeoForge version (only Forge).")
        );
    }

    #[tokio::test]
    async fn get_versions_routes_by_source_badge() {
        let a = Arc::new(FakeSource {
            source_name: "Modrinth",
            hits: vec![],
            versions: vec![FakeSource::version("Sodium", "sodium", "0.9", &["1.21.11"])],
            search_calls: Arc::new(AtomicUsize::new(0)),
        }) as Arc<dyn CatalogSource>;
        let b = Arc::new(FakeSource {
            source_name: "CurseForge",
            hits: vec![],
            versions: vec![FakeSource::version(
                "Sodium",
                "233241",
                "0.5.8",
                &["1.20.4"],
            )],
            search_calls: Arc::new(AtomicUsize::new(0)),
        }) as Arc<dyn CatalogSource>;
        let catalog = Catalog::new(vec![a, b]);

        let mr_hit = FakeSource::hit("Modrinth", "Sodium", 1, "sodium");
        let cf_hit = FakeSource::hit("CurseForge", "Sodium", 1, "233241");
        let ghost = FakeSource::hit("Unknown", "Sodium", 1, "x");

        let v = catalog.get_versions(&mr_hit).await;
        assert_eq!(v[0].file_name, "sodium-0.9.jar");
        let v = catalog.get_versions(&cf_hit).await;
        assert_eq!(v[0].file_name, "233241-0.5.8.jar");
        assert!(catalog.get_versions(&ghost).await.is_empty());
    }

    #[tokio::test]
    async fn failing_source_yields_nothing_and_does_not_break_the_other() {
        // A source whose canned list is empty simulates a failed search
        // (the real impls log + return empty on error the same way).
        let dead = Arc::new(FakeSource {
            source_name: "Modrinth",
            hits: vec![],
            versions: vec![],
            search_calls: Arc::new(AtomicUsize::new(0)),
        }) as Arc<dyn CatalogSource>;
        let alive = Arc::new(FakeSource {
            source_name: "CurseForge",
            hits: vec![FakeSource::hit("CurseForge", "Sodium", 7, "233241")],
            versions: vec![],
            search_calls: Arc::new(AtomicUsize::new(0)),
        }) as Arc<dyn CatalogSource>;
        let catalog = Catalog::new(vec![dead, alive]);
        let merged = catalog.search_all("sodium", None, CatalogKind::Mod).await;
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].source, "CurseForge");
    }

    #[test]
    fn from_settings_enables_curseforge_only_with_a_key() {
        let mut settings = Settings::default();
        assert!(settings.curseforge_api_key.is_none());
        let catalog = Catalog::from_settings(&settings);
        assert_eq!(catalog.source_names(), vec!["Modrinth", "LDTTeam"]);

        settings.curseforge_api_key = Some("some-key".to_string());
        let catalog = Catalog::from_settings(&settings);
        assert_eq!(
            catalog.source_names(),
            vec!["Modrinth", "LDTTeam", "CurseForge"]
        );

        // A blank key counts as no key.
        settings.curseforge_api_key = Some("   ".to_string());
        assert_eq!(
            Catalog::from_settings(&settings).source_names(),
            vec!["Modrinth", "LDTTeam"]
        );

        assert!(Catalog::new(vec![]).is_empty());
    }

    // -- version picking -------------------------------------------------------

    #[test]
    fn pick_version_prefers_the_newest_compatible() {
        let versions = vec![
            FakeSource::version("Sodium", "sodium", "0.9.2", &["26.3"]),
            FakeSource::version("Sodium", "sodium", "0.9.1", &["1.21.11", "1.21"]),
            FakeSource::version("Sodium", "sodium", "0.5", &["1.20.1"]),
        ];
        assert_eq!(
            pick_version(&versions, Some("1.21.11"))
                .unwrap()
                .version_number,
            "0.9.1"
        );
        assert_eq!(
            pick_version(&versions, Some("1.21"))
                .unwrap()
                .version_number,
            "0.9.1"
        );
        // Candidate of the same base version counts as compatible.
        assert_eq!(
            pick_version(&versions, Some("26.3-rc-2"))
                .unwrap()
                .version_number,
            "0.9.2"
        );
        // No game version → newest overall.
        assert_eq!(
            pick_version(&versions, None).unwrap().version_number,
            "0.9.2"
        );
        assert_eq!(
            pick_version(&versions, Some("  ")).unwrap().version_number,
            "0.9.2"
        );
        // Nothing compatible → newest overall, not an error.
        assert_eq!(
            pick_version(&versions, Some("1.16.5"))
                .unwrap()
                .version_number,
            "0.9.2"
        );
        // A file with no game_versions supports nothing.
        let blank = FakeSource::version("Sodium", "sodium", "x", &[]);
        assert_eq!(
            pick_version(&[blank], Some("1.21.11"))
                .unwrap()
                .version_number,
            "x"
        );
        assert!(pick_version(&[], None).is_none());
    }

    // -- source mappings against the recorded fixtures -------------------------

    #[test]
    fn hit_from_modrinth_maps_the_fixture_shape() {
        let page: crate::mods::modrinth::MrSearchResponse =
            serde_json::from_str(&fixture(FIXTURES_MR, "search_sodium.json")).unwrap();
        let hit = hit_from_modrinth(&page.hits[0]);
        assert_eq!(hit.key, "sodium");
        assert_eq!(hit.title, "Sodium");
        assert_eq!(hit.source, "Modrinth");
        assert_eq!(hit.version_key, "sodium");
        assert_eq!(hit.downloads, 250_747_268);
        assert!(hit.icon_url.is_some());
        // The markdown description is reduced to one line.
        assert!(!hit.description.contains('\n'));
        assert!(!hit.description.is_empty());
    }

    #[test]
    fn versions_from_modrinth_maps_files_and_hashes() {
        let versions: Vec<MrVersion> =
            serde_json::from_str(&fixture(FIXTURES_MR, "project_versions_sodium.json")).unwrap();
        let files = versions_from_modrinth("Sodium", "sodium", &versions);
        assert_eq!(files.len(), 2);

        let latest = &files[0];
        assert_eq!(latest.file_name, "sodium-neoforge-0.9.2+mc26.3.jar");
        assert!(latest.download_url.starts_with("https://cdn.modrinth.com/"));
        assert_eq!(latest.version_number, "mc26.3-0.9.2-neoforge");
        assert!(latest.display_name.is_some());
        assert_eq!(latest.game_versions, vec!["26.3".to_string()]);
        assert_eq!(latest.size_bytes, Some(1_208_169));
        assert!(matches!(
            latest.source,
            ModSource::Modrinth { ref slug } if slug == "sodium"
        ));
        assert_eq!(latest.project_name, "Sodium");
        // The hex from the API round-trips through the raw-digest parse.
        let original_hex = versions[0].sha512().expect("fixture carries a sha512");
        assert!(original_hex.starts_with("f5b62730bbee7d11"));
        let raw = latest.sha512.expect("sha512 present");
        assert_eq!(hex_to_sha512(original_hex), Some(raw));

        // The mod/pack entries point at the right file and source.
        let entry = latest.mod_entry();
        assert_eq!(entry.file, latest.file_name);
        assert_eq!(entry.project_name, "Sodium");
        let pack = latest.pack_entry();
        assert_eq!(pack.file, latest.file_name);
    }

    #[test]
    fn suggested_game_version_is_the_newest_release() {
        let hit = |versions: &[&str]| CatalogHit {
            game_versions: versions.iter().map(|v| v.to_string()).collect(),
            ..Default::default()
        };
        // Unordered (CurseForge) lists still pick the newest release.
        assert_eq!(
            hit(&["1.20.1", "1.21.1", "1.19.2"])
                .suggested_game_version()
                .as_deref(),
            Some("1.21.1")
        );
        // Numeric, not lexical: 1.21.10 > 1.21.9; year ids > 1.x.
        assert_eq!(
            hit(&["1.21.9", "1.21.10"])
                .suggested_game_version()
                .as_deref(),
            Some("1.21.10")
        );
        assert_eq!(
            hit(&["1.21.11", "26.3", "26.4-rc-1", "26w10a"])
                .suggested_game_version()
                .as_deref(),
            Some("26.3")
        );
        // Snapshots / candidates only, or nothing: no suggestion.
        assert_eq!(hit(&["24w14a", "1.21-rc1"]).suggested_game_version(), None);
        assert_eq!(hit(&[]).suggested_game_version(), None);
    }

    #[test]
    fn release_keys_and_downgrades() {
        assert_eq!(release_version_key("1.21.1"), Some(vec![1, 21, 1]));
        assert_eq!(release_version_key(" 26.3 "), Some(vec![26, 3]));
        assert_eq!(release_version_key("26.3-rc-2"), None);
        assert_eq!(release_version_key("24w14a"), None);
        assert_eq!(release_version_key("1"), None);
        assert!(is_downgrade("1.21.11", "1.20.1"));
        assert!(is_downgrade("26.3", "1.21.11"));
        assert!(!is_downgrade("1.20.1", "1.21.1"));
        assert!(!is_downgrade("1.21.1", "1.21.1"));
        assert!(!is_downgrade("26.3-rc-2", "26.3"));
        assert!(!is_downgrade("24w14a", "1.20.1"));
    }

    #[test]
    fn version_file_supports_game_counts_candidates() {
        let vf = FakeSource::version("Sodium", "sodium", "0.9.2", &["26.3", "1.21.11"]);
        assert!(vf.supports_game("26.3"));
        assert!(vf.supports_game("26.3-rc-2"));
        assert!(vf.supports_game("1.21.11"));
        assert!(!vf.supports_game("1.20.1"));
    }

    #[test]
    fn hit_and_versions_from_curseforge_map_the_fixture_shape() {
        let page: crate::mods::curseforge::CfSearchResponse =
            serde_json::from_str(&fixture(FIXTURES_CF, "search_minecolonies.json")).unwrap();
        let hit = hit_from_curseforge(&page.data[0]);
        assert_eq!(hit.key, "minecolonies");
        assert_eq!(hit.title, "MineColonies");
        assert_eq!(hit.source, "CurseForge");
        assert_eq!(hit.version_key, "245506");
        assert_eq!(hit.downloads, 57_324_810);
        assert_eq!(hit.game_versions, vec!["1.21.1", "1.20.1", "1.19.2"]);
        assert_eq!(hit.loaders, vec!["neoforge", "forge"]);
        assert!(hit.supports_game("1.21.1"));
        assert!(!hit.supports_game("26.3"));

        let page: crate::mods::curseforge::CfFilesResponse =
            serde_json::from_str(&fixture(FIXTURES_CF, "files_minecolonies.json")).unwrap();
        let files = versions_from_curseforge("MineColonies", 245506, &page.data);
        // The third file has no download URL (distribution disallowed).
        assert_eq!(files.len(), 2);
        let first = &files[0];
        assert_eq!(first.file_name, "minecolonies-1.1.950-1.20.1.jar");
        assert_eq!(
            first.download_url,
            "https://edge.forgecdn.net/files/5990/1/minecolonies-1.1.950-1.20.1.jar"
        );
        assert_eq!(first.version_number, "minecolonies-1.1.950-1.20.1");
        assert_eq!(
            first.display_name.as_deref(),
            Some("minecolonies-1.1.950-1.20.1.jar")
        );
        // Loader / side tags are not Minecraft versions.
        assert_eq!(first.game_versions, vec!["1.20.1".to_string()]);
        assert_eq!(first.size_bytes, Some(22_145_020));
        assert!(first.sha512.is_none(), "CurseForge provides no sha512");
        assert_eq!(first.dependencies, ["254268"], "238222 is optional");
        assert!(matches!(
            first.source,
            ModSource::CurseForge { id } if id == 245506
        ));
        // pick_version finds the file for the requested version.
        let picked = pick_version(&files, Some("1.21.1")).unwrap();
        assert_eq!(picked.file_name, "minecolonies-1.1.1020-1.21.1.jar");
    }

    #[test]
    fn curseforge_file_name_falls_back_to_generated_name() {
        let file: CfFile = serde_json::from_value(serde_json::json!({
            "id": 7,
            "downloadUrl": "https://edge.forgecdn.net/files/1/2/?sig=x"
        }))
        .unwrap();
        // No fileName and no usable URL segment → generated name.
        let files = versions_from_curseforge("P", 7, std::slice::from_ref(&file));
        assert_eq!(files[0].file_name, "cf-7-7.jar");
    }

    /// A source that filters by game version like the real APIs, or
    /// fails like Modrinth's HTTP 522.
    struct VersionedSource {
        name: &'static str,
        hits: Vec<CatalogHit>,
        fail: bool,
    }

    #[async_trait]
    impl CatalogSource for VersionedSource {
        fn name(&self) -> &'static str {
            self.name
        }

        async fn search(&self, q: &str, gv: Option<&str>, k: CatalogKind) -> Vec<CatalogHit> {
            self.try_search(q, gv, None, k).await.unwrap_or_default()
        }

        async fn try_search(
            &self,
            _query: &str,
            game_version: Option<&str>,
            _loader: Option<&str>,
            _kind: CatalogKind,
        ) -> Result<Vec<CatalogHit>, String> {
            if self.fail {
                return Err(format!(
                    "{} returned HTTP 522 for https://api.example/search",
                    self.name
                ));
            }
            Ok(self
                .hits
                .iter()
                .filter(|h| game_version.is_none_or(|gv| h.supports_game(gv)))
                .cloned()
                .collect())
        }

        async fn get_versions(&self, _hit: &CatalogHit) -> Vec<CatalogVersionFile> {
            Vec::new()
        }
    }

    fn versioned_hit(title: &str, versions: &[&str], loaders: &[&str]) -> CatalogHit {
        CatalogHit {
            key: normalized_title(title),
            title: title.to_string(),
            source: "CurseForge".to_string(),
            version_key: title.to_lowercase(),
            game_versions: versions.iter().map(|v| v.to_string()).collect(),
            loaders: loaders.iter().map(|v| v.to_string()).collect(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn search_reports_failures_and_name_matches_for_other_versions() {
        let catalog = Catalog::new(vec![
            Arc::new(VersionedSource {
                name: "Modrinth",
                hits: Vec::new(),
                fail: true,
            }),
            Arc::new(VersionedSource {
                name: "CurseForge",
                hits: vec![
                    {
                        // More popular than the main mod, but a worse name match.
                        let mut addon =
                            versioned_hit("MineColonies: Block Party Addon", &["1.21.1"], &[]);
                        addon.downloads = 1_000_000;
                        addon
                    },
                    versioned_hit(
                        "MineColonies",
                        &["1.21.1", "1.20.1"],
                        &["neoforge", "forge"],
                    ),
                    versioned_hit("Colony Tweaks", &["26.3"], &["fabric"]),
                    versioned_hit("Unrelated Mod", &["1.18.2"], &[]),
                ],
                fail: false,
            }),
        ]);

        let out = catalog
            .search("colonies", Some("26.3"), CatalogKind::Mod)
            .await;
        // Only the 26.3-compatible project is installable...
        let titles: Vec<&str> = out.hits.iter().map(|h| h.title.as_str()).collect();
        assert_eq!(titles, vec!["Colony Tweaks"]);
        // ...MineColonies is explained instead of silently missing, and
        // the unrelated project (no name match) is not listed.
        // The closest name comes first, even with fewer downloads.
        assert_eq!(out.other_versions.len(), 2);
        assert_eq!(out.other_versions[0].title, "MineColonies");
        assert_eq!(
            out.other_versions[1].title,
            "MineColonies: Block Party Addon"
        );
        assert_eq!(
            out.other_versions[0].support_line(),
            "Supports Minecraft 1.21.1, 1.20.1 · NeoForge, Forge"
        );
        // The failing source is reported, not swallowed.
        assert_eq!(out.failures.len(), 1);
        assert_eq!(out.failures[0].source, "Modrinth");
        assert_eq!(
            out.failures[0].summary(),
            "Modrinth is not responding right now (HTTP 522)"
        );

        // Without a game version nothing is "for other versions".
        let out = catalog.search("colonies", None, CatalogKind::Mod).await;
        assert_eq!(out.hits.len(), 4);
        assert!(out.other_versions.is_empty());
    }

    #[test]
    fn title_matching_ignores_case_spaces_and_punctuation() {
        assert!(title_matches_query("Minecolonies", "colonies"));
        assert!(title_matches_query("MineColonies", "mine colonies"));
        assert!(title_matches_query("Sodium", "Sodium!"));
        assert!(!title_matches_query("Sodium", "lithium"));
        assert!(!title_matches_query("Sodium", "  "));
    }

    #[test]
    fn source_failure_summaries() {
        let f = |message: &str| SourceFailure {
            source: "Modrinth",
            message: message.to_string(),
        };
        assert_eq!(
            f("Modrinth returned HTTP 522 for https://api.modrinth.com/v2/search?q").summary(),
            "Modrinth is not responding right now (HTTP 522)"
        );
        assert!(f("CurseForge returned HTTP 403 for x")
            .summary()
            .contains("API key"));
        assert_eq!(
            f("HTTP request to x failed: connection refused").summary(),
            "Modrinth could not be reached"
        );
    }

    // -- kind ------------------------------------------------------------------

    #[test]
    fn kind_labels_and_wire_values() {
        assert_eq!(CatalogKind::Mod.as_str(), "mod");
        assert_eq!(CatalogKind::Mod.label(), "mods");
        assert_eq!(CatalogKind::ResourcePack.as_str(), "resourcepack");
        assert_eq!(CatalogKind::ResourcePack.label(), "resource packs");
        assert_eq!(CatalogKind::default(), CatalogKind::Mod);
    }

    // -- Pasted project links ------------------------------------------------

    /// A source that resolves links from a fixed table and records every
    /// lookup and text search.
    struct LinkSource {
        name: &'static str,
        projects: Vec<(&'static str, LinkedProject)>,
        searchable: Vec<CatalogHit>,
        fail: bool,
        calls: std::sync::Mutex<Vec<String>>,
    }

    impl LinkSource {
        fn new(name: &'static str, projects: Vec<(&'static str, LinkedProject)>) -> Arc<Self> {
            Arc::new(Self {
                name,
                projects,
                searchable: Vec::new(),
                fail: false,
                calls: Default::default(),
            })
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl CatalogSource for LinkSource {
        fn name(&self) -> &'static str {
            self.name
        }

        async fn search(&self, q: &str, gv: Option<&str>, _k: CatalogKind) -> Vec<CatalogHit> {
            self.calls.lock().unwrap().push(format!("search:{q}"));
            self.searchable
                .iter()
                .filter(|h| gv.is_none_or(|gv| h.supports_game(gv)))
                .cloned()
                .collect()
        }

        async fn get_versions(&self, _hit: &CatalogHit) -> Vec<CatalogVersionFile> {
            Vec::new()
        }

        async fn lookup(
            &self,
            link: &ProjectLink,
            _wanted: CatalogKind,
        ) -> Result<Option<LinkedProject>, String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("lookup:{}", link.project));
            if self.fail {
                return Err(format!(
                    "{} returned HTTP 503 for https://api.example",
                    self.name
                ));
            }
            Ok(self
                .projects
                .iter()
                .find(|(slug, _)| *slug == link.project)
                .map(|(_, p)| p.clone()))
        }
    }

    fn linked(title: &str, source: &str, versions: &[&str], kind: LinkKind) -> LinkedProject {
        let mut hit = versioned_hit(title, versions, &["neoforge"]);
        hit.source = source.to_string();
        LinkedProject { hit, kind }
    }

    const MINECOLONIES_URL: &str = "https://www.curseforge.com/minecraft/mc-mods/minecolonies";

    #[tokio::test]
    async fn several_links_are_looked_up_together() {
        let project = |title, source| linked(title, source, &["1.21.1"], LinkKind::Mod);
        let cf = LinkSource::new(
            "CurseForge",
            vec![("minecolonies", project("MineColonies", "CurseForge"))],
        );
        let mr = LinkSource::new("Modrinth", vec![("jei", project("JEI", "Modrinth"))]);
        let catalog = Catalog::new(vec![mr, cf]);
        let query = format!(
            "{MINECOLONIES_URL} https://modrinth.com/mod/jei https://modrinth.com/modpack/fo"
        );
        let out = catalog
            .search(&query, Some("1.21.1"), CatalogKind::Mod)
            .await;
        let sources: Vec<&str> = out.hits.iter().map(|hit| hit.source.as_str()).collect();
        assert_eq!(sources, ["CurseForge", "Modrinth"]);
        assert_eq!(out.linked, ["minecolonies", "jei"]);
        let notice = out.notice.unwrap();
        assert!(
            notice.starts_with("fo: That link is for a modpack"),
            "{notice}"
        );
    }

    #[tokio::test]
    async fn a_curseforge_link_resolves_that_exact_project() {
        let cf = LinkSource::new(
            "CurseForge",
            vec![(
                "minecolonies",
                linked(
                    "MineColonies",
                    "CurseForge",
                    &["1.21.1", "1.20.1"],
                    LinkKind::Mod,
                ),
            )],
        );
        let mr = LinkSource::new("Modrinth", Vec::new());
        let catalog = Catalog::new(vec![mr.clone(), cf.clone()]);

        let out = catalog
            .search(MINECOLONIES_URL, Some("1.21.1"), CatalogKind::Mod)
            .await;
        assert!(out.from_link);
        assert_eq!(out.notice, None);
        assert_eq!(out.hits.len(), 1);
        assert_eq!(out.hits[0].title, "MineColonies");
        assert!(out.other_versions.is_empty());
        // Only the linked database was asked, and no text search ran.
        assert_eq!(cf.calls(), vec!["lookup:minecolonies"]);
        assert!(mr.calls().is_empty());

        // For a version the project lacks it is offered for switching.
        let out = catalog
            .search(MINECOLONIES_URL, Some("26.3"), CatalogKind::Mod)
            .await;
        assert!(out.hits.is_empty());
        assert_eq!(out.other_versions.len(), 1);
        assert_eq!(
            out.other_versions[0].suggested_game_version().as_deref(),
            Some("1.21.1")
        );
    }

    #[tokio::test]
    async fn a_modrinth_link_resolves_and_plain_words_still_search() {
        let mr = LinkSource::new(
            "Modrinth",
            vec![(
                "sodium",
                linked("Sodium", "Modrinth", &["1.21.1"], LinkKind::Mod),
            )],
        );
        let catalog = Catalog::new(vec![mr.clone()]);
        let out = catalog
            .search("modrinth.com/mod/sodium", None, CatalogKind::Mod)
            .await;
        assert_eq!(out.hits.len(), 1);
        assert_eq!(out.hits[0].source, "Modrinth");

        let out = catalog.search("sodium", None, CatalogKind::Mod).await;
        assert!(!out.from_link);
        assert_eq!(mr.calls(), vec!["lookup:sodium", "search:sodium"]);
    }

    #[tokio::test]
    async fn link_problems_are_explained() {
        let mr = LinkSource::new(
            "Modrinth",
            vec![
                (
                    "fresh-animations",
                    linked(
                        "Fresh Animations",
                        "Modrinth",
                        &["1.21.1"],
                        LinkKind::ResourcePack,
                    ),
                ),
                (
                    "fabulously-optimized",
                    linked(
                        "Fabulously Optimized",
                        "Modrinth",
                        &["1.21.1"],
                        LinkKind::Unsupported("modpack"),
                    ),
                ),
            ],
        );
        let catalog = Catalog::new(vec![mr.clone()]);

        // Page type from the URL: no lookup needed.
        let out = catalog
            .search(
                "https://modrinth.com/modpack/fabulously-optimized",
                None,
                CatalogKind::Mod,
            )
            .await;
        assert!(out.hits.is_empty());
        assert!(
            out.notice.as_deref().unwrap().contains("a modpack"),
            "{:?}",
            out.notice
        );
        let out = catalog
            .search(
                "https://modrinth.com/resourcepack/fresh-animations",
                None,
                CatalogKind::Mod,
            )
            .await;
        assert!(out
            .notice
            .as_deref()
            .unwrap()
            .contains("Browse Resource Packs"));
        assert!(mr.calls().is_empty());

        // Page type from the API (`/project/` links).
        let out = catalog
            .search(
                "https://modrinth.com/project/fabulously-optimized",
                None,
                CatalogKind::Mod,
            )
            .await;
        assert!(out.hits.is_empty());
        assert!(
            out.notice.as_deref().unwrap().contains("is a modpack"),
            "{:?}",
            out.notice
        );
        let out = catalog
            .search(
                "https://modrinth.com/project/fresh-animations",
                None,
                CatalogKind::ResourcePack,
            )
            .await;
        assert_eq!(out.hits.len(), 1);

        // Unknown project.
        let out = catalog
            .search(
                "https://modrinth.com/mod/no-such-mod",
                None,
                CatalogKind::Mod,
            )
            .await;
        assert!(out.hits.is_empty());
        assert!(out
            .notice
            .as_deref()
            .unwrap()
            .contains("no project “no-such-mod”"));

        // Not a project page.
        let out = catalog
            .search("https://modrinth.com/mods?q=x", None, CatalogKind::Mod)
            .await;
        assert!(out
            .notice
            .as_deref()
            .unwrap()
            .contains("doesn't point to a project"));
    }

    #[tokio::test]
    async fn a_failed_lookup_is_a_source_failure() {
        let mr = Arc::new(LinkSource {
            fail: true,
            ..Arc::into_inner(LinkSource::new("Modrinth", Vec::new())).unwrap()
        });
        let catalog = Catalog::new(vec![mr]);
        let out = catalog
            .search("https://modrinth.com/mod/sodium", None, CatalogKind::Mod)
            .await;
        assert_eq!(out.failures.len(), 1);
        assert_eq!(out.failures[0].source, "Modrinth");
        assert_eq!(out.notice, None);
    }

    #[tokio::test]
    async fn curseforge_links_without_a_key_fall_back_to_modrinth() {
        // Same slug exists on Modrinth.
        let mr = LinkSource::new(
            "Modrinth",
            vec![(
                "minecolonies",
                linked("MineColonies", "Modrinth", &["1.18.2"], LinkKind::Mod),
            )],
        );
        let catalog = Catalog::new(vec![mr.clone()]);
        let out = catalog
            .search(MINECOLONIES_URL, Some("1.21.1"), CatalogKind::Mod)
            .await;
        assert_eq!(out.other_versions.len(), 1, "1.18.2 only → other versions");
        let notice = out.notice.unwrap();
        assert!(notice.contains("CurseForge API key"), "{notice}");
        assert!(
            notice.contains("Found “MineColonies” on Modrinth"),
            "{notice}"
        );

        // Slug not on Modrinth: its words are searched there instead.
        let mr = Arc::new(LinkSource {
            searchable: vec![versioned_hit("Just Enough Items", &["1.21.1"], &[])],
            ..Arc::into_inner(LinkSource::new("Modrinth", Vec::new())).unwrap()
        });
        let catalog = Catalog::new(vec![mr.clone()]);
        let out = catalog
            .search(
                "https://www.curseforge.com/minecraft/mc-mods/just-enough-items",
                Some("1.21.1"),
                CatalogKind::Mod,
            )
            .await;
        // (The second search is the unfiltered "other versions" one.)
        assert_eq!(
            mr.calls(),
            vec![
                "lookup:just-enough-items",
                "search:just enough items",
                "search:just enough items"
            ]
        );
        assert_eq!(out.hits.len(), 1);
        assert!(!out.from_link, "a text search: nothing is auto-ticked");
        assert!(out
            .notice
            .unwrap()
            .contains("Showing Modrinth results for “just enough items”"));
    }

    #[tokio::test]
    async fn links_to_other_sites_search_the_name() {
        let mr = Arc::new(LinkSource {
            searchable: vec![versioned_hit("Sodium", &["1.21.1"], &[])],
            ..Arc::into_inner(LinkSource::new("Modrinth", Vec::new())).unwrap()
        });
        let catalog = Catalog::new(vec![mr.clone()]);
        let out = catalog
            .search(
                "https://github.com/CaffeineMC/sodium",
                None,
                CatalogKind::Mod,
            )
            .await;
        assert_eq!(mr.calls(), vec!["search:sodium"]);
        assert_eq!(out.hits.len(), 1);
        assert!(out
            .notice
            .unwrap()
            .contains("can't read links from github.com"));
    }

    #[test]
    fn project_kinds_from_the_apis() {
        assert_eq!(modrinth_project_kind("mod"), LinkKind::Mod);
        assert_eq!(
            modrinth_project_kind("resourcepack"),
            LinkKind::ResourcePack
        );
        assert_eq!(
            modrinth_project_kind("modpack"),
            LinkKind::Unsupported("modpack")
        );
        assert_eq!(curseforge_class_kind(Some(6)), LinkKind::Mod);
        assert_eq!(curseforge_class_kind(Some(12)), LinkKind::ResourcePack);
        assert_eq!(
            curseforge_class_kind(Some(4471)),
            LinkKind::Unsupported("modpack")
        );
        assert_eq!(curseforge_class_kind(None), LinkKind::Unknown);
    }

    #[test]
    fn hit_from_modrinth_project_maps_the_fixture() {
        let project: MrProject =
            serde_json::from_str(&fixture(FIXTURES_MR, "project_sodium.json")).unwrap();
        let hit = hit_from_modrinth_project(&project);
        assert_eq!(hit.source, "Modrinth");
        assert_eq!(hit.version_key, project.slug);
        assert_eq!(hit.game_versions.first(), project.game_versions.last());
    }
}
