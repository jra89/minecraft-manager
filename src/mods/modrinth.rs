//! Client for Modrinth's public API (<https://api.modrinth.com/v2>).
//!
//! Modrinth is the app's primary mod database: the app searches it for mods
//! and resource packs, inspects projects, lists the versions compatible
//! with a chosen Minecraft version and downloads version files with sha512
//! verification. The API is public — no authentication is required.
//!
//! Endpoints covered:
//!
//! - `GET /search?query={q}&facets=[["project_type:{mod|resourcepack}"]
//!   [,["versions:{v}"]]]&limit=30` — search hits
//! - `GET /project/{slug}` — project information
//! - `GET /project/{slug}/version[?game_versions={v}]` — version objects,
//!   each carrying one or more downloadable [`MrFile`]s (the *primary* file
//!   is the one users normally want)
//! - file downloads — streamed to a temporary sibling file, hash-verified
//!   (sha512, plus sha1 when the API provides one), then atomically renamed
//!   into place, so a partial or corrupt download can never be mistaken for
//!   a finished one.
//!
//! Note on the `game_version` filters: the filter parameters are sent as
//! documented, but some API builds ignore them, so [`ModrinthClient::search`]
//! and [`ModrinthClient::project_versions`] additionally filter the results
//! client-side (with release/candidate equivalence: a version for `26.3`
//! counts as supporting `26.3-rc-2` and vice versa). The returned results
//! therefore always honor the requested game version.
//!
//! The unit tests below are offline and parse trimmed copies of live
//! responses under `tests/fixtures/modrinth/`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use futures::TryStreamExt;
use serde::{Deserialize, Deserializer};
use sha1::Sha1;
use sha2::{Digest, Sha512};
use thiserror::Error;
use tokio::io::AsyncWriteExt;

use crate::core::mojang::sha1_hex;

/// Base URL of Modrinth's public API.
pub const API_BASE_URL: &str = "https://api.modrinth.com/v2";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors produced by the Modrinth client.
#[derive(Debug, Error)]
pub enum ModrinthError {
    #[error("HTTP request to {url} failed: {source}")]
    Http {
        url: String,
        #[source]
        source: reqwest::Error,
    },
    #[error("Modrinth returned HTTP {status} for {url}")]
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
    #[error("sha512 mismatch for {url}: expected {expected}, got {actual}")]
    Sha512Mismatch {
        url: String,
        expected: String,
        actual: String,
    },
    #[error("sha1 mismatch for {url}: expected {expected}, got {actual}")]
    Sha1Mismatch {
        url: String,
        expected: String,
        actual: String,
    },
    #[error("version '{0}' has no downloadable file")]
    NoDownloadableFile(String),
    #[error("invalid {field}: {reason}")]
    Invalid { field: String, reason: String },
}

/// Convenience result type for Modrinth client calls.
pub type Result<T> = std::result::Result<T, ModrinthError>;

// ---------------------------------------------------------------------------
// API types
// ---------------------------------------------------------------------------

/// The project types the app searches Modrinth for.
///
/// Modrinth hosts other types (modpacks, shaders, ...) but the app only
/// installs mods and resource packs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
pub enum MrProjectType {
    #[serde(rename = "mod")]
    Mod,
    #[serde(rename = "resourcepack")]
    ResourcePack,
}

impl MrProjectType {
    /// The value Modrinth's `project_type` facet expects.
    pub fn as_str(self) -> &'static str {
        match self {
            MrProjectType::Mod => "mod",
            MrProjectType::ResourcePack => "resourcepack",
        }
    }
}

impl std::fmt::Display for MrProjectType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One hit of a `GET /search` response.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct MrSearchResult {
    /// The project's slug — its stable identifier in the API.
    pub slug: String,
    pub title: String,
    /// Long description (markdown).
    pub description: String,
    /// Total download count of the project.
    pub downloads: u64,
    /// CDN URL of the project's icon, if it has one.
    #[serde(default)]
    pub icon_url: Option<String>,
    /// The primary project type (`"mod"`, `"resourcepack"`, `"modpack"`,
    /// ...). The client double-checks the `project_type` facet with this
    /// field (see [`search_result_is_type`]).
    #[serde(default)]
    pub project_type: String,
    /// Every project type the project is listed under (a project can be
    /// classified under several).
    #[serde(default)]
    pub all_project_types: Vec<String>,
    /// The game versions the project supports. (The search API names this
    /// field `versions`; unlike on the *project* endpoint, where the same
    /// field holds version ids, here it holds game version strings.)
    #[serde(default)]
    pub versions: Vec<String>,
    /// Categories, including the mod loaders (`"fabric"`, `"neoforge"`).
    #[serde(default)]
    pub categories: Vec<String>,
}

impl MrSearchResult {
    /// The mod loaders among the project's categories.
    pub fn loaders(&self) -> Vec<String> {
        self.categories
            .iter()
            .filter(|c| matches!(c.as_str(), "fabric" | "forge" | "neoforge" | "quilt"))
            .cloned()
            .collect()
    }
}

/// The raw shape of a `GET /search` response: the hit list plus paging
/// information.
#[derive(Debug, Deserialize)]
pub struct MrSearchResponse {
    pub hits: Vec<MrSearchResult>,
    #[serde(default)]
    pub total_hits: Option<u64>,
    #[serde(default)]
    pub offset: Option<u64>,
    #[serde(default)]
    pub limit: Option<u64>,
}

/// A project as returned by `GET /project/{slug}`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct MrProject {
    /// The project's id (e.g. `"AANobbMI"`).
    pub id: String,
    pub slug: String,
    pub title: String,
    /// The full project description / readme (markdown).
    #[serde(default)]
    pub description: String,
    /// `"mod"`, `"resourcepack"`, `"modpack"`, ... (the app only deals with
    /// the first two).
    pub project_type: String,
    #[serde(default)]
    pub icon_url: Option<String>,
    #[serde(default)]
    pub downloads: u64,
    #[serde(default)]
    pub followers: Option<u64>,
    /// Minecraft versions the project supports (ascending in practice).
    #[serde(default)]
    pub game_versions: Vec<String>,
    /// The project's version *ids*, newest first.
    #[serde(default)]
    pub versions: Vec<String>,
    #[serde(default)]
    pub categories: Vec<String>,
    /// Mod loaders the project targets (e.g. `"fabric"`, `"neoforge"`).
    #[serde(default)]
    pub loaders: Vec<String>,
    /// Environments (e.g. `"client_only"`). The API emits a list here; the
    /// same field is a bare string on version objects — both normalize to a
    /// list.
    #[serde(default, deserialize_with = "de_string_or_list")]
    pub environment: Vec<String>,
    /// How the project behaves on each side: `"required"`, `"optional"` or
    /// `"unsupported"`.
    #[serde(default)]
    pub client_side: Option<String>,
    #[serde(default)]
    pub server_side: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    /// ISO-8601 timestamps.
    #[serde(default)]
    pub published: Option<String>,
    #[serde(default)]
    pub updated: Option<String>,
    #[serde(default)]
    pub source_url: Option<String>,
    #[serde(default)]
    pub issues_url: Option<String>,
    #[serde(default)]
    pub wiki_url: Option<String>,
    #[serde(default)]
    pub discord_url: Option<String>,
}

impl MrProject {
    /// The most recent supported Minecraft version (the API lists
    /// `game_versions` in ascending order, so the newest is last).
    pub fn latest_game_version(&self) -> Option<&str> {
        self.game_versions.last().map(|v| v.as_str())
    }
}

/// Hashes of a downloadable file, as provided by the API.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct MrFileHashes {
    /// 128-char hex sha512.
    #[serde(default)]
    pub sha512: Option<String>,
    /// 40-char hex sha1.
    #[serde(default)]
    pub sha1: Option<String>,
}

/// One downloadable file of a version.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct MrFile {
    /// The file's id (unique within the version).
    pub id: String,
    /// CDN download URL.
    pub url: String,
    /// The file name to store the download under (e.g. `sodium-...jar`).
    pub filename: String,
    pub size: u64,
    #[serde(default)]
    pub hashes: MrFileHashes,
    /// The file users normally want; usually exactly one file per version is
    /// flagged primary.
    #[serde(default)]
    pub primary: bool,
    /// E.g. `"source"` for source archives; `null` for regular files.
    #[serde(default)]
    pub file_type: Option<String>,
}

/// The kind of a version dependency, per Modrinth's `dependency_type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
pub enum DependencyKind {
    #[serde(rename = "required")]
    Required,
    #[serde(rename = "optional")]
    Optional,
    #[serde(rename = "incompatible")]
    Incompatible,
    /// A value this client does not know yet; kept so future API versions
    /// still parse instead of breaking the whole response.
    #[serde(other)]
    Unknown,
}

impl DependencyKind {
    /// The wire value of the dependency kind.
    pub fn as_str(self) -> &'static str {
        match self {
            DependencyKind::Required => "required",
            DependencyKind::Optional => "optional",
            DependencyKind::Incompatible => "incompatible",
            DependencyKind::Unknown => "unknown",
        }
    }
}

impl std::fmt::Display for DependencyKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

fn default_dependency_kind() -> DependencyKind {
    // A dependency without an explicit kind is treated as required (the
    // API's own default semantics).
    DependencyKind::Required
}

/// A dependency declared by a version.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct MrDependency {
    /// The dependency's project id, when the API provides one.
    #[serde(default)]
    pub project_id: Option<String>,
    /// The dependency's project slug (preferred identifier), when provided.
    #[serde(default)]
    pub project_slug: Option<String>,
    /// The specific version the dependency is pinned to, if any.
    #[serde(default)]
    pub version: Option<String>,
    /// A pinned version id, if any.
    #[serde(default)]
    pub version_id: Option<String>,
    /// A pinned file name, if any.
    #[serde(default)]
    pub file_name: Option<String>,
    /// A pinned file id, if any.
    #[serde(default)]
    pub file_id: Option<String>,
    /// `"required"`, `"optional"` or `"incompatible"`.
    #[serde(rename = "dependency_type", default = "default_dependency_kind")]
    pub kind: DependencyKind,
    /// Target environment (e.g. `"client_only"`) when the API specifies one.
    #[serde(default)]
    pub environment: Option<String>,
}

impl MrDependency {
    /// The best available identifier of the dependency project: the slug if
    /// known, otherwise the project id.
    pub fn project_ref(&self) -> Option<&str> {
        self.project_slug.as_deref().or(self.project_id.as_deref())
    }

    /// Whether this dependency is needed by a **client** installation:
    /// `dependency_type` is `required` and the environment is not
    /// server-only. A missing environment counts as universal (it applies
    /// on every side), so it is included.
    /// True when the dependency must be installed on the client: the
    /// kind is `required` and the environment is client, client+server
    /// ("universal") or unspecified — server-only environments are
    /// excluded (a dedicated server would install those itself).
    pub fn required_for_client(&self) -> bool {
        self.kind == DependencyKind::Required
            && !matches!(self.environment.as_deref(), Some("server_only" | "server"))
    }
}

/// The slugs (or project ids, when no slug is known) of a version's
/// required, client-relevant dependencies, in API order.
///
/// This is what a client installation must install together with the
/// version: [`MrDependency::required_for_client`] keeps `required`
/// dependencies whose environment is client, client+server or unspecified
/// ("universal"), and drops optional, incompatible and server-only ones.
pub fn required_client_dependencies(version: &MrVersion) -> Vec<String> {
    version
        .dependencies
        .iter()
        .filter(|dep| dep.required_for_client())
        .filter_map(|dep| dep.project_ref().map(str::to_string))
        .collect()
}

/// A version object as returned by `GET /project/{slug}/version`.
///
/// The file information (download URL, size, hashes, primary flag) lives in
/// the [`MrVersion::files`] array in the current API shape; the convenience
/// accessors on this type return the values for the primary file and fall
/// back to the legacy top-level fields (`download_url`, `file_size`, ...)
/// when `files` is empty.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct MrVersion {
    /// The version's id (unique within the project).
    pub id: String,
    #[serde(default)]
    pub project_id: Option<String>,
    /// The version string (e.g. `"mc26.3-0.9.2-neoforge"`).
    pub version_number: String,
    /// Human-readable name, when the author gave one.
    #[serde(default)]
    pub name: Option<String>,
    /// `"release"`, `"beta"` or `"alpha"`.
    #[serde(default)]
    pub version_type: Option<String>,
    /// Minecraft versions this version supports.
    #[serde(default)]
    pub game_versions: Vec<String>,
    /// Mod loaders this version targets (e.g. `"fabric"`, `"neoforge"`).
    #[serde(default)]
    pub loaders: Vec<String>,
    /// Environments (e.g. `"client_only"`). The API emits a bare string here
    /// (a list on other endpoints); both normalize to a list.
    #[serde(default, deserialize_with = "de_string_or_list")]
    pub environment: Vec<String>,
    /// The downloadable files of this version (usually one primary file).
    #[serde(default)]
    pub files: Vec<MrFile>,
    #[serde(default)]
    pub dependencies: Vec<MrDependency>,
    /// How often this version has been downloaded.
    #[serde(default)]
    pub downloads: u64,
    #[serde(default)]
    pub status: Option<String>,
    /// ISO-8601 timestamp.
    #[serde(default)]
    pub date_published: Option<String>,
    /// The version's changelog (markdown), if any.
    #[serde(default)]
    pub changelog: Option<String>,
    #[serde(default)]
    pub changelog_url: Option<String>,
    #[serde(default)]
    pub featured: Option<bool>,

    // Legacy top-level file fields (older API shape). They are kept as a
    // fallback for when `files` is empty.
    #[serde(default, rename = "download_url")]
    pub legacy_download_url: Option<String>,
    #[serde(default, rename = "file_size")]
    pub legacy_file_size: Option<u64>,
    #[serde(default, rename = "file_name")]
    pub legacy_file_name: Option<String>,
    #[serde(default, rename = "primary")]
    pub legacy_primary: Option<bool>,
    #[serde(default, rename = "file_hashes")]
    pub legacy_file_hashes: Option<MrFileHashes>,
}

impl MrVersion {
    /// The file users normally want: the one flagged primary, or the first
    /// file when none is flagged.
    pub fn primary_file(&self) -> Option<&MrFile> {
        if let Some(file) = self.files.iter().find(|file| file.primary) {
            return Some(file);
        }
        self.files.first()
    }

    /// Download URL of the primary file.
    pub fn download_url(&self) -> Option<&str> {
        self.primary_file()
            .map(|file| file.url.as_str())
            .or(self.legacy_download_url.as_deref())
    }

    /// File name of the primary file.
    pub fn file_name(&self) -> Option<&str> {
        self.primary_file()
            .map(|file| file.filename.as_str())
            .or(self.legacy_file_name.as_deref())
    }

    /// Size in bytes of the primary file.
    pub fn file_size(&self) -> Option<u64> {
        self.primary_file()
            .map(|file| file.size)
            .or(self.legacy_file_size)
    }

    /// sha512 (lowercase hex) of the primary file, if known.
    pub fn sha512(&self) -> Option<&str> {
        self.primary_file()
            .and_then(|file| file.hashes.sha512.as_deref())
            .or(self
                .legacy_file_hashes
                .as_ref()
                .and_then(|hashes| hashes.sha512.as_deref()))
    }

    /// sha1 (lowercase hex) of the primary file, if known.
    pub fn sha1(&self) -> Option<&str> {
        self.primary_file()
            .and_then(|file| file.hashes.sha1.as_deref())
            .or(self
                .legacy_file_hashes
                .as_ref()
                .and_then(|hashes| hashes.sha1.as_deref()))
    }

    /// Whether the primary file is flagged primary (or, on the legacy shape,
    /// the version-level flag is set).
    pub fn is_primary(&self) -> bool {
        self.primary_file()
            .map(|file| file.primary)
            .unwrap_or(false)
            || self.legacy_primary.unwrap_or(false)
    }

    /// A display name: the version's name when present, else its number.
    pub fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.version_number)
    }
}

// ---------------------------------------------------------------------------
// Lenient deserializers (current vs. legacy API shapes)
// ---------------------------------------------------------------------------

/// Accept a bare string or a list of strings (the API emits `environment`
/// both ways), normalizing to a `Vec<String>`.
fn de_string_or_list<'de, D>(deserializer: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    match value {
        serde_json::Value::String(s) => Ok(vec![s]),
        serde_json::Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item.as_str() {
                    Some(s) => out.push(s.to_string()),
                    None => {
                        return Err(serde::de::Error::custom(format!(
                            "expected a string in environment list, got {item}"
                        )))
                    }
                }
            }
            Ok(out)
        }
        serde_json::Value::Null => Ok(Vec::new()),
        other => Err(serde::de::Error::custom(format!(
            "expected a string or list of strings, got {other}"
        ))),
    }
}

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

/// Lowercase hex sha512 of `data`.
pub fn sha512_hex(data: &[u8]) -> String {
    hex_digest(Sha512::digest(data))
}

fn hex_digest(digest: impl AsRef<[u8]>) -> String {
    let mut out = String::with_capacity(digest.as_ref().len() * 2);
    for byte in digest.as_ref() {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Percent-encode a value for use as a URL query value or path segment.
fn percent_encode(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

/// The base version of a game version string: `"26.3-rc-2"` → `"26.3"`,
/// `"1.19-pre-2"` → `"1.19"`, `"1.21.11"` → `"1.21.11"`.
pub fn base_game_version(version: &str) -> &str {
    for marker in ["-rc-", "-pre-", "-snapshot"] {
        if let Some(pos) = version.find(marker) {
            return &version[..pos];
        }
    }
    version
}

/// Whether `version` supports `game_version`, treating candidates and
/// snapshots of the same base version as equivalent (a `26.3` release works
/// on `26.3-rc-2` and vice versa).
pub fn version_supports_game(version: &MrVersion, game_version: &str) -> bool {
    let base = base_game_version(game_version);
    version
        .game_versions
        .iter()
        .any(|vg| vg == game_version || base_game_version(vg) == base)
}

/// Whether a search result supports `game_version` (see
/// [`version_supports_game`] for the equivalence rules).
pub fn search_result_supports_game(result: &MrSearchResult, game_version: &str) -> bool {
    let base = base_game_version(game_version);
    result
        .versions
        .iter()
        .any(|vg| vg == game_version || base_game_version(vg) == base)
}

/// Whether a search result is a project of `project_type`.
///
/// A hit counts as a match when its primary `project_type` or any of its
/// `all_project_types` equals the type's wire value (e.g. `"resourcepack"`).
/// Hits without type information (older API responses) are accepted, so
/// this filter can only narrow, never wipe out, a result list.
pub fn search_result_is_type(result: &MrSearchResult, project_type: MrProjectType) -> bool {
    if result.project_type.is_empty() && result.all_project_types.is_empty() {
        return true;
    }
    let wire = project_type.as_str();
    result.project_type == wire || result.all_project_types.iter().any(|t| t == wire)
}

/// Maximum number of hits requested per search.
pub const SEARCH_LIMIT: u32 = 30;

/// URL of a search request: the documented `facets` JSON array
/// (`[["project_type:mod"],["versions:1.21.1"]]` — the groups are ANDed),
/// plus `limit`. `game_version` adds the version group when set (and
/// non-blank), `loader` the mod loader. (The older `facets[project_type]=…` spelling is silently
/// ignored by the API, which then ranks every project type and version.)
pub fn search_url(
    query: &str,
    project_type: MrProjectType,
    game_version: Option<&str>,
    loader: Option<&str>,
) -> String {
    let mut facets = vec![vec![format!("project_type:{}", project_type.as_str())]];
    if let Some(game_version) = game_version.filter(|v| !v.trim().is_empty()) {
        facets.push(vec![format!("versions:{}", game_version.trim())]);
    }
    if let Some(loader) = loader {
        facets.push(vec![format!("categories:{loader}")]);
    }
    let facets = serde_json::to_string(&facets).expect("string vectors always serialize");
    format!(
        "{API_BASE_URL}/search?query={}&facets={}&limit={SEARCH_LIMIT}",
        percent_encode(query),
        percent_encode(&facets),
    )
}

/// URL of a project's information document.
pub fn project_url(slug: &str) -> String {
    format!("{API_BASE_URL}/project/{}", percent_encode(slug))
}

/// URL of a project's version list. `game_version` adds the
/// `game_versions` filter when set (and non-blank).
pub fn project_versions_url(slug: &str, game_version: Option<&str>) -> String {
    let mut url = format!("{API_BASE_URL}/project/{}/version", percent_encode(slug));
    if let Some(game_version) = game_version.filter(|v| !v.trim().is_empty()) {
        url.push_str(&format!("?game_versions={}", percent_encode(game_version)));
    }
    url
}

/// Whether `dest` already exists and (when hashes are expected) verifies
/// against them. A hash mismatch means "not verified" (re-download), not an
/// error.
fn is_downloaded_and_verified(
    dest: &Path,
    expected_sha512: Option<&str>,
    expected_sha1: Option<&str>,
) -> Result<bool> {
    if !dest.exists() {
        return Ok(false);
    }
    if expected_sha512.is_none() && expected_sha1.is_none() {
        return Ok(true);
    }
    let data = std::fs::read(dest).map_err(|e| ModrinthError::Io {
        path: dest.to_path_buf(),
        source: e,
    })?;
    if let Some(expected) = expected_sha512 {
        if sha512_hex(&data) != expected.to_lowercase() {
            return Ok(false);
        }
    }
    if let Some(expected) = expected_sha1 {
        if sha1_hex(&data) != expected.to_lowercase() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// GET a JSON document and parse it. HTTP failures surface as typed
/// [`ModrinthError::Http`] / [`ModrinthError::HttpStatus`] /
/// [`ModrinthError::Json`] errors carrying the URL (and status code).
async fn fetch_json<T: serde::de::DeserializeOwned>(
    http: &reqwest::Client,
    url: &str,
) -> Result<T> {
    tracing::debug!(url, "GET {url}");
    let raw = super::http::get_with_retry(http, url, &[])
        .await
        .map_err(|e| ModrinthError::Http {
            url: url.to_string(),
            source: e,
        })?;
    let status = raw.status;
    tracing::debug!(url, %status, "Modrinth API response");
    let text = raw.body;
    if !status.is_success() {
        return Err(ModrinthError::HttpStatus {
            url: url.to_string(),
            status: status.as_u16(),
        });
    }
    let value: T = serde_json::from_str(&text).map_err(|e| ModrinthError::Json {
        url: url.to_string(),
        source: e,
    })?;
    Ok(value)
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// Async client for Modrinth's public API.
///
/// The client is stateless (Modrinth's CDN handles caching), so one client
/// can be shared across the whole app.
#[derive(Debug, Clone)]
pub struct ModrinthClient {
    http: reqwest::Client,
}

fn default_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(concat!("mc-manager/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        // Generous total budget: mod files can be tens of MB.
        .timeout(Duration::from_secs(10 * 60))
        .build()
        .expect("reqwest client builder should succeed with default configuration")
}

impl Default for ModrinthClient {
    fn default() -> Self {
        Self::new()
    }
}

impl ModrinthClient {
    /// Create a client with the default HTTP configuration.
    pub fn new() -> Self {
        Self::with_client(default_http_client())
    }

    /// Create a client with a custom HTTP client (mainly for testing).
    pub fn with_client(http: reqwest::Client) -> Self {
        Self { http }
    }

    /// Search for projects of the given type matching `query`, optionally
    /// restricted to projects that support `game_version`.
    ///
    /// The project type and game version are sent as `facets`, and the
    /// hits are
    /// filtered client-side as well — every returned hit has the requested
    /// type ([`search_result_is_type`]) and, when `game_version` is given,
    /// supports it (see [`version_supports_game`] for the equivalence
    /// rules). Results are ranked by Modrinth (downloads/relevance), not
    /// sorted client-side.
    pub async fn search(
        &self,
        query: &str,
        project_type: MrProjectType,
        game_version: Option<&str>,
        loader: Option<&str>,
    ) -> Result<Vec<MrSearchResult>> {
        let url = search_url(query, project_type, game_version, loader);
        let page: MrSearchResponse = fetch_json(&self.http, &url).await?;
        let by_type: Vec<MrSearchResult> = page
            .hits
            .into_iter()
            .filter(|hit| search_result_is_type(hit, project_type))
            .collect();
        match game_version.filter(|v| !v.trim().is_empty()) {
            Some(game_version) => Ok(by_type
                .into_iter()
                .filter(|hit| search_result_supports_game(hit, game_version))
                .collect()),
            None => Ok(by_type),
        }
    }

    /// Fetch the full information document of a project by slug.
    ///
    /// Returns [`ModrinthError::HttpStatus`] with status 404 when the slug
    /// does not exist.
    pub async fn project(&self, slug: &str) -> Result<MrProject> {
        fetch_json(&self.http, &project_url(slug)).await
    }

    /// Fetch the project's version objects, optionally restricted to one
    /// `game_version`.
    ///
    /// The `game_versions` parameter is sent as documented, but some API
    /// builds ignore it, so the versions are filtered client-side as well —
    /// every returned version supports `game_version` (see
    /// [`version_supports_game`] for the equivalence rules).
    pub async fn project_versions(
        &self,
        slug: &str,
        game_version: Option<&str>,
    ) -> Result<Vec<MrVersion>> {
        let url = project_versions_url(slug, game_version);
        let versions: Vec<MrVersion> = fetch_json(&self.http, &url).await?;
        match game_version.filter(|v| !v.trim().is_empty()) {
            Some(game_version) => Ok(versions
                .into_iter()
                .filter(|version| version_supports_game(version, game_version))
                .collect()),
            None => Ok(versions),
        }
    }

    /// Download the version's primary file to `dest` (the caller chooses the
    /// path, e.g. `<installation>/mods/{filename}`).
    ///
    /// The sha512 (and sha1, when the API provides one) of the streamed
    /// bytes is verified before the file is moved into place. Returns
    /// `true` when a download happened, `false` when `dest` already existed
    /// and verified.
    pub async fn download_version(&self, version: &MrVersion, dest: &Path) -> Result<bool> {
        let url = version
            .download_url()
            .ok_or_else(|| ModrinthError::NoDownloadableFile(version.version_number.clone()))?;
        self.download_with_hashes(url, dest, version.sha512(), version.sha1())
            .await
    }

    /// Download `url` to `dest`, verifying sha512 (and sha1, when given) of
    /// the streamed bytes.
    ///
    /// - Skips (returns `false`) when `dest` already exists and verifies.
    /// - Downloads to a temporary sibling file first, then renames into
    ///   place, so a partial or corrupt file can never be mistaken for a
    ///   finished download. A failed verification removes the temp file and
    ///   returns a typed mismatch error.
    ///
    /// Returns `true` when a download happened, `false` when the file was
    /// already present and verified.
    pub async fn download_with_hashes(
        &self,
        url: &str,
        dest: &Path,
        expected_sha512: Option<&str>,
        expected_sha1: Option<&str>,
    ) -> Result<bool> {
        if is_downloaded_and_verified(dest, expected_sha512, expected_sha1)? {
            tracing::debug!(url, path = %dest.display(), "skipping, file already verified");
            return Ok(false);
        }

        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| ModrinthError::Io {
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
            .map_err(|e| ModrinthError::Http {
                url: url.to_string(),
                source: e,
            })?;
        let status = response.status();
        if !status.is_success() {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(ModrinthError::HttpStatus {
                url: url.to_string(),
                status: status.as_u16(),
            });
        }

        let mut file = tokio::fs::File::create(&tmp)
            .await
            .map_err(|e| ModrinthError::Io {
                path: tmp.clone(),
                source: e,
            })?;
        let mut sha512 = Sha512::new();
        let mut sha1 = Sha1::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.try_next().await.map_err(|e| ModrinthError::Http {
            url: url.to_string(),
            source: e,
        })? {
            sha512.update(&chunk);
            sha1.update(&chunk);
            file.write_all(&chunk)
                .await
                .map_err(|e| ModrinthError::Io {
                    path: tmp.clone(),
                    source: e,
                })?;
        }
        file.flush().await.map_err(|e| ModrinthError::Io {
            path: tmp.clone(),
            source: e,
        })?;
        let actual_sha512 = hex_digest(sha512.finalize());
        let actual_sha1 = hex_digest(sha1.finalize());

        if let Some(expected) = expected_sha512 {
            if actual_sha512 != expected.to_lowercase() {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(ModrinthError::Sha512Mismatch {
                    url: url.to_string(),
                    expected: expected.to_lowercase(),
                    actual: actual_sha512,
                });
            }
        }
        if let Some(expected) = expected_sha1 {
            if actual_sha1 != expected.to_lowercase() {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(ModrinthError::Sha1Mismatch {
                    url: url.to_string(),
                    expected: expected.to_lowercase(),
                    actual: actual_sha1,
                });
            }
        }

        tokio::fs::rename(&tmp, dest)
            .await
            .map_err(|e| ModrinthError::Io {
                path: dest.to_path_buf(),
                source: e,
            })?;
        Ok(true)
    }
}

// ---------------------------------------------------------------------------
// Tests (offline; use recorded fixtures under tests/fixtures/modrinth)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/modrinth");

    fn fixture(name: &str) -> String {
        let path = Path::new(FIXTURES).join(name);
        std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
    }

    // -- URL construction -----------------------------------------------------

    #[test]
    fn search_url_with_and_without_game_version() {
        // facets=[["project_type:mod"]], percent-encoded.
        assert_eq!(
            search_url("sodium", MrProjectType::Mod, None, None),
            "https://api.modrinth.com/v2/search?query=sodium\
             &facets=%5B%5B%22project_type%3Amod%22%5D%5D&limit=30"
        );
        // facets=[["project_type:resourcepack"],["versions:1.21.11"]].
        assert_eq!(
            search_url("sodium", MrProjectType::ResourcePack, Some("1.21.11"), None),
            "https://api.modrinth.com/v2/search?query=sodium\
             &facets=%5B%5B%22project_type%3Aresourcepack%22%5D%2C%5B%22versions%3A1.21.11%22%5D%5D\
             &limit=30"
        );
        // Blank game versions are omitted.
        assert_eq!(
            search_url("sodium", MrProjectType::Mod, Some("  "), None),
            search_url("sodium", MrProjectType::Mod, None, None)
        );
    }

    #[test]
    fn search_url_facets_decode_to_the_documented_json() {
        let url = search_url("Sodium Engine", MrProjectType::Mod, Some("26.3"), None);
        let parsed = url::Url::parse(&url).unwrap();
        let pairs: std::collections::HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        assert_eq!(pairs["query"], "Sodium Engine");
        assert_eq!(
            pairs["facets"],
            r#"[["project_type:mod"],["versions:26.3"]]"#
        );
        assert_eq!(pairs["limit"], "30");

        let url = search_url("jei", MrProjectType::Mod, Some("1.21.1"), Some("neoforge"));
        let parsed = url::Url::parse(&url).unwrap();
        let pairs: std::collections::HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        assert_eq!(
            pairs["facets"],
            r#"[["project_type:mod"],["versions:1.21.1"],["categories:neoforge"]]"#
        );
    }

    #[test]
    fn project_urls_encode_slugs() {
        assert_eq!(
            project_url("sodium"),
            "https://api.modrinth.com/v2/project/sodium"
        );
        assert_eq!(
            project_versions_url("sodium", None),
            "https://api.modrinth.com/v2/project/sodium/version"
        );
        assert_eq!(
            project_versions_url("sodium", Some("1.21.1")),
            "https://api.modrinth.com/v2/project/sodium/version?game_versions=1.21.1"
        );
        // Path segments are fully encoded — a malicious slug cannot escape
        // the /project/ path segment.
        assert_eq!(
            project_url("a/b"),
            "https://api.modrinth.com/v2/project/a%2Fb"
        );
    }

    // -- search fixture ---------------------------------------------------------

    #[test]
    fn parses_search_fixture() {
        let page: MrSearchResponse = serde_json::from_str(&fixture("search_sodium.json")).unwrap();
        assert_eq!(page.total_hits, Some(371));
        assert_eq!(page.offset, Some(0));
        assert_eq!(page.limit, Some(10));
        assert_eq!(page.hits.len(), 2);

        let sodium = &page.hits[0];
        assert_eq!(sodium.slug, "sodium");
        assert_eq!(sodium.title, "Sodium");
        assert!(sodium
            .description
            .starts_with("A high-performance rendering engine"));
        assert_eq!(sodium.downloads, 250_747_268);
        // The hit's project type is parsed (used for the client-side type
        // filter, since some API builds ignore the facet).
        assert_eq!(sodium.project_type, "mod");
        assert_eq!(sodium.all_project_types, vec!["mod".to_string()]);
        assert_eq!(
            sodium.icon_url.as_deref(),
            Some(
                "https://cdn.modrinth.com/data/AANobbMI/\
                  295862f4724dc3f78df3447ad6072b2dcd3ef0c9_96.webp"
            )
        );

        let extra = &page.hits[1];
        assert_eq!(extra.slug, "sodium-extra");
        assert_eq!(extra.title, "Sodium Extra");
        assert!(extra.downloads > 0);

        // Search hits list the supported game versions (trimmed in the
        // fixture, but the first/last entries are intact).
        assert!(sodium.versions.iter().any(|v| v == "1.16.3"));
        assert!(sodium.versions.last().map(String::as_str) == Some("1.18"));
        assert!(search_result_supports_game(sodium, "1.16.3"));
        assert!(!search_result_supports_game(sodium, "1.21.11"));
    }

    // -- game version filtering ------------------------------------------------------

    #[test]
    fn base_game_version_strips_candidate_and_snapshot_markers() {
        assert_eq!(base_game_version("26.3"), "26.3");
        assert_eq!(base_game_version("1.21.11"), "1.21.11");
        assert_eq!(base_game_version("26.3-rc-2"), "26.3");
        assert_eq!(base_game_version("1.19-pre-2"), "1.19");
        assert_eq!(base_game_version("1.20-snapshot-3"), "1.20");
    }

    #[test]
    fn version_supports_game_uses_base_equivalence() {
        let parse = |game_versions: &[&str]| -> MrVersion {
            serde_json::from_value(serde_json::json!({
                "id": "x",
                "version_number": "1.0",
                "game_versions": game_versions
            }))
            .unwrap()
        };
        // Exact match.
        assert!(version_supports_game(&parse(&["1.21.1"]), "1.21.1"));
        // Candidate of the same base version counts as supported (and back).
        assert!(version_supports_game(&parse(&["26.3"]), "26.3-rc-2"));
        assert!(version_supports_game(&parse(&["26.3-rc-2"]), "26.3"));
        // Different versions do not match.
        assert!(!version_supports_game(&parse(&["26.2"]), "26.3"));
        assert!(!version_supports_game(&parse(&["26.3-rc-1"]), "26.4"));
        // A version that declares no game versions supports nothing.
        assert!(!version_supports_game(&parse(&[]), "1.21.1"));
    }

    #[test]
    fn search_hit_icon_url_may_be_null() {
        let text = r#"{
            "hits": [{
                "project_id": "x",
                "slug": "no-icon",
                "title": "No Icon",
                "description": "d",
                "downloads": 5,
                "icon_url": null
            }],
            "total_hits": 1
        }"#;
        let page: MrSearchResponse = serde_json::from_str(text).unwrap();
        assert_eq!(page.hits.len(), 1);
        assert_eq!(page.hits[0].slug, "no-icon");
        assert!(page.hits[0].icon_url.is_none());
    }

    #[test]
    fn search_result_is_type_matches_primary_and_all_types() {
        let parse = |project_type: &str, all: &[&str]| -> MrSearchResult {
            serde_json::from_value(serde_json::json!({
                "slug": "s",
                "title": "T",
                "description": "d",
                "downloads": 1,
                "project_type": project_type,
                "all_project_types": all
            }))
            .unwrap()
        };
        // A hit matches when its primary type is the requested one.
        assert!(search_result_is_type(
            &parse("resourcepack", &[]),
            MrProjectType::ResourcePack
        ));
        assert!(search_result_is_type(
            &parse("mod", &[]),
            MrProjectType::Mod
        ));
        // A project listed under several types matches via all_project_types.
        assert!(search_result_is_type(
            &parse("mod", &["mod", "resourcepack"]),
            MrProjectType::ResourcePack
        ));
        // Other types do not match (this is what keeps mods out of a
        // resource-pack search when the API ignores the facet).
        assert!(!search_result_is_type(
            &parse("mod", &["mod"]),
            MrProjectType::ResourcePack
        ));
        assert!(!search_result_is_type(
            &parse("modpack", &[]),
            MrProjectType::ResourcePack
        ));
        // Hits without type information (older API responses) are accepted:
        // the filter may only narrow, never wipe out, a result list.
        let legacy: MrSearchResult = serde_json::from_value(serde_json::json!({
            "slug": "legacy", "title": "T", "description": "d", "downloads": 1
        }))
        .unwrap();
        assert!(search_result_is_type(&legacy, MrProjectType::ResourcePack));
        assert!(search_result_is_type(&legacy, MrProjectType::Mod));
    }

    // -- project fixture ----------------------------------------------------------

    #[test]
    fn parses_project_fixture() {
        let project: MrProject = serde_json::from_str(&fixture("project_sodium.json")).unwrap();
        assert_eq!(project.id, "AANobbMI");
        assert_eq!(project.slug, "sodium");
        assert_eq!(project.title, "Sodium");
        assert_eq!(project.project_type, "mod");
        assert!(project
            .description
            .starts_with("A high-performance rendering engine"));
        assert_eq!(project.downloads, 250_991_120);
        assert_eq!(project.followers, Some(42_705));
        assert_eq!(
            project.icon_url.as_deref(),
            Some(
                "https://cdn.modrinth.com/data/AANobbMI/\
                  295862f4724dc3f78df3447ad6072b2dcd3ef0c9_96.webp"
            )
        );
        assert_eq!(
            project.loaders,
            vec![
                "fabric".to_string(),
                "neoforge".to_string(),
                "quilt".to_string()
            ]
        );
        // game_versions arrive ascending; the helper returns the newest.
        assert_eq!(
            project.game_versions.first().map(String::as_str),
            Some("1.16.3")
        );
        assert_eq!(project.latest_game_version(), Some("26.3-rc-2"));
        assert_eq!(project.environment, vec!["client_only".to_string()]);
        assert_eq!(project.client_side.as_deref(), Some("required"));
        assert_eq!(project.server_side.as_deref(), Some("unsupported"));
        assert_eq!(project.status.as_deref(), Some("approved"));
        assert_eq!(
            project.published.as_deref(),
            Some("2021-01-03T00:53:34.185936Z")
        );
        assert_eq!(
            project.source_url.as_deref(),
            Some("https://github.com/CaffeineMC/sodium")
        );
    }

    #[test]
    fn a_project_is_read_whatever_its_page_looks_like() {
        // JEI's gallery images have no description.
        let project: MrProject = serde_json::from_str(
            r#"{"id": "u6dRKJwZ", "slug": "jei", "title": "Just Enough Items (JEI)",
                "project_type": "mod", "loaders": ["neoforge"],
                "license": {"id": "MIT", "name": "MIT License", "url": null},
                "donation_urls": null,
                "gallery": [{"url": "https://x", "title": null, "description": null}]}"#,
        )
        .unwrap();
        assert_eq!(project.slug, "jei");
    }

    // -- versions fixture ----------------------------------------------------------

    #[test]
    fn parses_project_versions_fixture() {
        let versions: Vec<MrVersion> =
            serde_json::from_str(&fixture("project_versions_sodium.json")).unwrap();
        assert_eq!(versions.len(), 2);

        let stable = &versions[0];
        assert_eq!(stable.id, "VHtnT9Q4");
        assert_eq!(stable.project_id.as_deref(), Some("AANobbMI"));
        assert_eq!(stable.version_number, "mc26.3-0.9.2-neoforge");
        assert_eq!(
            stable.name.as_deref(),
            Some("Sodium 0.9.2 for NeoForge 26.3")
        );
        assert_eq!(stable.display_name(), "Sodium 0.9.2 for NeoForge 26.3");
        assert_eq!(stable.version_type.as_deref(), Some("release"));
        assert_eq!(stable.game_versions, vec!["26.3".to_string()]);
        assert_eq!(stable.loaders, vec!["neoforge".to_string()]);
        assert_eq!(stable.environment, vec!["client_only".to_string()]);
        assert!(stable.dependencies.is_empty());
        assert!(stable.downloads > 0);

        // File accessors resolve to the primary file.
        let file = stable.primary_file().expect("a file");
        assert!(file.primary);
        assert_eq!(file.size, 1_208_169);
        assert_eq!(
            stable.download_url(),
            Some(
                "https://cdn.modrinth.com/data/AANobbMI/versions/VHtnT9Q4/\
                 sodium-neoforge-0.9.2%2Bmc26.3.jar"
            )
        );
        assert_eq!(stable.file_name(), Some("sodium-neoforge-0.9.2+mc26.3.jar"));
        assert_eq!(stable.file_size(), Some(1_208_169));
        assert!(stable.is_primary());
        let sha512 = stable.sha512().expect("sha512");
        assert_eq!(sha512.len(), 128);
        assert!(sha512.starts_with("f5b62730bbee7d11"));
        assert!(sha512.chars().all(|c| c.is_ascii_hexdigit()));
        let sha1 = stable.sha1().expect("sha1");
        assert_eq!(sha1.len(), 40);
        assert!(sha1.starts_with("9015607e5ae2c5b9"));

        // The second entry carries dependencies.
        let old = &versions[1];
        assert_eq!(old.version_number, "mc1.20.1-0.5.0");
        assert_eq!(old.dependencies.len(), 2);
        let dep = &old.dependencies[0];
        assert_eq!(dep.project_id.as_deref(), Some("yM94ont6"));
        assert_eq!(dep.project_ref(), Some("yM94ont6"));
        assert_eq!(dep.kind, DependencyKind::Incompatible);
        assert!(dep.version.is_none());
        assert!(dep.project_slug.is_none());
        assert!(dep.environment.is_none());
    }

    #[test]
    fn version_defaults_for_minimal_json() {
        let version: MrVersion =
            serde_json::from_str(r#"{"id": "abc", "version_number": "1.0"}"#).unwrap();
        assert_eq!(version.id, "abc");
        assert_eq!(version.version_number, "1.0");
        assert!(version.name.is_none());
        assert_eq!(version.display_name(), "1.0");
        assert!(version.files.is_empty());
        assert!(version.dependencies.is_empty());
        assert!(version.environment.is_empty());
        assert!(version.primary_file().is_none());
        assert!(version.download_url().is_none());
        assert!(version.file_size().is_none());
        assert!(version.sha512().is_none());
        assert!(version.sha1().is_none());
        assert!(!version.is_primary());
    }

    #[test]
    fn version_falls_back_to_legacy_top_level_file_fields() {
        // The older API shape kept the file info on the version object.
        let sha512 = "ab".repeat(64);
        let sha1 = "cd".repeat(20);
        let text = format!(
            r#"{{
                "id": "abc",
                "version_number": "1.0",
                "name": "Legacy 1.0",
                "download_url": "https://cdn.modrinth.com/data/x/versions/abc/legacy.jar",
                "file_size": 1234,
                "file_name": "legacy.jar",
                "primary": true,
                "file_hashes": {{"sha512": "{sha512}", "sha1": "{sha1}"}},
                "dependencies": []
            }}"#
        );
        let version: MrVersion = serde_json::from_str(&text).unwrap();
        assert_eq!(
            version.download_url(),
            Some("https://cdn.modrinth.com/data/x/versions/abc/legacy.jar")
        );
        assert_eq!(version.file_size(), Some(1234));
        assert_eq!(version.file_name(), Some("legacy.jar"));
        assert!(version.is_primary());
        assert_eq!(version.sha512(), Some(sha512.as_str()));
        assert_eq!(version.sha1(), Some(sha1.as_str()));
    }

    #[test]
    fn required_client_dependencies_filters_kind_and_environment() {
        let parse = |deps: Vec<serde_json::Value>| -> MrVersion {
            serde_json::from_value(serde_json::json!({
                "id": "v1",
                "version_number": "1.0",
                "dependencies": deps
            }))
            .unwrap()
        };
        let version = parse(vec![
            serde_json::json!({"project_slug": "client-dep"}), // required (default kind), no env → universal
            serde_json::json!({"project_slug": "client-only", "environment": "client_only"}),
            serde_json::json!({"project_slug": "both-sides", "environment": "client_and_server"}),
            serde_json::json!({"project_id": "by-id", "environment": "client_only"}),
            // Dropped: server-only, optional, incompatible, unknown kind.
            serde_json::json!({"project_slug": "server-dep", "environment": "server_only"}),
            serde_json::json!({"project_slug": "opt-dep", "dependency_type": "optional"}),
            serde_json::json!({"project_slug": "bad-dep", "dependency_type": "incompatible"}),
            serde_json::json!({"project_slug": "mystery", "dependency_type": "weird"}),
        ]);
        assert_eq!(
            required_client_dependencies(&version),
            vec!["client-dep", "client-only", "both-sides", "by-id"]
        );
        // A version without dependencies has none.
        let empty: MrVersion =
            serde_json::from_value(serde_json::json!({"id": "v", "version_number": "1"})).unwrap();
        assert!(required_client_dependencies(&empty).is_empty());
    }

    #[test]
    fn dependency_kind_mapping() {
        let parse = |value: &str| -> DependencyKind {
            #[derive(Deserialize)]
            struct Wrapper {
                #[serde(rename = "dependency_type")]
                kind: DependencyKind,
            }
            let wrapper: Wrapper =
                serde_json::from_value(serde_json::json!({"dependency_type": value})).unwrap();
            wrapper.kind
        };
        assert_eq!(parse("required"), DependencyKind::Required);
        assert_eq!(parse("optional"), DependencyKind::Optional);
        assert_eq!(parse("incompatible"), DependencyKind::Incompatible);
        // Unknown values must not break parsing.
        assert_eq!(parse("something_new"), DependencyKind::Unknown);
    }

    #[test]
    fn environment_accepts_string_and_list() {
        #[derive(Deserialize)]
        struct Wrapper {
            #[serde(default, deserialize_with = "de_string_or_list")]
            environment: Vec<String>,
        }
        let w: Wrapper =
            serde_json::from_value(serde_json::json!({"environment": "client_only"})).unwrap();
        assert_eq!(w.environment, vec!["client_only".to_string()]);
        let w: Wrapper = serde_json::from_value(serde_json::json!({
            "environment": ["client_and_server", "client_only"]
        }))
        .unwrap();
        assert_eq!(
            w.environment,
            vec!["client_and_server".to_string(), "client_only".to_string()]
        );
        let w: Wrapper = serde_json::from_value(serde_json::json!({"environment": null})).unwrap();
        assert!(w.environment.is_empty());
        let w: Wrapper = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(w.environment.is_empty());
    }

    // -- hashing ---------------------------------------------------------------------

    #[test]
    fn sha512_hex_known_vector() {
        // Cross-checked with `printf 'hello modrinth' | sha512sum`.
        assert_eq!(
            sha512_hex(b"hello modrinth"),
            "a1e190a7fa8a5f287d991e9df67c92601092f6349b05dfb957048872679fbbece\
             31f9418a52e96b5ed4bc7ffc622b50cd32a4ccf9edcbffd00356e323785a6c2"
        );
    }

    #[test]
    fn sha1_hex_known_vector() {
        // Cross-checked with `printf 'hello modrinth' | sha1sum`.
        assert_eq!(
            sha1_hex(b"hello modrinth"),
            "771cdb32c30dbb305879fe0eb2d77aa993f45c02"
        );
    }

    // -- download skip logic (offline) ---------------------------------------------------

    #[tokio::test]
    async fn existing_verified_file_is_skipped_without_network() {
        let dir =
            std::env::temp_dir().join(format!("mc-manager-modrinth-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sodium.jar");
        let contents = b"hello modrinth";
        std::fs::write(&file, contents).unwrap();

        // A client pointed at a closed port on loopback: any actual request
        // would fail fast, so a successful call proves the file was verified
        // without touching the network.
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let client = ModrinthClient::with_client(http);
        let url = "http://127.0.0.1:1/sodium.jar";

        let sha512 = sha512_hex(contents);
        let sha1 = sha1_hex(contents);
        assert!(
            !client
                .download_with_hashes(url, &file, Some(&sha512), Some(&sha1))
                .await
                .unwrap(),
            "verified file must be skipped"
        );

        // A wrong expected hash means "not verified": a re-download is
        // attempted (and fails against the dead endpoint, which is expected).
        assert!(matches!(
            client
                .download_with_hashes(url, &file, Some("0".repeat(128).as_str()), None)
                .await,
            Err(ModrinthError::Http { .. })
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
