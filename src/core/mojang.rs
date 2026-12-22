//! Client for Mojang's public Minecraft (Java Edition) APIs.
//!
//! Covers the version manifest, per-version JSON, asset indexes/objects and
//! Mojang-maven library artifacts. All local state lives under the
//! application data directory:
//!
//! - `mojang-cache/`  — cached JSON (manifest, version files, asset indexes)
//! - `libraries/`     — Mojang-maven artifacts at their maven paths
//! - `assets/objects/` — asset files addressed by sha1
//!
//! The current Mojang JSON format uses camelCase keys (`mainClass`,
//! `javaVersion`, `assetIndex`, ...); older releases use snake_case /
//! legacy shapes. Deserialization accepts both where relevant.

use super::disk_space;
use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures::TryStreamExt;
use serde::{Deserialize, Deserializer, Serialize};
use sha1::Digest;
use thiserror::Error;
use tokio::io::AsyncWriteExt;

/// URL of the version manifest (v2).
pub const VERSION_MANIFEST_URL: &str =
    "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";
/// Base URL of individual asset objects.
pub const ASSET_OBJECT_BASE_URL: &str = "https://resources.download.minecraft.net";
/// Base URL of the Mojang maven library repository.
pub const LIBRARY_MAVEN_BASE_URL: &str = "https://libraries.minecraft.net";

/// Directory (under the data dir) that caches downloaded JSON.
pub const CACHE_DIR: &str = "mojang-cache";
/// Directory (under the data dir) for Mojang-maven library artifacts.
pub const LIBRARIES_DIR: &str = "libraries";
/// Directory (under the data dir) for asset objects.
pub const ASSETS_DIR: &str = "assets";

/// Errors produced by the Mojang client.
#[derive(Debug, Error)]
pub enum MojangError {
    #[error("HTTP request to {url} failed: {source}")]
    Http {
        url: String,
        #[source]
        source: reqwest::Error,
    },
    #[error("server returned HTTP {status} for {url}")]
    HttpStatus { url: String, status: u16 },
    #[error("I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse JSON from {url}: {source}")]
    Json {
        url: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("sha1 mismatch for {url}: expected {expected}, got {actual}")]
    Sha1Mismatch {
        url: String,
        expected: String,
        actual: String,
    },
    #[error("version '{0}' not found in the version manifest")]
    VersionNotFound(String),
    #[error("asset '{0}' not found in the asset index")]
    AssetNotFound(String),
    #[error("library '{name}' has no usable artifact path: {reason}")]
    LibraryPath { name: String, reason: String },
    #[error("invalid {field}: {reason}")]
    Invalid { field: String, reason: String },
}

/// Convenience result type for Mojang client calls.
pub type Result<T> = std::result::Result<T, MojangError>;

// ---------------------------------------------------------------------------
// Version manifest (version_manifest_v2.json)
// ---------------------------------------------------------------------------

/// Parsed version manifest: the newest versions plus pointers to their JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub latest: LatestVersions,
    pub versions: Vec<VersionList>,
}

/// The newest release and snapshot ids.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatestVersions {
    pub release: String,
    pub snapshot: String,
}

/// One entry in the version manifest (a single Minecraft version).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionList {
    pub id: String,
    /// `"release"`, `"snapshot"` or `"old_release"`.
    #[serde(rename = "type")]
    pub kind: String,
    /// URL of this version's JSON document.
    pub url: String,
    /// sha1 of the version JSON at `url` (used to verify the local cache).
    pub sha1: String,
    pub release_time: String,
    pub time: String,
    #[serde(default)]
    pub compliance_level: Option<u32>,
}

// ---------------------------------------------------------------------------
// Version JSON (e.g. 1.21.11.json)
// ---------------------------------------------------------------------------

/// Parsed per-version JSON document.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionManifest {
    pub id: String,
    /// `"release"`, `"snapshot"` or `"old_release"`.
    #[serde(rename = "type")]
    pub kind: String,
    pub release_time: String,
    pub time: String,
    /// Asset index id (e.g. `"29"`). Mojang emits a number in some releases
    /// and a string in others; both are accepted.
    #[serde(deserialize_with = "de_string_or_number")]
    pub assets: String,
    /// Pointer to the asset index document.
    pub asset_index: AssetIndexRef,
    pub main_class: String,
    /// Required Java version. Legacy releases use a plain number, modern
    /// releases use `{"majorVersion": N, "component": "..."}`. A handful of
    /// 2013 versions (1.6.x, 13w3x snapshots) omit the field entirely; they
    /// run on Java 8 like every other pre-1.17 release.
    #[serde(default = "legacy_java_version", deserialize_with = "de_java_version")]
    pub java_version: JavaVersion,
    pub downloads: Downloads,
    #[serde(default)]
    pub libraries: Vec<Library>,
    /// 1.13+: raw `{"game": [...], "jvm": [...]}` kept as-is for later
    /// variable substitution.
    #[serde(default)]
    pub arguments: serde_json::Value,
    /// 1.13+: rare per-OS extra JVM arguments, kept raw.
    #[serde(default, rename = "arguments-mac")]
    pub arguments_mac: Option<serde_json::Value>,
    /// Pre-1.13: a single string of game arguments.
    #[serde(default, rename = "minecraftArguments")]
    pub minecraft_arguments: Option<String>,
    #[serde(default)]
    pub compliance_level: Option<u32>,
}

/// Required Java runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JavaVersion {
    pub major: u32,
    /// E.g. `"java-runtime-delta"` (only present in the modern object form).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub component: Option<String>,
}

impl fmt::Display for JavaVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.component {
            Some(component) => write!(f, "Java {} ({component})", self.major),
            None => write!(f, "Java {}", self.major),
        }
    }
}

/// Available downloadable artifacts for a version.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Downloads {
    /// Some very old releases have no client artifact.
    #[serde(default)]
    pub client: Option<Download>,
    /// Old releases (pre-1.13) have no dedicated server artifact.
    #[serde(default)]
    pub server: Option<Download>,
}

/// A single downloadable file (client/server jar, mappings, ...).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Download {
    pub url: String,
    pub sha1: String,
    #[serde(default)]
    pub size: Option<u64>,
}

/// Pointer to an asset index document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssetIndexRef {
    pub id: String,
    /// sha1 of the asset index document at `url`.
    pub sha1: String,
    pub size: u64,
    #[serde(default)]
    pub total_size: Option<u64>,
    pub url: String,
}

/// Parsed asset index: a map from asset path to its object.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetIndex {
    /// Whether asset paths map into a `resources/` subdirectory
    /// (legacy versions only).
    #[serde(default)]
    pub map_to_resources: bool,
    /// Virtual assets (e.g. virtual legacy sounds), kept raw if present.
    #[serde(default, rename = "virtual")]
    pub virtual_: Option<serde_json::Value>,
    /// Asset path (e.g. `textures/block/dirt.png`) -> object.
    pub objects: HashMap<String, AssetObject>,
}

/// One asset object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetObject {
    /// 40-char sha1 hex; also the last path segment of the object URL.
    pub hash: String,
    pub size: u64,
}

// ---------------------------------------------------------------------------
// Libraries
// ---------------------------------------------------------------------------

/// A dependency declared by a version.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Library {
    /// Maven coordinates: `group:artifact:version[:classifier]`.
    pub name: String,
    #[serde(default)]
    pub downloads: Option<LibraryDownloads>,
    /// Per-OS native library paths, kept raw.
    #[serde(default)]
    pub natives: Option<serde_json::Value>,
    /// Zip-extraction rules (natives), kept as a struct.
    #[serde(default)]
    pub extract: Option<Extract>,
    /// OS/feature rules deciding whether this library applies, kept raw.
    #[serde(default)]
    pub rules: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Extract {
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub index: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LibraryDownloads {
    #[serde(default)]
    pub artifact: Option<LibraryArtifact>,
    #[serde(default)]
    pub classifiers: Option<HashMap<String, LibraryArtifact>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryArtifact {
    /// Maven-style relative path (e.g. `com/mojang/authlib/6.0.44/authlib-6.0.44.jar`).
    pub path: String,
    pub url: String,
    pub sha1: String,
    #[serde(default)]
    pub size: Option<u64>,
    /// Some manifests carry a per-artifact result marker; ignored otherwise.
    #[serde(default)]
    pub result: Option<String>,
}

// ---------------------------------------------------------------------------
// Lenient deserializers (legacy vs. modern Mojang JSON)
// ---------------------------------------------------------------------------

/// Accept a JSON string or number, normalizing to `String`.
fn de_string_or_number<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    match value {
        serde_json::Value::String(s) => Ok(s),
        serde_json::Value::Number(n) => Ok(n.to_string()),
        other => Err(serde::de::Error::custom(format!(
            "expected a string or number, got {other}"
        ))),
    }
}

/// Java requirement assumed when a version JSON has no `javaVersion` field.
fn legacy_java_version() -> JavaVersion {
    JavaVersion {
        major: 8,
        component: None,
    }
}

/// Accept the legacy `javaVersion: 8` form and the modern
/// `javaVersion: {"majorVersion": 21, "component": "..."}` form.
fn de_java_version<'de, D>(deserializer: D) -> std::result::Result<JavaVersion, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    match value {
        serde_json::Value::Number(n) => n
            .as_u64()
            .map(|n| JavaVersion {
                major: n as u32,
                component: None,
            })
            .ok_or_else(|| serde::de::Error::custom("javaVersion number out of range")),
        serde_json::Value::Object(map) => {
            let major = map
                .get("majorVersion")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| {
                    serde::de::Error::custom("javaVersion object is missing 'majorVersion'")
                })?;
            let component = map
                .get("component")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            Ok(JavaVersion {
                major: major as u32,
                component,
            })
        }
        other => Err(serde::de::Error::custom(format!(
            "expected a number or object, got {other}"
        ))),
    }
}

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

/// Lowercase hex sha1 of `data`.
pub fn sha1_hex(data: &[u8]) -> String {
    let mut hasher = sha1::Sha1::new();
    hasher.update(data);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(40);
    for byte in digest.iter() {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// sha1 of a file's contents (blocking; files are at most a few hundred MB).
fn sha1_file(path: &Path) -> Result<String> {
    let data = std::fs::read(path).map_err(|e| MojangError::Io {
        path: path.to_path_buf(),
        source: e,
    })?;
    Ok(sha1_hex(&data))
}

/// Whether `dest` already exists and (when a sha1 is expected) verifies.
fn is_downloaded_and_verified(dest: &Path, expected_sha1: Option<&str>) -> Result<bool> {
    if !dest.exists() {
        return Ok(false);
    }
    match expected_sha1 {
        Some(expected) => Ok(sha1_file(dest)? == expected.to_lowercase()),
        None => Ok(true),
    }
}

/// URL of a single asset object:
/// `https://resources.download.minecraft.net/{first-2-chars}/{hash}`.
pub fn asset_object_url(hash: &str) -> Result<String> {
    if hash.len() < 2 {
        return Err(MojangError::Invalid {
            field: "asset hash".into(),
            reason: "shorter than 2 characters".into(),
        });
    }
    Ok(format!("{ASSET_OBJECT_BASE_URL}/{}/{hash}", &hash[..2]))
}

/// Derive the maven path of a library's main artifact from its coordinates.
///
/// `com.mojang:authlib:6.0.44` -> `com/mojang/authlib/6.0.44/authlib-6.0.44.jar`;
/// an optional `:classifier` becomes `artifact-version-classifier.jar`.
pub fn maven_path_from_name(name: &str) -> std::result::Result<String, String> {
    let mut parts = name.splitn(4, ':');
    let group = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing group id".to_string())?;
    let artifact = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing artifact id".to_string())?;
    let version = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing version".to_string())?;
    let classifier = parts.next().filter(|s| !s.is_empty());
    let base = format!("{artifact}-{version}");
    let file_name = match classifier {
        Some(c) => format!("{base}-{c}.jar"),
        None => format!("{base}.jar"),
    };
    Ok(format!(
        "{}/{}/{}/{}",
        group.replace('.', "/"),
        artifact,
        version,
        file_name
    ))
}

/// Maven-style relative path of a library's main artifact.
///
/// Prefers the authoritative `downloads.artifact.path` from the version JSON
/// and falls back to deriving the path from the library's coordinates.
pub fn library_artifact_rel_path(library: &Library) -> Result<String> {
    if let Some(downloads) = library.downloads.as_ref() {
        if let Some(artifact) = downloads.artifact.as_ref() {
            if !artifact.path.is_empty() {
                return Ok(artifact.path.replace('\\', "/"));
            }
        }
    }
    maven_path_from_name(&library.name).map_err(|reason| MojangError::LibraryPath {
        name: library.name.clone(),
        reason,
    })
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// Async client for Mojang's public APIs, caching JSON under
/// `<data_dir>/mojang-cache/`.
#[derive(Debug, Clone)]
pub struct MojangClient {
    data_dir: PathBuf,
    http: reqwest::Client,
    /// When set (tests), all hardcoded Mojang URLs are redirected under
    /// this base: the version manifest, asset objects and the maven
    /// library base. Version-specific documents (version JSON, asset
    /// index, artifact URLs) are always data-driven from the JSON itself.
    api_base: Option<String>,
}

fn default_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(concat!("mc-manager/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        // Generous total budget: server jars can exceed 50 MB.
        .timeout(Duration::from_secs(10 * 60))
        .build()
        .expect("reqwest client builder should succeed with default configuration")
}

impl MojangClient {
    /// Create a client storing all data under `data_dir` (the MCManager data dir).
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            http: default_http_client(),
            api_base: None,
        }
    }

    /// Create a client with a custom HTTP client (mainly for testing).
    pub fn with_client(data_dir: impl Into<PathBuf>, http: reqwest::Client) -> Self {
        Self {
            data_dir: data_dir.into(),
            http,
            api_base: None,
        }
    }

    /// Redirect the hardcoded Mojang URLs (version manifest, asset
    /// objects, maven library base) to `api_base` — used by hermetic
    /// tests that serve the Mojang API from a local endpoint.
    pub fn with_api_base(mut self, api_base: impl Into<String>) -> Self {
        self.api_base = Some(api_base.into());
        self
    }

    /// The version manifest URL for this client (redirected when an
    /// `api_base` is set).
    fn manifest_url(&self) -> String {
        match &self.api_base {
            Some(base) => format!("{base}/mc/game/version_manifest_v2.json"),
            None => VERSION_MANIFEST_URL.to_string(),
        }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    fn cache_dir(&self) -> PathBuf {
        self.data_dir.join(CACHE_DIR)
    }

    // -- version manifest ----------------------------------------------------

    /// Fetch the version manifest, using the local cache when it is present
    /// and parseable. Pass `force_refresh` to always hit the network.
    pub async fn version_manifest(&self, force_refresh: bool) -> Result<Manifest> {
        let cache = self.cache_dir().join("version_manifest_v2.json");
        let url = self.manifest_url();
        if !force_refresh {
            match Self::cached_json::<Manifest>(&cache, &url).await {
                Some(Ok(manifest)) => return Ok(manifest),
                Some(Err(e)) => {
                    tracing::warn!(error = %e, "corrupt version-manifest cache; refetching");
                }
                None => {}
            }
        }
        let (manifest, text) = fetch_json::<Manifest>(&self.http, &url).await?;
        if let Err(e) = self.write_cache(&cache, &text).await {
            tracing::warn!(error = %e, "failed to cache version manifest");
        }
        Ok(manifest)
    }

    /// The latest release id per the (cached) version manifest.
    pub async fn latest_release(&self) -> Result<String> {
        Ok(self.version_manifest(false).await?.latest.release)
    }

    /// Look up a single version entry by id.
    pub async fn version_entry(&self, id: &str) -> Result<VersionList> {
        let manifest = self.version_manifest(false).await?;
        manifest
            .versions
            .into_iter()
            .find(|entry| entry.id == id)
            .ok_or_else(|| MojangError::VersionNotFound(id.to_string()))
    }

    // -- version JSON ----------------------------------------------------------

    /// Fetch (or read from cache) a version's JSON document by version id.
    pub async fn version(&self, id: &str, force_refresh: bool) -> Result<VersionManifest> {
        let entry = self.version_entry(id).await?;
        let cache = self.cache_dir().join("versions").join(format!("{id}.json"));
        if !force_refresh {
            match Self::cached_json::<VersionManifest>(&cache, &entry.url).await {
                Some(Ok(version)) => return Ok(version),
                Some(Err(e)) => {
                    tracing::warn!(error = %e, "corrupt version cache; refetching");
                }
                None => {}
            }
        }
        let (version, text) = fetch_json::<VersionManifest>(&self.http, &entry.url).await?;
        if let Err(e) = self.write_cache(&cache, &text).await {
            tracing::warn!(error = %e, "failed to cache version JSON");
        }
        Ok(version)
    }

    // -- assets ----------------------------------------------------------------

    /// Fetch (or read from cache) an asset index document.
    pub async fn asset_index(
        &self,
        index: &AssetIndexRef,
        force_refresh: bool,
    ) -> Result<AssetIndex> {
        let cache = self
            .cache_dir()
            .join("assets")
            .join(format!("{}.json", index.id));
        if !force_refresh {
            match Self::cached_json::<AssetIndex>(&cache, &index.url).await {
                Some(Ok(parsed)) => return Ok(parsed),
                Some(Err(e)) => {
                    tracing::warn!(error = %e, "corrupt asset-index cache; refetching");
                }
                None => {}
            }
        }
        let (parsed, text) = fetch_json::<AssetIndex>(&self.http, &index.url).await?;
        if let Err(e) = self.write_cache(&cache, &text).await {
            tracing::warn!(error = %e, "failed to cache asset index");
        }
        Ok(parsed)
    }

    /// URL of an asset object with the given sha1 hash (redirected to the
    /// local `api_base` when one is set).
    pub fn asset_url(&self, hash: &str) -> Result<String> {
        match &self.api_base {
            Some(base) => Ok(format!("{base}/{}/{hash}", &hash[..2], hash = hash)),
            None => asset_object_url(hash),
        }
    }

    /// Download a single asset object into
    /// `<data_dir>/assets/objects/{2-char prefix}/{hash}` (skipped when the
    /// file already exists and verifies against its sha1).
    pub async fn download_asset(&self, index: &AssetIndex, name: &str) -> Result<PathBuf> {
        let object = index
            .objects
            .get(name)
            .ok_or_else(|| MojangError::AssetNotFound(name.to_string()))?;
        let url = self.asset_url(&object.hash)?;
        let dest = self
            .data_dir
            .join(ASSETS_DIR)
            .join("objects")
            .join(&object.hash[..2])
            .join(&object.hash);
        self.download_with_sha1(&url, &dest, Some(&object.hash))
            .await?;
        Ok(dest)
    }

    // -- libraries ---------------------------------------------------------------

    /// Local path where a library's main artifact is stored:
    /// `<data_dir>/libraries/{maven path}`.
    pub fn library_artifact_path(&self, library: &Library) -> Result<PathBuf> {
        let rel = library_artifact_rel_path(library)?;
        Ok(self.data_dir.join(LIBRARIES_DIR).join(rel))
    }

    /// Download a library's main artifact into the libraries dir (skipped when
    /// it already exists and verifies against its sha1).
    pub async fn download_library(&self, library: &Library) -> Result<PathBuf> {
        let rel = library_artifact_rel_path(library)?;
        let dest = self.data_dir.join(LIBRARIES_DIR).join(&rel);
        let maven_base = self.api_base.as_deref().unwrap_or(LIBRARY_MAVEN_BASE_URL);
        let (url, expected_sha1) = match &library.downloads {
            Some(downloads) => match &downloads.artifact {
                Some(artifact) => (artifact.url.clone(), Some(artifact.sha1.clone())),
                None => (format!("{maven_base}/{rel}"), None),
            },
            None => (format!("{maven_base}/{rel}"), None),
        };
        self.download_with_sha1(&url, &dest, expected_sha1.as_deref())
            .await?;
        Ok(dest)
    }

    // -- generic downloading ------------------------------------------------------

    /// Download `url` to `dest`, verifying sha1 when `expected_sha1` is given.
    ///
    /// - Skips (returns `false`) when `dest` already exists and, if a sha1 is
    ///   expected, verifies against it.
    /// - Downloads to a temporary sibling file first, verifies the sha1 of the
    ///   streamed bytes, then renames into place — so a partial or corrupt
    ///   file can never be mistaken for a finished download.
    ///
    /// Returns `true` when a download happened, `false` when the file was
    /// already present and verified.
    pub async fn download_with_sha1(
        &self,
        url: &str,
        dest: &Path,
        expected_sha1: Option<&str>,
    ) -> Result<bool> {
        if is_downloaded_and_verified(dest, expected_sha1)? {
            tracing::debug!(url, path = %dest.display(), "skipping, file already verified");
            return Ok(false);
        }

        tracing::debug!(url, path = %dest.display(), "GET {url}");
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| MojangError::Io {
                    path: parent.to_path_buf(),
                    source: e,
                })?;
        }
        let tmp = dest.with_extension("part");

        let response = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| MojangError::Http {
                url: url.to_string(),
                source: e,
            })?;
        let status = response.status();
        if !status.is_success() {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(MojangError::HttpStatus {
                url: url.to_string(),
                status: status.as_u16(),
            });
        }

        disk_space::ensure_file(dest, response.content_length()).map_err(|source| {
            MojangError::Io {
                path: dest.to_path_buf(),
                source,
            }
        })?;
        let mut file = tokio::fs::File::create(&tmp)
            .await
            .map_err(|e| MojangError::Io {
                path: tmp.clone(),
                source: e,
            })?;
        let mut hasher = sha1::Sha1::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.try_next().await.map_err(|e| MojangError::Http {
            url: url.to_string(),
            source: e,
        })? {
            hasher.update(&chunk);
            file.write_all(&chunk).await.map_err(|e| MojangError::Io {
                path: tmp.clone(),
                source: e,
            })?;
        }
        file.flush().await.map_err(|e| MojangError::Io {
            path: tmp.clone(),
            source: e,
        })?;
        let actual = {
            let digest = hasher.finalize();
            let mut out = String::with_capacity(40);
            for byte in digest.iter() {
                out.push_str(&format!("{byte:02x}"));
            }
            out
        };

        if let Some(expected) = expected_sha1 {
            if actual != expected.to_lowercase() {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(MojangError::Sha1Mismatch {
                    url: url.to_string(),
                    expected: expected.to_lowercase(),
                    actual,
                });
            }
        }

        tokio::fs::rename(&tmp, dest)
            .await
            .map_err(|e| MojangError::Io {
                path: dest.to_path_buf(),
                source: e,
            })?;
        Ok(true)
    }

    // -- cache plumbing -------------------------------------------------------------

    /// Read and parse a JSON cache file. `None` when the cache does not exist,
    /// `Some(Err(_))` when it exists but is corrupt.
    async fn cached_json<T: serde::de::DeserializeOwned>(
        path: &Path,
        url: &str,
    ) -> Option<Result<T>> {
        let text = tokio::fs::read_to_string(path).await.ok()?;
        Some(serde_json::from_str(&text).map_err(|e| MojangError::Json {
            url: url.to_string(),
            source: e,
        }))
    }

    /// Atomically write a JSON cache file (temp file + rename).
    async fn write_cache(&self, path: &Path, text: &str) -> Result<()> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| MojangError::Io {
                    path: parent.to_path_buf(),
                    source: e,
                })?;
        }
        let tmp = path.with_extension("tmp");
        tokio::fs::write(&tmp, text)
            .await
            .map_err(|e| MojangError::Io {
                path: tmp.clone(),
                source: e,
            })?;
        tokio::fs::rename(&tmp, path)
            .await
            .map_err(|e| MojangError::Io {
                path: path.to_path_buf(),
                source: e,
            })?;
        Ok(())
    }
}

/// GET a JSON document and parse it, returning the value plus the raw text
/// (for caching).
async fn fetch_json<T: serde::de::DeserializeOwned>(
    http: &reqwest::Client,
    url: &str,
) -> Result<(T, String)> {
    tracing::debug!(url, "GET {url}");
    let response = http.get(url).send().await.map_err(|e| MojangError::Http {
        url: url.to_string(),
        source: e,
    })?;
    let status = response.status();
    tracing::debug!(url, %status, "Mojang API response");
    let text = response.text().await.map_err(|e| MojangError::Http {
        url: url.to_string(),
        source: e,
    })?;
    if !status.is_success() {
        return Err(MojangError::HttpStatus {
            url: url.to_string(),
            status: status.as_u16(),
        });
    }
    let value: T = serde_json::from_str(&text).map_err(|e| MojangError::Json {
        url: url.to_string(),
        source: e,
    })?;
    Ok((value, text))
}

// ---------------------------------------------------------------------------
// Tests (offline; use recorded fixtures under tests/fixtures/mojang)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/mojang");

    fn fixture(name: &str) -> String {
        let path = Path::new(FIXTURES).join(name);
        std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
    }

    #[test]
    fn parses_version_manifest_fixture() {
        let manifest: Manifest = serde_json::from_str(&fixture("version_manifest.json")).unwrap();
        assert_eq!(manifest.latest.release, "26.3");
        assert_eq!(manifest.latest.snapshot, "26.4-snapshot-8");
        assert_eq!(manifest.versions.len(), 6);

        let first = &manifest.versions[0];
        assert_eq!(first.id, "26.4-snapshot-8");
        assert_eq!(first.kind, "snapshot");
        assert!(first
            .url
            .starts_with("https://piston-meta.mojang.com/v1/packages/"));
        assert_eq!(first.release_time, "2026-11-10T14:20:05+00:00");
        assert_eq!(first.time, "2026-11-10T14:28:50+00:00");
        assert_eq!(first.sha1, "46f6dc6a5cefe084af0ce2ecf7f433c1222d4dd1");
        assert_eq!(first.compliance_level, Some(1));
    }

    #[test]
    fn parses_version_json_fixture() {
        let version: VersionManifest = serde_json::from_str(&fixture("1.21.11.json")).unwrap();
        assert_eq!(version.id, "1.21.11");
        assert_eq!(version.kind, "release");
        assert_eq!(version.main_class, "net.minecraft.client.main.Main");
        assert_eq!(version.assets, "29");
        assert_eq!(
            version.java_version,
            JavaVersion {
                major: 21,
                component: Some("java-runtime-delta".to_string()),
            }
        );
        assert_eq!(
            format!("{}", version.java_version),
            "Java 21 (java-runtime-delta)"
        );

        assert_eq!(version.asset_index.id, "29");
        assert!(version.asset_index.url.ends_with("/29.json"));
        assert_eq!(version.asset_index.total_size, Some(455_207_434));

        let client = version.downloads.client.as_ref().unwrap();
        assert!(client.url.ends_with("/client.jar"));
        assert_eq!(client.size, Some(31_152_600));
        assert_eq!(client.sha1, "ba2df812c2d12e0219c489c4cd9a5e1f0760f5bd");
        let server = version.downloads.server.as_ref().unwrap();
        assert!(server.url.ends_with("/server.jar"));
        assert_eq!(server.size, Some(56_327_581));

        // 1.13+ arguments are kept raw for later substitution.
        let game = version.arguments["game"]
            .as_array()
            .expect("game args array");
        assert!(game
            .iter()
            .any(|a| a == "1.21.11" || a == "${version_name}"));
        assert!(version.arguments["jvm"].as_array().is_some());
        assert!(version.arguments_mac.is_none());
        assert!(version.minecraft_arguments.is_none());

        // Libraries: maven path from downloads.artifact.path, plus rules kept raw.
        assert_eq!(version.libraries.len(), 4);
        let lz4 = &version.libraries[0];
        assert_eq!(lz4.name, "at.yawk.lz4:lz4-java:1.8.1");
        assert_eq!(
            library_artifact_rel_path(lz4).unwrap(),
            "at/yawk/lz4/lz4-java/1.8.1/lz4-java-1.8.1.jar"
        );
        let objc = &version.libraries[1];
        assert!(objc.rules.as_ref().unwrap().is_array());
    }

    #[test]
    fn parses_asset_index_fixture() {
        let index: AssetIndex = serde_json::from_str(&fixture("asset_index_29.json")).unwrap();
        assert_eq!(index.objects.len(), 5);
        assert!(!index.map_to_resources);
        assert!(index.virtual_.is_none());

        let icon = index.objects.get("icons/icon_128x128.png").unwrap();
        assert_eq!(icon.hash, "b62ca8ec10d07e6bf5ac8dae0c8c1d2e6a1e3356");
        assert_eq!(icon.size, 9101);
        assert_eq!(
            asset_object_url(&icon.hash).unwrap(),
            "https://resources.download.minecraft.net/b6/b62ca8ec10d07e6bf5ac8dae0c8c1d2e6a1e3356"
        );
    }

    #[test]
    fn manifest_round_trips() {
        let manifest: Manifest = serde_json::from_str(&fixture("version_manifest.json")).unwrap();
        let text = serde_json::to_string(&manifest).unwrap();
        let again: Manifest = serde_json::from_str(&text).unwrap();
        assert_eq!(manifest, again);
    }

    #[test]
    fn version_manifest_accepts_numeric_assets_and_minimal_fields() {
        let text = r#"{
            "id": "1.8.9",
            "type": "old_release",
            "releaseTime": "t",
            "time": "t",
            "assets": 13,
            "assetIndex": {"id": "13", "sha1": "s", "size": 1, "url": "u"},
            "mainClass": "net.minecraft.client.main.Main",
            "javaVersion": {"majorVersion": 8},
            "downloads": {}
        }"#;
        let version: VersionManifest = serde_json::from_str(text).unwrap();
        assert_eq!(version.assets, "13");
        assert_eq!(
            version.java_version,
            JavaVersion {
                major: 8,
                component: None,
            }
        );
        assert!(version.downloads.client.is_none());
        assert!(version.downloads.server.is_none());
        assert!(version.arguments.is_null());
    }

    #[test]
    fn parses_legacy_version_json_without_java_version() {
        // Real Mojang JSON for 1.6.4 (also 1.6.1-1.6.3 and 13w3x snapshots):
        // no `javaVersion` field at all. Must default to Java 8.
        let version: VersionManifest = serde_json::from_str(&fixture("1.6.4.json")).unwrap();
        assert_eq!(version.id, "1.6.4");
        assert_eq!(version.java_version.major, 8);
        assert!(version.java_version.component.is_none());
        assert!(version.minecraft_arguments.is_some());
        assert!(version.downloads.client.is_some());
    }

    #[test]
    fn java_version_accepts_legacy_number() {
        #[derive(Deserialize)]
        struct Wrapper {
            #[serde(deserialize_with = "de_java_version")]
            v: JavaVersion,
        }
        // Legacy plain-number form.
        let wrapper: Wrapper = serde_json::from_value(serde_json::json!({"v": 8})).unwrap();
        assert_eq!(
            wrapper.v,
            JavaVersion {
                major: 8,
                component: None,
            }
        );
        assert_eq!(format!("{}", wrapper.v), "Java 8");

        // Modern object form without component.
        let wrapper: Wrapper =
            serde_json::from_value(serde_json::json!({"v": {"majorVersion": 17}})).unwrap();
        assert_eq!(
            wrapper.v,
            JavaVersion {
                major: 17,
                component: None,
            }
        );
    }

    #[test]
    fn maven_path_from_name_formats() {
        assert_eq!(
            maven_path_from_name("com.mojang:authlib:6.0.44").unwrap(),
            "com/mojang/authlib/6.0.44/authlib-6.0.44.jar"
        );
        assert_eq!(
            maven_path_from_name("org.lwjgl:lwjgl:3.3.3:natives-linux").unwrap(),
            "org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3-natives-linux.jar"
        );
        assert!(maven_path_from_name("nope").is_err());
        assert!(maven_path_from_name("a:b").is_err());
        assert!(maven_path_from_name("a:b:").is_err());
    }

    #[test]
    fn library_path_prefers_downloads_artifact_path() {
        let with_path: Library = serde_json::from_value(serde_json::json!({
            "name": "com.example:thing:1.0",
            "downloads": {"artifact": {"path": "com/example/thing/1.0/thing-1.0.jar",
                                       "url": "u", "sha1": "s"}}
        }))
        .unwrap();
        assert_eq!(
            library_artifact_rel_path(&with_path).unwrap(),
            "com/example/thing/1.0/thing-1.0.jar"
        );

        let without: Library =
            serde_json::from_value(serde_json::json!({"name": "com.example:thing:1.0"})).unwrap();
        assert_eq!(
            library_artifact_rel_path(&without).unwrap(),
            "com/example/thing/1.0/thing-1.0.jar"
        );

        let broken: Library =
            serde_json::from_value(serde_json::json!({"name": "not-maven"})).unwrap();
        assert!(matches!(
            library_artifact_rel_path(&broken),
            Err(MojangError::LibraryPath { .. })
        ));
    }

    #[test]
    fn asset_object_url_formatting() {
        assert_eq!(
            asset_object_url("abcd1234").unwrap(),
            "https://resources.download.minecraft.net/ab/abcd1234"
        );
        assert!(matches!(
            asset_object_url("a"),
            Err(MojangError::Invalid { .. })
        ));
    }

    #[test]
    fn sha1_hex_known_vector() {
        // sha1("hello mojang"), cross-checked with sha1sum
        assert_eq!(
            sha1_hex(b"hello mojang"),
            "115dcd4947f8fe46a38f1f0146becb31ba1da2c8"
        );
    }

    #[test]
    fn skip_logic_respects_existing_verified_file() {
        let dir = std::env::temp_dir().join(format!("mc-manager-sha1-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("probe.bin");
        std::fs::write(&file, b"hello mojang").unwrap();

        let sum = sha1_hex(b"hello mojang");
        assert!(is_downloaded_and_verified(&file, Some(sum.as_str())).unwrap());
        assert!(!is_downloaded_and_verified(
            &file,
            Some("0000000000000000000000000000000000000000")
        )
        .unwrap());
        assert!(!is_downloaded_and_verified(&dir.join("missing.bin"), None).unwrap());
        assert!(is_downloaded_and_verified(&file, None).unwrap());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
