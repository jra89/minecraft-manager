//! Client for the CurseForge API (<https://api.curseforge.com>).
//!
//! CurseForge is the app's second mod database. Unlike Modrinth, it is not
//! public: every request needs an API key in the `x-api-key` header. The
//! key is optional app configuration (`Settings::curseforge_api_key`); when
//! it is not set, the client is *unavailable* — every call returns
//! [`CurseForgeError::Unavailable`] without touching the network, so the
//! app degrades gracefully to Modrinth-only and keeps fully working.
//!
//! Endpoints covered:
//!
//! - `GET /v1/mods/search?gameId=432&classId={6|12}&searchFilter={q}
//!   &sortField=2&sortOrder=desc&pageSize=20[&gameVersion={v}]` — search
//!   mods (class 6) or resource packs (class 12), most popular first
//! - `GET /v1/mods/{id}` and `GET /v1/mods/search?gameId=432&slug={slug}`
//!   — one project by id or by page slug (for pasted project links)
//! - `GET /v1/mods/{id}/files?pageSize=50[&gameVersion={v}]` — files of a
//!   project (newest first)
//! - file downloads — streamed to a temporary sibling file and atomically
//!   renamed into place. CurseForge provides sha1/md5 hashes but no
//!   sha512, so the installer cannot verify them like Modrinth files; an
//!   existing destination file is assumed complete and skipped. Files of
//!   projects whose authors disallow third-party downloads come without a
//!   `downloadUrl` and cannot be installed by the app.
//!
//! The public surface is deliberately shaped like [`super::modrinth`]:
//! [`CurseForgeClient::search`] and [`CurseForgeClient::project_versions`]
//! both take an optional Minecraft game version, and
//! [`CurseForgeClient::download_file`] takes a result row plus a
//! destination path — so a unified catalog can wrap both clients with the
//! same code.
//!
//! The unit tests below are offline and parse recorded response shapes
//! under `tests/fixtures/curseforge/`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use futures::TryStreamExt;
use serde::Deserialize;
use thiserror::Error;
use tokio::io::AsyncWriteExt;

/// Base URL of the CurseForge API.
pub const API_BASE_URL: &str = "https://api.curseforge.com";
/// CurseForge's game id for Minecraft.
pub const MINECRAFT_GAME_ID: u64 = 432;
/// CurseForge's class id for mods.
pub const MOD_CLASS_ID: u64 = 6;
/// CurseForge's class id for resource packs (`/minecraft/texture-packs/…`).
pub const RESOURCE_PACK_CLASS_ID: u64 = 12;
/// Number of search results (and version files) requested per page.
pub const PAGE_SIZE: u32 = 20;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors produced by the CurseForge client.
#[derive(Debug, Error)]
pub enum CurseForgeError {
    /// No API key is configured, so the source cannot be used. This is an
    /// expected, graceful state — the app still works via Modrinth.
    #[error("CurseForge source unavailable (no API key)")]
    Unavailable,
    #[error("HTTP request to {url} failed: {source}")]
    Http {
        url: String,
        #[source]
        source: reqwest::Error,
    },
    #[error("CurseForge returned HTTP {status} for {url}")]
    HttpStatus { url: String, status: u16 },
    #[error("failed to parse JSON from {url}: {source}")]
    Json {
        url: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("file '{0}' has no download URL")]
    NoFile(String),
}

/// Convenience result type for CurseForge client calls.
pub type Result<T> = std::result::Result<T, CurseForgeError>;

// ---------------------------------------------------------------------------
// API types
// ---------------------------------------------------------------------------

/// The project types the app searches CurseForge for.
///
/// CurseForge hosts many more categories (mods for other games, plugin
/// packs, ...), but the app only installs mods and resource packs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CfProjectType {
    Mod,
    ResourcePack,
}

impl CfProjectType {
    /// CurseForge's `classId` for this project type.
    pub fn class_id(self) -> u64 {
        match self {
            CfProjectType::Mod => MOD_CLASS_ID,
            CfProjectType::ResourcePack => RESOURCE_PACK_CLASS_ID,
        }
    }

    /// A stable short name (mirrors [`super::modrinth::MrProjectType::as_str`]).
    pub fn as_str(self) -> &'static str {
        match self {
            CfProjectType::Mod => "mod",
            CfProjectType::ResourcePack => "resourcepack",
        }
    }
}

impl std::fmt::Display for CfProjectType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Deserialize a count the API documents as a JSON *number* (it is
/// usually an integer, but may be sent as a float such as `1.2e7`).
fn de_count<'de, D: serde::Deserializer<'de>>(de: D) -> std::result::Result<u64, D::Error> {
    let value = Option::<serde_json::Number>::deserialize(de)?;
    Ok(value
        .and_then(|n| n.as_u64().or_else(|| n.as_f64().map(|f| f.max(0.0) as u64)))
        .unwrap_or(0))
}

/// A project's logo, as embedded in search results.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CfLogo {
    #[serde(default)]
    pub id: Option<u64>,
    /// URL of the (small) logo thumbnail.
    #[serde(default, alias = "thumbnail")]
    pub thumbnail_url: Option<String>,
    /// URL of the full-size logo.
    #[serde(default)]
    pub url: Option<String>,
}

/// A project's links.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CfLinks {
    /// The project page on curseforge.com.
    #[serde(default)]
    pub website_url: Option<String>,
}

/// One entry of a project's `latestFilesIndexes`: which Minecraft version
/// (and mod loader) the project has a recent file for.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CfFileIndex {
    #[serde(default)]
    pub game_version: String,
    #[serde(default)]
    pub file_id: Option<u64>,
    /// 0 Any, 1 Forge, 4 Fabric, 5 Quilt, 6 NeoForge.
    #[serde(default)]
    pub mod_loader: Option<u32>,
}

/// The name of a CurseForge `ModLoaderType` value.
pub fn mod_loader_name(id: u32) -> Option<&'static str> {
    match id {
        1 => Some("forge"),
        2 => Some("cauldron"),
        3 => Some("liteloader"),
        4 => Some("fabric"),
        5 => Some("quilt"),
        6 => Some("neoforge"),
        _ => None,
    }
}

/// The `ModLoaderType` value of a loader name.
fn mod_loader_id(name: &str) -> Option<u32> {
    (1..=6).find(|id| mod_loader_name(*id) == Some(name))
}

/// One project of a `GET /v1/mods/search` response (the API's `Mod`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CfMod {
    /// The project's numeric id — its identifier in the API.
    pub id: u64,
    pub name: String,
    /// Short description of the project.
    #[serde(default)]
    pub summary: String,
    /// Total download count (the API's `downloadCount`).
    #[serde(default, alias = "downloadCount", deserialize_with = "de_count")]
    pub downloads: u64,
    /// URL slug of the project page, when provided.
    #[serde(default)]
    pub slug: Option<String>,
    #[serde(default)]
    pub links: Option<CfLinks>,
    /// The project's logo (icon), when it has one.
    #[serde(default)]
    pub logo: Option<CfLogo>,
    /// Recent files per Minecraft version / loader.
    #[serde(default)]
    pub latest_files_indexes: Vec<CfFileIndex>,
    /// The project's class (6 = mod, 12 = resource pack, 4471 = modpack…).
    #[serde(default)]
    pub class_id: Option<u64>,
    /// `false` when the author opted out of third-party downloads: the
    /// API then returns no `downloadUrl` for the project's files.
    #[serde(default)]
    pub allow_mod_distribution: Option<bool>,
}

impl CfMod {
    /// Icon URL (the logo thumbnail) when the project has one.
    pub fn icon_url(&self) -> Option<&str> {
        self.logo
            .as_ref()
            .and_then(|logo| logo.thumbnail_url.as_deref())
    }

    /// The project page on curseforge.com, when known.
    pub fn website_url(&self) -> Option<&str> {
        self.links.as_ref().and_then(|l| l.website_url.as_deref())
    }

    /// Minecraft versions the project has recent files for, newest first,
    /// without duplicates (CurseForge lists them newest first).
    pub fn game_versions(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for index in &self.latest_files_indexes {
            if !index.game_version.is_empty() && !out.contains(&index.game_version) {
                out.push(index.game_version.clone());
            }
        }
        out
    }

    /// Mod loaders the project has recent files for.
    pub fn loaders(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for index in &self.latest_files_indexes {
            if let Some(name) = index.mod_loader.and_then(mod_loader_name) {
                if !out.iter().any(|l| l == name) {
                    out.push(name.to_string());
                }
            }
        }
        out
    }
}

/// A file hash; `algo` 1 = sha1, 2 = md5.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CfHash {
    #[serde(default)]
    pub value: String,
    #[serde(default)]
    pub algo: u32,
}

/// [`CfDependency::relation_type`] of mods the game does not start without.
pub const REQUIRED_DEPENDENCY: u32 = 3;

/// A file's dependency on another project.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CfDependency {
    pub mod_id: u64,
    /// 1 embedded library, 2 optional, 3 required, 4 tool,
    /// 5 incompatible, 6 include.
    #[serde(default)]
    pub relation_type: u32,
}

/// One file of a project, as returned by `GET /v1/mods/{id}/files` (the
/// API's `File`).
///
/// The accessors mirror [`super::modrinth::MrVersion`] so a unified
/// catalog can treat both sources the same way.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CfFile {
    /// The file's numeric id (unique across CurseForge).
    pub id: u64,
    /// The file's display name (e.g. `"minecolonies-1.1.1023-1.21.1"`).
    #[serde(default)]
    pub display_name: String,
    /// The file name to store the download under.
    #[serde(default)]
    pub file_name: String,
    /// The file's size in bytes (0 when the API omits it).
    #[serde(default, deserialize_with = "de_count")]
    pub file_length: u64,
    /// CDN download URL — `null` when the author disallows third-party
    /// downloads.
    #[serde(default)]
    pub download_url: Option<String>,
    #[serde(default)]
    pub hashes: Vec<CfHash>,
    /// Mixed tags: Minecraft versions (`"1.21.1"`), loaders
    /// (`"NeoForge"`), sides (`"Client"`), Java versions (`"Java 21"`).
    #[serde(default)]
    pub game_versions: Vec<String>,
    /// Release date (ISO 8601).
    #[serde(default)]
    pub file_date: Option<String>,
    /// 1 release, 2 beta, 3 alpha.
    #[serde(default)]
    pub release_type: Option<u32>,
    #[serde(default)]
    pub dependencies: Vec<CfDependency>,
    #[serde(default, deserialize_with = "de_count")]
    pub download_count: u64,
    #[serde(default)]
    pub is_available: Option<bool>,
}

impl CfFile {
    /// Download URL of the file (`None` when distribution is disallowed).
    pub fn download_url(&self) -> Option<&str> {
        self.download_url
            .as_deref()
            .filter(|u| !u.trim().is_empty())
    }

    /// File name to store the download under: the API's `fileName` when
    /// present, otherwise the last segment of the download URL.
    pub fn file_name(&self) -> Option<&str> {
        if !self.file_name.is_empty() {
            return Some(self.file_name.as_str());
        }
        let path = self.download_url()?.split('?').next().unwrap_or("");
        path.rsplit('/').next().filter(|s| !s.is_empty())
    }

    /// Size in bytes of the file.
    pub fn file_size(&self) -> Option<u64> {
        (self.file_length > 0).then_some(self.file_length)
    }

    /// A display name: the file's display name, else its file name.
    pub fn display_name(&self) -> &str {
        if self.display_name.is_empty() {
            &self.file_name
        } else {
            &self.display_name
        }
    }

    /// A version string for the manifest. CurseForge files have no
    /// separate version number, so this is the display name with a
    /// trailing `.jar`/`.zip` removed.
    pub fn version_number(&self) -> String {
        let name = self.display_name();
        let name = name
            .strip_suffix(".jar")
            .or_else(|| name.strip_suffix(".zip"))
            .unwrap_or(name);
        if name.is_empty() {
            self.id.to_string()
        } else {
            name.to_string()
        }
    }

    /// sha1 (lowercase hex) of the file, if the API provided one.
    pub fn sha1(&self) -> Option<&str> {
        self.hashes
            .iter()
            .find(|h| h.algo == 1 && !h.value.is_empty())
            .map(|h| h.value.as_str())
    }

    /// The Minecraft versions among `game_versions` (tags that start with
    /// a digit, e.g. `"1.21.1"`, `"26.3"`).
    pub fn minecraft_versions(&self) -> Vec<String> {
        self.game_versions
            .iter()
            .filter(|v| v.chars().next().is_some_and(|c| c.is_ascii_digit()))
            .cloned()
            .collect()
    }

    /// The mod loaders among `game_versions`, lowercased
    /// (`"forge"`, `"neoforge"`, `"fabric"`, `"quilt"`).
    pub fn loaders(&self) -> Vec<String> {
        self.game_versions
            .iter()
            .map(|v| v.to_lowercase())
            .filter(|v| matches!(v.as_str(), "forge" | "neoforge" | "fabric" | "quilt"))
            .collect()
    }
}

/// Paging information in a CurseForge list response.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CfPagination {
    #[serde(default)]
    pub index: Option<u64>,
    #[serde(default)]
    pub page_size: Option<u64>,
    /// Number of entries in this page.
    #[serde(default)]
    pub result_count: Option<u64>,
    /// Total number of entries matching the query.
    #[serde(default)]
    pub total_count: Option<u64>,
}

/// The raw shape of a `GET /v1/mods/search` response: the hit list (`data`)
/// plus paging information.
#[derive(Debug, Deserialize)]
pub struct CfSearchResponse {
    pub data: Vec<CfMod>,
    #[serde(default)]
    pub pagination: Option<CfPagination>,
}

/// The raw shape of a `GET /v1/mods/{id}` response.
#[derive(Debug, Deserialize)]
pub struct CfModResponse {
    pub data: CfMod,
}

/// The raw shape of a `GET /v1/mods/{id}/files` response.
#[derive(Debug, Deserialize)]
pub struct CfFilesResponse {
    pub data: Vec<CfFile>,
    #[serde(default)]
    pub pagination: Option<CfPagination>,
}

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

/// Percent-encode a value for use as a URL query value.
fn percent_encode(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

/// `sortField` value for "popularity" (most downloaded first).
pub const SORT_POPULARITY: u32 = 2;

/// URL of a search request, most popular first. `game_version` adds the
/// `gameVersion` filter when set (and non-blank), and with it the `loader`
/// filter, which the API only accepts together with a game version.
pub fn search_url(
    query: &str,
    project_type: CfProjectType,
    game_version: Option<&str>,
    loader: Option<&str>,
) -> String {
    let mut url = format!(
        "{API_BASE_URL}/v1/mods/search?gameId={MINECRAFT_GAME_ID}&classId={}&searchFilter={}\
         &sortField={SORT_POPULARITY}&sortOrder=desc&pageSize={PAGE_SIZE}",
        project_type.class_id(),
        percent_encode(query),
    );
    if let Some(game_version) = game_version.filter(|v| !v.trim().is_empty()) {
        url.push_str(&format!(
            "&gameVersion={}",
            percent_encode(game_version.trim())
        ));
        if let Some(id) = loader.and_then(mod_loader_id) {
            url.push_str(&format!("&modLoaderType={id}"));
        }
    }
    url
}

/// URL of one project by numeric id.
pub fn mod_url(id: u64) -> String {
    format!("{API_BASE_URL}/v1/mods/{id}")
}

/// URL of a slug lookup (`slug` plus `classId` identifies one project;
/// without a class every project with that slug is returned).
pub fn slug_url(slug: &str, class_id: Option<u64>) -> String {
    let mut url = format!(
        "{API_BASE_URL}/v1/mods/search?gameId={MINECRAFT_GAME_ID}&slug={}",
        percent_encode(slug.trim())
    );
    if let Some(class_id) = class_id {
        url.push_str(&format!("&classId={class_id}"));
    }
    url
}

/// Files requested per page from the files endpoint (the API maximum).
pub const FILES_PAGE_SIZE: u32 = 50;

/// URL of a project's file list. `game_version` adds the `gameVersion`
/// filter when set (and non-blank).
pub fn files_url(id: u64, game_version: Option<&str>) -> String {
    let mut url = format!("{API_BASE_URL}/v1/mods/{id}/files?pageSize={FILES_PAGE_SIZE}");
    if let Some(game_version) = game_version.filter(|v| !v.trim().is_empty()) {
        url.push_str(&format!(
            "&gameVersion={}",
            percent_encode(game_version.trim())
        ));
    }
    url
}

/// The project of a slug lookup: exact slug matches only (the API is
/// documented to filter, but be strict), preferring `prefer_class`.
pub fn pick_slug_match(mods: Vec<CfMod>, slug: &str, prefer_class: Option<u64>) -> Option<CfMod> {
    let slug = slug.trim();
    let mut matches: Vec<CfMod> = mods
        .into_iter()
        .filter(|m| {
            m.slug
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(slug))
        })
        .collect();
    let preferred = matches
        .iter()
        .position(|m| prefer_class.is_some() && m.class_id == prefer_class);
    match preferred {
        Some(i) => Some(matches.swap_remove(i)),
        None => matches.into_iter().next(),
    }
}

/// Normalize an API key: trimmed, and empty/whitespace-only keys count as
/// "no key" (the client becomes unavailable).
fn normalize_key(api_key: Option<String>) -> Option<String> {
    api_key
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty())
}

// ---------------------------------------------------------------------------
// HTTP plumbing
// ---------------------------------------------------------------------------

fn default_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(concat!("mc-manager/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        // Generous total budget: mod files can be tens of MB.
        .timeout(Duration::from_secs(10 * 60))
        .build()
        .expect("reqwest client builder should succeed with default configuration")
}

/// GET a JSON document from the CurseForge API with the `x-api-key` header
/// and parse it. HTTP failures surface as typed [`CurseForgeError`] variants
/// carrying the URL (and status code).
async fn fetch_json<T: serde::de::DeserializeOwned>(
    http: &reqwest::Client,
    url: &str,
    api_key: &str,
) -> Result<T> {
    tracing::debug!(url, "GET {url}");
    let raw = super::http::get_with_retry(http, url, &[("x-api-key", api_key)])
        .await
        .map_err(|e| CurseForgeError::Http {
            url: url.to_string(),
            source: e,
        })?;
    let status = raw.status;
    tracing::debug!(url, %status, "CurseForge API response");
    let text = raw.body;
    if !status.is_success() {
        return Err(CurseForgeError::HttpStatus {
            url: url.to_string(),
            status: status.as_u16(),
        });
    }
    let value: T = serde_json::from_str(&text).map_err(|e| CurseForgeError::Json {
        url: url.to_string(),
        source: e,
    })?;
    Ok(value)
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// Async client for the CurseForge API.
///
/// The client is stateless (a plain API key travels with every request), so
/// one client can be shared across the whole app. A client created without
/// an API key — or with a blank one — is *unavailable*: [`CurseForgeError::Unavailable`]
/// is returned by every call, and no network request is ever made.
#[derive(Debug, Clone)]
pub struct CurseForgeClient {
    http: reqwest::Client,
    api_key: Option<String>,
}

impl CurseForgeClient {
    /// Create a client with the default HTTP configuration and an optional
    /// API key. `None` (or a blank key) makes the client unavailable.
    pub fn with_api_key(api_key: Option<String>) -> Self {
        Self::with_client(default_http_client(), api_key)
    }

    /// Create a client with a custom HTTP client (mainly for testing).
    pub fn with_client(http: reqwest::Client, api_key: Option<String>) -> Self {
        Self {
            http,
            api_key: normalize_key(api_key),
        }
    }

    /// Create a client from the app's settings
    /// (`settings.curseforge_api_key`).
    pub fn from_settings(settings: &crate::model::settings::Settings) -> Self {
        Self::with_api_key(settings.curseforge_api_key.clone())
    }

    /// Whether this client can talk to CurseForge (i.e. holds an API key).
    pub fn is_available(&self) -> bool {
        self.api_key.is_some()
    }

    /// Error guard for every call: fails fast with
    /// [`CurseForgeError::Unavailable`] when no key is configured.
    fn require_available(&self) -> Result<&str> {
        self.api_key.as_deref().ok_or(CurseForgeError::Unavailable)
    }

    /// Search for projects of the given type matching `query`, optionally
    /// restricted to projects that support `game_version` (sent as the
    /// `gameVersion` filter). Results are ranked by CurseForge
    /// (popularity), not sorted client-side.
    pub async fn search(
        &self,
        query: &str,
        project_type: CfProjectType,
        game_version: Option<&str>,
        loader: Option<&str>,
    ) -> Result<Vec<CfMod>> {
        let api_key = self.require_available()?;
        let url = search_url(query, project_type, game_version, loader);
        let page: CfSearchResponse = fetch_json(&self.http, &url, api_key).await?;
        Ok(page.data)
    }

    /// One project by numeric id; `Ok(None)` when it does not exist.
    pub async fn project(&self, id: u64) -> Result<Option<CfMod>> {
        let api_key = self.require_available()?;
        match fetch_json::<CfModResponse>(&self.http, &mod_url(id), api_key).await {
            Ok(page) => Ok(Some(page.data)),
            Err(CurseForgeError::HttpStatus { status: 404, .. }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// The project whose page slug is `slug` (the `minecolonies` of
    /// `curseforge.com/minecraft/mc-mods/minecolonies`). `class_id`
    /// narrows it to one project type; without it, several projects can
    /// share a slug and the one of `prefer_class` wins. `Ok(None)` when
    /// no project has that slug.
    pub async fn project_by_slug(
        &self,
        slug: &str,
        class_id: Option<u64>,
        prefer_class: Option<u64>,
    ) -> Result<Option<CfMod>> {
        let api_key = self.require_available()?;
        let page: CfSearchResponse =
            fetch_json(&self.http, &slug_url(slug, class_id), api_key).await?;
        Ok(pick_slug_match(page.data, slug, prefer_class))
    }

    /// Fetch a project's version files, optionally restricted to one
    /// `game_version` (sent as the `gameVersion` filter).
    pub async fn project_versions(
        &self,
        id: u64,
        game_version: Option<&str>,
    ) -> Result<Vec<CfFile>> {
        let api_key = self.require_available()?;
        let url = files_url(id, game_version);
        let page: CfFilesResponse = fetch_json(&self.http, &url, api_key).await?;
        let mut files = page.data;
        // Newest first (ISO 8601 dates sort lexicographically).
        files.sort_by(|a, b| b.file_date.cmp(&a.file_date));
        Ok(files)
    }

    /// Download the file to `dest` (the caller chooses the path, e.g.
    /// `<installation>/mods/{filename}`).
    ///
    /// CurseForge does not provide a hash that can be relied on for every
    /// file, so — unlike the Modrinth client — the download is **not**
    /// hash-verified. The bytes are still streamed to a temporary sibling
    /// file and atomically renamed into place, so a failed download can
    /// never be mistaken for a finished one. A file that already exists at
    /// `dest` is assumed complete and skipped (there is no hash to
    /// re-verify it against).
    ///
    /// Returns `true` when a download happened, `false` when `dest`
    /// already existed.
    pub async fn download_file(&self, file: &CfFile, dest: &Path) -> Result<bool> {
        self.require_available()?;
        let url = file
            .download_url()
            .ok_or_else(|| CurseForgeError::NoFile(file.display_name().to_string()))?;

        if dest.exists() {
            tracing::debug!(
                url,
                path = %dest.display(),
                "skipping, file already exists (no hash to verify against)"
            );
            return Ok(false);
        }

        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| CurseForgeError::Io {
                    path: parent.to_path_buf(),
                    source: e,
                })?;
        }
        let tmp = dest.with_extension("part");
        tracing::debug!(url, path = %dest.display(), "GET {url}");

        let response = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| CurseForgeError::Http {
                url: url.to_string(),
                source: e,
            })?;
        let status = response.status();
        if !status.is_success() {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(CurseForgeError::HttpStatus {
                url: url.to_string(),
                status: status.as_u16(),
            });
        }

        let mut out = tokio::fs::File::create(&tmp)
            .await
            .map_err(|e| CurseForgeError::Io {
                path: tmp.clone(),
                source: e,
            })?;
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.try_next().await.map_err(|e| CurseForgeError::Http {
            url: url.to_string(),
            source: e,
        })? {
            out.write_all(&chunk)
                .await
                .map_err(|e| CurseForgeError::Io {
                    path: tmp.clone(),
                    source: e,
                })?;
        }
        out.flush().await.map_err(|e| CurseForgeError::Io {
            path: tmp.clone(),
            source: e,
        })?;

        tokio::fs::rename(&tmp, dest)
            .await
            .map_err(|e| CurseForgeError::Io {
                path: dest.to_path_buf(),
                source: e,
            })?;
        Ok(true)
    }
}

// ---------------------------------------------------------------------------
// Tests (offline; use recorded fixtures under tests/fixtures/curseforge)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/curseforge");

    fn fixture(name: &str) -> String {
        let path = Path::new(FIXTURES).join(name);
        std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
    }

    // -- URL construction ----------------------------------------------------

    #[test]
    fn search_url_omits_game_version_when_unset() {
        assert_eq!(
            search_url("sodium", CfProjectType::Mod, None, None),
            "https://api.curseforge.com/v1/mods/search?gameId=432&classId=6\
             &searchFilter=sodium&sortField=2&sortOrder=desc&pageSize=20"
        );
        // Blank game versions are omitted too.
        assert_eq!(
            search_url("sodium", CfProjectType::Mod, Some("  "), None),
            search_url("sodium", CfProjectType::Mod, None, None)
        );
    }

    #[test]
    fn search_url_includes_game_version() {
        // `gameVersion` (singular) takes a plain version; the plural
        // `gameVersions` expects a JSON array.
        assert_eq!(
            search_url("sodium", CfProjectType::Mod, Some("1.21.11"), None),
            "https://api.curseforge.com/v1/mods/search?gameId=432&classId=6\
             &searchFilter=sodium&sortField=2&sortOrder=desc&pageSize=20&gameVersion=1.21.11"
        );
    }

    #[test]
    fn search_url_uses_class_ids_per_project_type() {
        assert!(search_url("q", CfProjectType::Mod, None, None).contains("classId=6"));
        let neoforge = |version| search_url("q", CfProjectType::Mod, version, Some("neoforge"));
        assert!(neoforge(Some("1.21.1")).ends_with("&gameVersion=1.21.1&modLoaderType=6"));
        assert!(!neoforge(None).contains("modLoaderType"));
        assert!(search_url("q", CfProjectType::ResourcePack, None, None).contains("classId=12&"));
        assert_eq!(CfProjectType::Mod.class_id(), 6);
        assert_eq!(CfProjectType::ResourcePack.class_id(), 12);
    }

    #[test]
    fn search_url_percent_encodes_the_query() {
        assert!(
            search_url("Mine Colonies", CfProjectType::Mod, Some("1.21 /10"), None)
                .contains("searchFilter=Mine+Colonies&")
        );
        assert!(
            search_url("Mine Colonies", CfProjectType::Mod, Some("1.21 /10"), None)
                .ends_with("&gameVersion=1.21+%2F10")
        );
    }

    #[test]
    fn files_url_uses_the_files_endpoint() {
        // `/v1/mods/{id}/versions` does not exist (404); files live under
        // `/files`.
        assert_eq!(
            files_url(245506, None),
            "https://api.curseforge.com/v1/mods/245506/files?pageSize=50"
        );
        assert_eq!(
            files_url(245506, Some("1.21.1")),
            "https://api.curseforge.com/v1/mods/245506/files?pageSize=50&gameVersion=1.21.1"
        );
        assert_eq!(files_url(245506, Some(" ")), files_url(245506, None));
    }

    // -- search fixture (documented `Mod` schema) -------------------------------

    #[test]
    fn parses_search_fixture() {
        let page: CfSearchResponse =
            serde_json::from_str(&fixture("search_minecolonies.json")).unwrap();
        assert_eq!(
            page.pagination.as_ref().and_then(|p| p.total_count),
            Some(37)
        );
        assert_eq!(page.data.len(), 2);

        let mc = &page.data[0];
        assert_eq!(mc.id, 245506);
        assert_eq!(mc.name, "MineColonies");
        assert!(mc.summary.starts_with("MineColonies is an interactive"));
        // `downloadCount` is a JSON number (here sent as a float).
        assert_eq!(mc.downloads, 57_324_810);
        assert_eq!(mc.slug.as_deref(), Some("minecolonies"));
        assert_eq!(
            mc.icon_url(),
            Some("https://media.forgecdn.net/avatars/thumbnails/105/111/256/256/logo.png")
        );
        assert_eq!(
            mc.website_url(),
            Some("https://www.curseforge.com/minecraft/mc-mods/minecolonies")
        );
        assert_eq!(mc.game_versions(), vec!["1.21.1", "1.20.1", "1.19.2"]);
        assert_eq!(mc.loaders(), vec!["neoforge", "forge"]);
        assert_eq!(mc.allow_mod_distribution, Some(true));

        let addon = &page.data[1];
        assert_eq!(addon.downloads, 1234);
        // A null logo means no icon.
        assert_eq!(addon.icon_url(), None);
        assert!(addon.game_versions().is_empty());
        assert_eq!(addon.allow_mod_distribution, Some(false));
    }

    #[test]
    fn missing_counts_parse_as_zero() {
        let c: CfMod = serde_json::from_value(serde_json::json!({"id": 3, "name": "C"})).unwrap();
        assert_eq!(c.downloads, 0);
        let n: CfMod = serde_json::from_value(serde_json::json!({
            "id": 3, "name": "C", "downloadCount": null
        }))
        .unwrap();
        assert_eq!(n.downloads, 0);
    }

    // -- files fixture (documented `File` schema) -------------------------------

    #[test]
    fn parses_files_fixture() {
        let page: CfFilesResponse =
            serde_json::from_str(&fixture("files_minecolonies.json")).unwrap();
        assert_eq!(page.data.len(), 3);

        let forge = &page.data[0];
        assert_eq!(forge.id, 5990001);
        assert_eq!(forge.display_name(), "minecolonies-1.1.950-1.20.1.jar");
        assert_eq!(forge.version_number(), "minecolonies-1.1.950-1.20.1");
        assert_eq!(
            forge.download_url(),
            Some("https://edge.forgecdn.net/files/5990/1/minecolonies-1.1.950-1.20.1.jar")
        );
        assert_eq!(forge.file_name(), Some("minecolonies-1.1.950-1.20.1.jar"));
        assert_eq!(forge.file_size(), Some(22_145_020));
        assert_eq!(
            forge.sha1(),
            Some("0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c")
        );
        assert_eq!(forge.minecraft_versions(), vec!["1.20.1"]);
        assert_eq!(forge.loaders(), vec!["forge"]);
        assert_eq!(forge.dependencies.len(), 2);
        assert_eq!(forge.dependencies[0].relation_type, 3);

        let neo = &page.data[1];
        assert_eq!(neo.version_number(), "minecolonies-1.1.1020-1.21.1");
        assert_eq!(neo.loaders(), vec!["neoforge"]);

        // Author opted out of third-party downloads: no URL.
        let blocked = &page.data[2];
        assert_eq!(blocked.download_url(), None);
        assert_eq!(blocked.sha1(), None);
    }

    #[test]
    fn file_name_falls_back_to_url_segment() {
        let file: CfFile = serde_json::from_value(serde_json::json!({
            "id": 1,
            "displayName": "V1",
            "downloadUrl": "https://edge.forgecdn.net/files/1/2/some-mod-1.0.jar?sig=abc"
        }))
        .unwrap();
        // No fileName field → derived from the URL (query string stripped).
        assert_eq!(file.file_name(), Some("some-mod-1.0.jar"));
        // No display name → the file name; no names at all → the id.
        let bare: CfFile =
            serde_json::from_value(serde_json::json!({"id": 9, "fileName": "x-1.jar"})).unwrap();
        assert_eq!(bare.display_name(), "x-1.jar");
        assert_eq!(bare.version_number(), "x-1");
        let empty: CfFile = serde_json::from_value(serde_json::json!({"id": 9})).unwrap();
        assert_eq!(empty.version_number(), "9");
        assert_eq!(empty.file_name(), None);
    }

    // -- availability (no API key) ---------------------------------------------

    #[tokio::test]
    async fn client_without_key_is_unavailable() {
        let client = CurseForgeClient::with_api_key(None);
        assert!(!client.is_available());

        assert!(matches!(
            client
                .search("sodium", CfProjectType::Mod, None, None)
                .await,
            Err(CurseForgeError::Unavailable)
        ));
        assert!(matches!(
            client.project_versions(233241, None).await,
            Err(CurseForgeError::Unavailable)
        ));

        let file: CfFile = serde_json::from_value(serde_json::json!({
            "id": 1, "fileName": "x.jar",
            "downloadUrl": "http://127.0.0.1:1/x.jar", "fileLength": 10
        }))
        .unwrap();
        let dest = std::env::temp_dir().join(format!(
            "mc-manager-curseforge-test-{}-missing.jar",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&dest);
        assert!(matches!(
            client.download_file(&file, &dest).await,
            Err(CurseForgeError::Unavailable)
        ));

        // A blank key counts as no key.
        let blank = CurseForgeClient::with_api_key(Some("   ".to_string()));
        assert!(!blank.is_available());
        assert!(matches!(
            blank.search("sodium", CfProjectType::Mod, None, None).await,
            Err(CurseForgeError::Unavailable)
        ));
        let _ = std::fs::remove_file(&dest);
    }

    #[test]
    fn client_availability_follows_settings() {
        use crate::model::settings::Settings;

        let mut settings = Settings::default();
        assert!(!CurseForgeClient::from_settings(&settings).is_available());

        settings.curseforge_api_key = Some("cf-key".to_string());
        assert!(CurseForgeClient::from_settings(&settings).is_available());

        // A client with a key trims it.
        let client = CurseForgeClient::with_api_key(Some("  padded  ".to_string()));
        assert!(client.is_available());
        assert_eq!(client.api_key.as_deref(), Some("padded"));
    }

    // -- header + response flow (offline mock server) ----------------------------

    #[tokio::test]
    async fn fetch_sends_api_key_header_and_parses_response() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body = r#"{
            "data": [
                {"id": 42, "name": "Mock Mod", "summary": "a mock", "downloadCount": 7}
            ],
            "pagination": {"page": 1, "pageSize": 20, "resultCount": 1, "totalCount": 1}
        }"#;

        // One-shot server: capture the request head, reply with a canned
        // JSON body.
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                let n = socket.read(&mut chunk).await.unwrap();
                assert!(n > 0, "connection closed before request head");
                head.extend_from_slice(&chunk[..n]);
                if head.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            head
        });

        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let client = CurseForgeClient::with_client(http, Some("test-key-123".to_string()));
        let url = format!(
            "http://{addr}/v1/mods/search?gameId=432&classId=6&searchFilter=mock&pageSize=20"
        );
        let page: CfSearchResponse = fetch_json(&client.http, &url, "test-key-123")
            .await
            .unwrap();

        assert_eq!(page.data.len(), 1);
        assert_eq!(page.data[0].id, 42);
        assert_eq!(page.data[0].name, "Mock Mod");
        assert_eq!(page.data[0].downloads, 7);

        let head = server.await.unwrap();
        let head_str = String::from_utf8_lossy(&head);
        assert!(
            head_str.starts_with(
                "GET /v1/mods/search?gameId=432&classId=6&searchFilter=mock&pageSize=20"
            ),
            "unexpected request line: {head_str}"
        );
        assert!(
            head_str.to_lowercase().contains("x-api-key: test-key-123"),
            "missing x-api-key header: {head_str}"
        );
    }

    // -- download skip logic (offline) -------------------------------------------

    #[tokio::test]
    async fn download_skips_existing_file_without_network() {
        let dir =
            std::env::temp_dir().join(format!("mc-manager-curseforge-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("some-mod-1.0.jar");
        std::fs::write(&dest, b"hello curseforge").unwrap();

        // A client pointed at a closed port on loopback: any actual request
        // would fail fast, so a successful call proves the file was skipped
        // without touching the network.
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let client = CurseForgeClient::with_client(http, Some("fake-key".to_string()));
        let file: CfFile = serde_json::from_value(serde_json::json!({
            "id": 1, "fileName": "some-mod-1.0.jar",
            "downloadUrl": "http://127.0.0.1:1/some-mod-1.0.jar", "fileLength": 16
        }))
        .unwrap();

        assert!(
            !client.download_file(&file, &dest).await.unwrap(),
            "existing file must be skipped"
        );
        assert_eq!(std::fs::read(&dest).unwrap(), b"hello curseforge");

        // With the file missing, a download is attempted (and fails against
        // the dead endpoint, which is expected).
        std::fs::remove_file(&dest).unwrap();
        assert!(matches!(
            client.download_file(&file, &dest).await,
            Err(CurseForgeError::Http { .. })
        ));
        assert!(!dest.exists(), "no partial file may be left behind");

        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- Project links -------------------------------------------------------

    #[test]
    fn slug_and_mod_urls() {
        assert_eq!(
            slug_url("minecolonies", Some(MOD_CLASS_ID)),
            "https://api.curseforge.com/v1/mods/search?gameId=432&slug=minecolonies&classId=6"
        );
        assert_eq!(
            slug_url(" a b ", None),
            "https://api.curseforge.com/v1/mods/search?gameId=432&slug=a+b"
        );
        assert_eq!(mod_url(245506), "https://api.curseforge.com/v1/mods/245506");
    }

    #[test]
    fn slug_lookup_picks_the_exact_slug_and_preferred_class() {
        let page: CfSearchResponse =
            serde_json::from_str(&fixture("search_minecolonies.json")).unwrap();
        assert_eq!(page.data[0].class_id, Some(MOD_CLASS_ID));
        let found = pick_slug_match(page.data.clone(), "MineColonies", None).unwrap();
        assert_eq!(found.id, 245506);
        assert!(pick_slug_match(page.data.clone(), "minecolonie", None).is_none());

        let mut pack = page.data[0].clone();
        pack.id = 1;
        pack.class_id = Some(RESOURCE_PACK_CLASS_ID);
        let both = vec![page.data[0].clone(), pack];
        let pick = |class| pick_slug_match(both.clone(), "minecolonies", Some(class)).unwrap();
        assert_eq!(pick(RESOURCE_PACK_CLASS_ID).id, 1);
        assert_eq!(pick(MOD_CLASS_ID).id, 245506);
    }

    #[test]
    fn single_mod_response_parses() {
        let page: CfSearchResponse =
            serde_json::from_str(&fixture("search_minecolonies.json")).unwrap();
        let first = serde_json::to_value(serde_json::json!({ "data": {
            "id": 245506, "name": "MineColonies", "slug": "minecolonies", "classId": 6
        }}))
        .unwrap();
        let one: CfModResponse = serde_json::from_value(first).unwrap();
        assert_eq!(one.data.id, page.data[0].id);
        assert_eq!(one.data.class_id, Some(6));
    }
}
