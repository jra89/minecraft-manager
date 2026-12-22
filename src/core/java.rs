//! Java runtime management: every installation's Java is downloaded and
//! managed by the app, shared between installations.
//!
//! - Each Minecraft version declares the Java major it needs; the manager
//!   rounds it up to an LTS release ([`managed_major`]: 16 → 17, …) so
//!   installations share runtimes.
//! - Runtimes live under `<data_dir>/java/{major}/` (one per major, e.g.
//!   `java/21/jdk-21.0.13+9-jre/bin/java`), with a
//!   [`RUNTIME_INFO_FILE`] describing the download. Two installations on
//!   the same major use the same directory — never a duplicate copy.
//! - Missing runtimes are downloaded from Adoptium (Temurin) on demand:
//!   the `v3/assets/latest` API gives the package (JRE when available,
//!   zip on Windows / tar.gz on Linux & macOS) and its SHA-256, which is
//!   verified. Downloads are staged in `java/.staging-*` and renamed into
//!   place only when complete; concurrent requests for one major share a
//!   single download.
//! - System Java (`JAVA_HOME` / `PATH`) is only a fallback when
//!   `auto_java_download` (persisted top-level in `settings.json`) is off or
//!   the download fails.

use std::collections::HashMap;
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use futures::TryStreamExt;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::AsyncWriteExt;

use super::disk_space;
use crate::core::mojang::JavaVersion;

/// Directory (under the data dir) holding downloaded JDKs, one subdirectory
/// per major version (`java/8`, `java/17`, ...).
pub const JAVA_DIR: &str = "java";
/// Base of the Adoptium "latest binary" redirect endpoints.
pub const ADOPTIUM_LATEST_BINARY_URL: &str = "https://api.adoptium.net/v3/binary/latest";
/// Root of the Adoptium API (the manager queries `v3/assets/latest`).
pub const ADOPTIUM_API: &str = "https://api.adoptium.net";

/// Convenience result type for Java manager calls.
pub type Result<T> = std::result::Result<T, JavaError>;

/// Errors produced by the Java manager.
#[derive(Debug, Error)]
pub enum JavaError {
    #[error(
        "no Java {required} runtime found (system java: {system:?}, installed: {installed:?}, auto_download: {auto_download})"
    )]
    JavaNotFound {
        required: u32,
        system: Option<u32>,
        installed: Option<u32>,
        auto_download: bool,
    },
    #[error("could not parse java version from `java -version` output: {reason}\n---\n{output}")]
    InvalidVersion { output: String, reason: String },
    #[error("HTTP request to {url} failed: {source}")]
    Http {
        url: String,
        #[source]
        source: reqwest::Error,
    },
    #[error("Adoptium API returned HTTP {status} for {url}")]
    HttpStatus { url: String, status: u16 },
    #[error("I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to read zip archive {path}: {source}")]
    Zip {
        path: PathBuf,
        #[source]
        source: zip::result::ZipError,
    },
    #[error("archive entry '{entry}' escapes the extraction target")]
    ArchiveEscape { entry: String },
    #[error("no usable java binary found in the extracted runtime {path}")]
    NoBinary { path: PathBuf },
    #[error("SHA-256 mismatch for {url}: expected {expected}, got {actual}")]
    Checksum {
        url: String,
        expected: String,
        actual: String,
    },
    #[error("Adoptium has no Java {major} build for {os}/{arch}")]
    NoRelease {
        major: u32,
        os: String,
        arch: String,
    },
    #[error("Java {major} is being downloaded right now; try again when it finishes")]
    Busy { major: u32 },
    #[error("background task failed: {0}")]
    Spawn(#[from] tokio::task::JoinError),
}

/// A Java runtime found on the host system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemJava {
    /// Path of the `java` executable.
    pub path: PathBuf,
    /// Major version (e.g. `17`).
    pub major: u32,
}

impl SystemJava {
    /// One-line description, e.g. `Java 21 at /usr/lib/jvm/.../bin/java`.
    pub fn describe(&self) -> String {
        format!("Java {} at {}", self.major, self.path.display())
    }
}

// ---------------------------------------------------------------------------
// Version parsing (pure, unit-testable)
// ---------------------------------------------------------------------------

/// Parse the major Java version from `java -version` output.
///
/// Accepts the modern `21.0.2` / `17.0.9` form (major = first component)
/// and the legacy `1.8.0_362` form (major = second component). Only the
/// first `version "..."` occurrence is considered, so JVM build lines
/// (`OpenJDK 64-Bit Server VM (build ...)`) are ignored.
///
/// # Examples
///
/// ```
/// use mc_manager::core::java::parse_java_version;
/// assert_eq!(parse_java_version(r#"openjdk version "21.0.2" 2024-01-16"#).unwrap(), 21);
/// assert_eq!(parse_java_version(r#"openjdk version "1.8.0_362" 2022-07-19"#).unwrap(), 8);
/// ```
pub fn parse_java_version(output: &str) -> Result<u32> {
    let after = output
        .split("version")
        .nth(1)
        .map(str::trim_start)
        .ok_or_else(|| JavaError::InvalidVersion {
            output: output.to_string(),
            reason: "output does not contain 'version'".to_string(),
        })?;

    // The token right after `version`: quoted ("17.0.9") or bare (17.0.9).
    let token = if let Some(rest) = after.strip_prefix('"') {
        rest.split('"').next().unwrap_or("")
    } else {
        after.split_whitespace().next().unwrap_or("")
    };

    let mut parts = token.split('.');
    let first = parts.next().ok_or_else(|| JavaError::InvalidVersion {
        output: output.to_string(),
        reason: format!("no version string after 'version' (token: {token:?})"),
    })?;
    let major: u32 = first.parse().map_err(|_| JavaError::InvalidVersion {
        output: output.to_string(),
        reason: format!("'{first}' is not a numeric major version"),
    })?;
    if major != 1 {
        return Ok(major);
    }

    // Legacy "1.x" form: the second component is the major version.
    let legacy_major = parts
        .next()
        .and_then(|s| s.split('_').next())
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or_else(|| JavaError::InvalidVersion {
            output: output.to_string(),
            reason: "legacy '1.x' version string is missing its minor component".to_string(),
        })?;
    Ok(legacy_major)
}

/// The minimum Java major version required to run a Minecraft version whose
/// version JSON declares `java_version`.
///
/// The Mojang `component` (e.g. `"java-runtime-delta"`) only affects how
/// Mojang bundles its own runtime; for locating or installing a local JDK
/// only the numeric major matters, so the mapping is the identity on
/// `major`. A runtime with a *higher* major is acceptable (subject to the
/// game's compatibility), so callers treat the result as a lower bound.
pub fn required_major_for(java_version: &JavaVersion) -> u32 {
    java_version.major
}

// ---------------------------------------------------------------------------
// Adoptium / Temurin download
// ---------------------------------------------------------------------------

/// Java releases the manager installs. A requirement is rounded *up* to the
/// next long-term-support release so installations share runtimes: Minecraft
/// 1.17 asks for Java 16 but runs on 17, so it shares `java/17` with
/// 1.18–1.20.4 instead of getting its own end-of-life JDK.
pub const LTS_RELEASES: [u32; 5] = [8, 11, 17, 21, 25];

/// The Java major the manager installs for a game that needs at least
/// `required`: the smallest [`LTS_RELEASES`] entry >= `required`, or
/// `required` itself when it is newer than every listed LTS.
///
/// Requirements below 8 (or unknown, `0`) map to 8 — the oldest Java any
/// Minecraft version runs on. Old versions (<= 1.16) must get Java 8, not
/// a newer one: legacy LWJGL and old Forge/mod loaders break on 9+.
///
/// ```
/// use mc_manager::core::java::managed_major;
/// assert_eq!(managed_major(8), 8);
/// assert_eq!(managed_major(16), 17);
/// assert_eq!(managed_major(21), 21);
/// assert_eq!(managed_major(30), 30);
/// ```
pub fn managed_major(required: u32) -> u32 {
    LTS_RELEASES
        .iter()
        .copied()
        .find(|&lts| lts >= required)
        .unwrap_or(required)
}

/// URL of the newest GA Temurin JDK binary for `major` on the current host.
pub fn temurin_url(major: u32) -> String {
    let (os, arch) = adoptium_target();
    format!("{ADOPTIUM_LATEST_BINARY_URL}/{major}/ga/{os}/{arch}/jdk/hotspot/normal/eclipse")
}

/// Adoptium "latest assets" query URL for `major` / `image_type`
/// (`jre` or `jdk`) on the current host.
fn assets_url(api_root: &str, major: u32, image_type: &str) -> String {
    let (os, arch) = adoptium_target();
    format!(
        "{}/v3/assets/latest/{major}/hotspot?architecture={arch}&image_type={image_type}&os={os}&vendor=eclipse",
        api_root.trim_end_matches('/')
    )
}

/// One entry of the Adoptium `v3/assets/latest` response (only the fields
/// the manager uses).
#[derive(Debug, Clone, Deserialize)]
struct AdoptiumAsset {
    binary: AdoptiumBinary,
    #[serde(default)]
    release_name: String,
    #[serde(default)]
    version: Option<AdoptiumVersion>,
}

#[derive(Debug, Clone, Deserialize)]
struct AdoptiumBinary {
    #[serde(default)]
    image_type: String,
    package: Option<AdoptiumPackage>,
}

#[derive(Debug, Clone, Deserialize)]
struct AdoptiumPackage {
    link: String,
    name: String,
    #[serde(default)]
    checksum: Option<String>,
    #[serde(default)]
    size: u64,
}

#[derive(Debug, Clone, Deserialize)]
struct AdoptiumVersion {
    #[serde(default)]
    semver: String,
}

/// A downloadable Temurin package chosen for one major version.
#[derive(Debug, Clone)]
struct TemurinPackage {
    major: u32,
    image_type: String,
    release_name: String,
    semver: String,
    link: String,
    name: String,
    sha256: Option<String>,
    size: u64,
}

/// `(os, arch)` pair for the Adoptium binary API on the current host:
/// `windows/x64`, `linux/x64`, `mac/aarch64` or `mac/x64` (the API spells
/// macOS `mac`, not `macos`).
fn adoptium_target() -> (&'static str, &'static str) {
    match (env::consts::OS, env::consts::ARCH) {
        ("windows", "x86_64") => ("windows", "x64"),
        ("linux", "x86_64") => ("linux", "x64"),
        ("macos", "aarch64") => ("mac", "aarch64"),
        ("macos", "x86_64") => ("mac", "x64"),
        _ => ("linux", "x64"),
    }
}

/// The archive format of a Temurin download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArchiveKind {
    Zip,
    TarGz,
}

impl ArchiveKind {
    fn extension(self) -> &'static str {
        match self {
            ArchiveKind::Zip => "zip",
            ArchiveKind::TarGz => "tar.gz",
        }
    }
}

/// The format Adoptium ships by default for a platform: zip on Windows,
/// tar.gz elsewhere.
fn default_archive_kind(os: &str) -> ArchiveKind {
    if os == "windows" {
        ArchiveKind::Zip
    } else {
        ArchiveKind::TarGz
    }
}

/// Detect the downloaded archive's format from the final URL (after
/// redirects): the GitHub release asset name carries the extension in the
/// path, and the asset CDN puts the filename in the query string. Falls
/// back to the platform default when neither reveals it.
fn detect_archive_kind(final_url: &reqwest::Url, default_kind: ArchiveKind) -> ArchiveKind {
    if let Some(ext) = final_url.path().rsplit('.').next() {
        match ext {
            "zip" => return ArchiveKind::Zip,
            "gz" => return ArchiveKind::TarGz,
            _ => {}
        }
    }
    if let Some(query) = final_url.query() {
        if query.contains("tar.gz") {
            return ArchiveKind::TarGz;
        }
        if query.contains(".zip") {
            return ArchiveKind::Zip;
        }
    }
    default_kind
}

/// On Windows, keep a console window from flashing up when this GUI app
/// starts a console program (`java.exe`). No-op elsewhere.
pub fn hide_console_window(command: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = command;
}

fn java_exe_name() -> &'static str {
    if cfg!(windows) {
        "java.exe"
    } else {
        "java"
    }
}

// ---------------------------------------------------------------------------
// System detection
// ---------------------------------------------------------------------------

/// Find an executable on `PATH`.
fn find_on_path(name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    let file_name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    for dir in env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(&file_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Candidate `java` executables, most specific first: `$JAVA_HOME`, then
/// `PATH`.
fn java_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(jh) = env::var("JAVA_HOME") {
        if !jh.trim().is_empty() {
            let root = PathBuf::from(jh);
            if root.is_file() {
                // Unusual, but tolerate JAVA_HOME pointing at the binary.
                candidates.push(root);
            } else {
                candidates.push(root.join("bin").join(java_exe_name()));
            }
        }
    }
    if let Some(on_path) = find_on_path("java") {
        candidates.push(on_path);
    }
    candidates
}

/// Run `java -version` at `path` and parse the major version.
///
/// The JVM writes the version banner to *stderr*, so both streams are
/// combined before parsing.
fn probe_java_version(path: &Path) -> Option<u32> {
    let mut command = std::process::Command::new(path);
    command.arg("-version");
    hide_console_window(&mut command);
    let output = command.output().ok()?;
    let mut text = String::from_utf8_lossy(&output.stderr).into_owned();
    text.push('\n');
    text.push_str(&String::from_utf8_lossy(&output.stdout));
    parse_java_version(&text).ok()
}

// ---------------------------------------------------------------------------
// Runtime layout helpers
// ---------------------------------------------------------------------------

/// Locate the `bin/java(.exe)` binary inside a runtime directory.
///
/// Searches up to a few levels deep so all Temurin layouts work:
/// `bin/java` directly, `jdk-21.0.2+13/bin/java` (Windows/Linux) and
/// `jdk-21.jdk/Contents/Home/bin/java` (macOS bundle).
pub fn java_binary(runtime_dir: &Path) -> Option<PathBuf> {
    let name = java_exe_name();
    let direct = runtime_dir.join("bin").join(name);
    if direct.is_file() {
        return Some(direct);
    }
    let walker = walkdir::WalkDir::new(runtime_dir)
        .max_depth(6)
        .follow_links(true);
    for entry in walker.into_iter().filter_map(std::result::Result::ok) {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if path.file_name() == Some(OsStr::new(name))
            && path.parent().and_then(Path::file_name) == Some(OsStr::new("bin"))
        {
            return Some(path.to_path_buf());
        }
    }
    None
}

/// Extract a zip archive, refusing entries that escape `target` (zip slip).
fn extract_zip(zip_path: &Path, target: &Path) -> Result<()> {
    let file = fs::File::open(zip_path).map_err(|source| JavaError::Io {
        path: zip_path.to_path_buf(),
        source,
    })?;
    let mut archive = zip::ZipArchive::new(file).map_err(|source| JavaError::Zip {
        path: zip_path.to_path_buf(),
        source,
    })?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|source| JavaError::Zip {
            path: zip_path.to_path_buf(),
            source,
        })?;
        let Some(name) = entry.enclosed_name() else {
            return Err(JavaError::ArchiveEscape {
                entry: entry.name().to_string(),
            });
        };
        let out_path = target.join(name);
        if entry.is_dir() {
            fs::create_dir_all(&out_path).map_err(|source| JavaError::Io {
                path: out_path.clone(),
                source,
            })?;
        } else {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent).map_err(|source| JavaError::Io {
                    path: parent.to_path_buf(),
                    source,
                })?;
            }
            let mut out_file = fs::File::create(&out_path).map_err(|source| JavaError::Io {
                path: out_path.clone(),
                source,
            })?;
            std::io::copy(&mut entry, &mut out_file).map_err(|source| JavaError::Io {
                path: out_path.clone(),
                source,
            })?;
            #[cfg(unix)]
            if let Some(mode) = entry.unix_mode() {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&out_path, fs::Permissions::from_mode(mode & 0o7777));
            }
        }
    }
    Ok(())
}

/// Extract a tar.gz archive, refusing entries that escape `target`.
/// (tar 0.4 reports all failures as `std::io::Error`.)
fn extract_tar_gz(archive_path: &Path, target: &Path) -> Result<()> {
    let file = fs::File::open(archive_path).map_err(|source| JavaError::Io {
        path: archive_path.to_path_buf(),
        source,
    })?;
    let gz = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(gz);
    for entry in archive.entries().map_err(|source| JavaError::Io {
        path: archive_path.to_path_buf(),
        source,
    })? {
        let mut entry = entry.map_err(|source| JavaError::Io {
            path: archive_path.to_path_buf(),
            source,
        })?;
        let name = entry.path().map_err(|source| JavaError::Io {
            path: archive_path.to_path_buf(),
            source,
        })?;
        if name.is_absolute()
            || name
                .components()
                .any(|c| c == std::path::Component::ParentDir)
        {
            return Err(JavaError::ArchiveEscape {
                entry: name.display().to_string(),
            });
        }
        let out_path = target.join(name);
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|source| JavaError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        // `unpack` handles files, directories, symlinks and permissions.
        entry.unpack(&out_path).map_err(|source| JavaError::Io {
            path: archive_path.to_path_buf(),
            source,
        })?;
    }
    Ok(())
}

/// Extract an archive of the given kind into `target`.
fn extract_archive(archive_path: &Path, target: &Path, kind: ArchiveKind) -> Result<()> {
    match kind {
        ArchiveKind::Zip => extract_zip(archive_path, target),
        ArchiveKind::TarGz => extract_tar_gz(archive_path, target),
    }
}

// ---------------------------------------------------------------------------
// Settings (settings.json, `auto_java_download` field only)
// ---------------------------------------------------------------------------

/// Java-related settings, persisted in `<data_dir>/settings.json`.
///
/// Only the fields this module needs are modeled; a later task merges this
/// into the global settings model. `save` merges into the existing file so
/// unrelated keys survive.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct JavaSettings {
    /// Download a Temurin JDK automatically when no suitable Java is
    /// installed. Defaults to `true`.
    pub auto_java_download: bool,
}

impl Default for JavaSettings {
    fn default() -> Self {
        Self {
            auto_java_download: true,
        }
    }
}

impl JavaSettings {
    /// Location of `settings.json` inside the data directory.
    pub fn path(data_dir: &Path) -> PathBuf {
        data_dir.join("settings.json")
    }

    /// Load the Java settings from `data_dir/settings.json`.
    ///
    /// Missing file or missing field yields the defaults; a corrupt file
    /// yields the defaults with a warning (and is left untouched).
    pub fn load(data_dir: &Path) -> Self {
        let path = Self::path(data_dir);
        match fs::read_to_string(&path) {
            Ok(json) => match serde_json::from_str::<serde_json::Value>(&json) {
                Ok(serde_json::Value::Object(map)) => Self {
                    auto_java_download: map
                        .get("auto_java_download")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(true),
                },
                Ok(other) => {
                    tracing::warn!(
                        "settings.json is not a JSON object (got {other}); using defaults"
                    );
                    Self::default()
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        path = %path.display(),
                        "failed to parse settings.json; using defaults"
                    );
                    Self::default()
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    path = %path.display(),
                    "failed to read settings.json; using defaults"
                );
                Self::default()
            }
        }
    }

    /// Persist the Java settings, merged into the existing `settings.json`
    /// (other keys such as `llm_url` are preserved).
    pub fn save(&self, data_dir: &Path) -> anyhow::Result<()> {
        let path = Self::path(data_dir);
        let mut map = fs::read_to_string(&path)
            .ok()
            .and_then(|json| serde_json::from_str::<serde_json::Value>(&json).ok())
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default();
        map.insert(
            "auto_java_download".to_string(),
            serde_json::json!(self.auto_java_download),
        );
        let json = serde_json::to_string_pretty(&map)?;
        fs::write(&path, json)?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Manager
// ---------------------------------------------------------------------------

/// File written into every runtime directory the manager installs,
/// describing what was downloaded.
pub const RUNTIME_INFO_FILE: &str = "mc-manager-runtime.json";

/// Prefix of the temporary directories downloads are staged in (under
/// `<data_dir>/java/`); never treated as runtimes.
const STAGING_PREFIX: &str = ".staging-";

/// Metadata stored in `java/{major}/mc-manager-runtime.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimeInfo {
    pub major: u32,
    /// `"jre"` or `"jdk"`.
    pub image_type: String,
    /// Adoptium release name, e.g. `jdk-21.0.13+9` or `jdk8u512-b09`.
    pub release_name: String,
    /// Semantic version, e.g. `21.0.13+9`.
    pub version: String,
    /// Archive file name the runtime was extracted from.
    pub package: String,
    /// Unix seconds of the install.
    pub installed_at: u64,
}

/// A Java runtime stored and managed by the app under
/// `<data_dir>/java/{major}/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedRuntime {
    /// Major version (the directory name).
    pub major: u32,
    /// Runtime directory (`<data_dir>/java/{major}`).
    pub dir: PathBuf,
    /// The `java` executable inside it.
    pub java: PathBuf,
    /// Full version string when known (from the install metadata or the
    /// runtime's `release` file), e.g. `21.0.13+9`.
    pub version: Option<String>,
    /// `"jre"` / `"jdk"` when known.
    pub image_type: Option<String>,
}

impl ManagedRuntime {
    /// Human label, e.g. `Java 21 (21.0.13+9, JRE)`.
    pub fn label(&self) -> String {
        let mut details = Vec::new();
        if let Some(v) = &self.version {
            details.push(v.clone());
        }
        if let Some(kind) = &self.image_type {
            details.push(kind.to_uppercase());
        }
        if details.is_empty() {
            format!("Java {}", self.major)
        } else {
            format!("Java {} ({})", self.major, details.join(", "))
        }
    }

    /// Total size of the runtime directory in bytes (walks the tree, so
    /// call it off the UI thread for large runtimes).
    pub fn size_bytes(&self) -> u64 {
        walkdir::WalkDir::new(&self.dir)
            .into_iter()
            .filter_map(std::result::Result::ok)
            .filter(|e| e.file_type().is_file())
            .filter_map(|e| e.metadata().ok())
            .map(|m| m.len())
            .sum()
    }
}

/// Read the version recorded by a runtime: the manager's metadata file
/// first, then the JDK/JRE `release` file (`JAVA_VERSION="21.0.13"`).
fn read_runtime_details(dir: &Path, java: &Path) -> (Option<String>, Option<String>) {
    if let Ok(text) = fs::read_to_string(dir.join(RUNTIME_INFO_FILE)) {
        if let Ok(info) = serde_json::from_str::<RuntimeInfo>(&text) {
            let version = (!info.version.is_empty()).then_some(info.version);
            let kind = (!info.image_type.is_empty()).then_some(info.image_type);
            return (version, kind);
        }
    }
    // `release` sits next to `bin/` (two levels above the binary).
    let home = java.parent().and_then(Path::parent);
    let version = home
        .and_then(|h| fs::read_to_string(h.join("release")).ok())
        .and_then(|text| {
            text.lines().find_map(|line| {
                line.strip_prefix("JAVA_VERSION=")
                    .map(|v| v.trim().trim_matches('"').to_string())
            })
        });
    (version, None)
}

/// Progress of a runtime download, reported to the caller of
/// [`JavaManager::find_java_with_progress`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JavaDownloadProgress {
    /// The Java major being installed.
    pub major: u32,
    /// Bytes downloaded so far.
    pub downloaded: u64,
    /// Expected total bytes (0 when unknown).
    pub total: u64,
    /// `true` once the download finished and the archive is being
    /// unpacked.
    pub extracting: bool,
}

/// Callback receiving [`JavaDownloadProgress`] snapshots.
pub type JavaProgressFn = dyn Fn(JavaDownloadProgress) + Send + Sync;

/// One async lock per runtime directory, so concurrent launches needing the
/// same Java (e.g. a client and a server) download it once instead of
/// racing on the same directory.
fn runtime_lock(dir: &Path) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<StdMutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> =
        OnceLock::new();
    let mut map = LOCKS
        .get_or_init(|| StdMutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    map.entry(dir.to_path_buf())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Rename with a few retries: on Windows, antivirus scanners briefly hold
/// freshly extracted files open, which makes a directory rename fail.
fn rename_with_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut attempt = 0;
    loop {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(err) if attempt < 10 => {
                tracing::debug!(error = %err, ?from, ?to, attempt, "rename failed; retrying");
                attempt += 1;
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(err) => return Err(err),
        }
    }
}

/// Manages Java runtimes: every Java the app uses is downloaded (Temurin
/// from Adoptium) into `<data_dir>/java/{major}/` and shared by all
/// installations needing that major. System Java is only a fallback when
/// auto-download is off or the download fails.
#[derive(Debug, Clone)]
pub struct JavaManager {
    data_dir: PathBuf,
    http: reqwest::Client,
    settings: JavaSettings,
    /// Adoptium API root, e.g. `https://api.adoptium.net` (overridable in
    /// tests).
    api_base: String,
}

fn default_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(concat!("mc-manager/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        // A runtime download can take a while on slow connections.
        .timeout(Duration::from_secs(30 * 60))
        .build()
        .expect("reqwest client builder should succeed with default configuration")
}

impl JavaManager {
    /// Create a manager storing runtimes under `data_dir/java/` and reading
    /// `auto_java_download` from `data_dir/settings.json`.
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self::with_client(data_dir, default_http_client())
    }

    /// Create a manager with a custom HTTP client (mainly for testing).
    pub fn with_client(data_dir: impl Into<PathBuf>, http: reqwest::Client) -> Self {
        let data_dir = data_dir.into();
        Self {
            settings: JavaSettings::load(&data_dir),
            data_dir,
            http,
            api_base: ADOPTIUM_API.to_string(),
        }
    }

    /// Override the Adoptium API root (tests serving local responses).
    pub fn with_api_base(mut self, api_base: impl Into<String>) -> Self {
        self.api_base = api_base.into();
        self
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn settings(&self) -> &JavaSettings {
        &self.settings
    }

    /// Update `auto_java_download` and persist it to `settings.json`.
    pub fn set_auto_download(&mut self, enabled: bool) -> anyhow::Result<()> {
        self.settings.auto_java_download = enabled;
        self.settings.save(&self.data_dir)
    }

    /// Root directory for managed runtimes (`<data_dir>/java`).
    pub fn java_root(&self) -> PathBuf {
        self.data_dir.join(JAVA_DIR)
    }

    /// Directory of the managed runtime for `major` (`<data_dir>/java/{major}`).
    pub fn runtime_dir(&self, major: u32) -> PathBuf {
        self.java_root().join(major.to_string())
    }

    /// Detect the host's Java: `$JAVA_HOME/bin/java` first, then `java` on
    /// `PATH`. Returns `None` when nothing usable is found or the version
    /// cannot be determined.
    pub fn system_java(&self) -> Option<SystemJava> {
        for path in java_candidates() {
            if let Some(major) = probe_java_version(&path) {
                tracing::debug!(?path, major, "detected system java");
                return Some(SystemJava { path, major });
            }
        }
        None
    }

    /// Runtimes managed by this app: one entry per `<data_dir>/java/{major}/`
    /// directory containing a usable java binary, sorted by major.
    pub fn installed_runtimes(&self) -> Vec<(u32, PathBuf)> {
        let root = self.java_root();
        let Ok(entries) = fs::read_dir(&root) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            let Ok(major) = name.parse::<u32>() else {
                continue;
            };
            if let Some(binary) = java_binary(&entry.path()) {
                out.push((major, binary));
            }
        }
        out.sort_by_key(|(major, _)| *major);
        out
    }

    /// Managed runtimes with their version details (for the Settings page
    /// and the assistant).
    pub fn list_runtimes(&self) -> Vec<ManagedRuntime> {
        self.installed_runtimes()
            .into_iter()
            .map(|(major, java)| {
                let dir = self.runtime_dir(major);
                let (version, image_type) = read_runtime_details(&dir, &java);
                ManagedRuntime {
                    major,
                    dir,
                    java,
                    version,
                    image_type,
                }
            })
            .collect()
    }

    /// The managed runtime's java binary for exactly `major`, if installed.
    pub fn managed_java(&self, major: u32) -> Option<PathBuf> {
        java_binary(&self.runtime_dir(major))
    }

    /// Delete the managed runtime for `major`. It is downloaded again the
    /// next time an installation needs it. Fails while that runtime is
    /// being downloaded, or (on Windows) while a running game still uses
    /// it.
    pub fn remove_runtime(&self, major: u32) -> Result<()> {
        let dir = self.runtime_dir(major);
        let lock = runtime_lock(&dir);
        let Ok(_guard) = lock.try_lock() else {
            return Err(JavaError::Busy { major });
        };
        match fs::remove_dir_all(&dir) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(JavaError::Io { path: dir, source }),
        }
    }

    /// A Java that can run a game needing `required` without the managed
    /// runtime: the closest other managed runtime >= `required`, else the
    /// system Java when new enough.
    fn fallback_java(&self, required_major: u32) -> Option<PathBuf> {
        let installed = self
            .installed_runtimes()
            .into_iter()
            .filter(|(major, _)| *major >= required_major)
            .min_by_key(|(major, _)| *major)
            .map(|(_, binary)| binary);
        installed.or_else(|| {
            self.system_java()
                .filter(|s| s.major >= required_major)
                .map(|s| s.path)
        })
    }

    /// Dry check of [`Self::find_java`]: `true` when launching a game that
    /// needs `required_major` will not download anything — the managed
    /// runtime for [`managed_major`]`(required_major)` is installed, or
    /// (with auto-download off) a fallback Java is available. Never
    /// downloads.
    pub fn has_java(&self, required_major: u32) -> bool {
        self.managed_java(managed_major(required_major)).is_some()
            || (!self.settings.auto_java_download && self.fallback_java(required_major).is_some())
    }

    /// Find (and install when needed) a Java runtime for a game needing
    /// Java `required_major` or newer. See [`Self::find_java_with_progress`].
    pub async fn find_java(&self, required_major: u32) -> Result<PathBuf> {
        self.find_java_with_progress(required_major, None).await
    }

    /// Find a Java runtime for a game needing `required_major` or newer.
    ///
    /// Resolution order:
    /// 1. the managed runtime `<data_dir>/java/{managed_major(required)}/`,
    /// 2. when `auto_java_download` is on: download that runtime (Temurin)
    ///    — once, shared by every installation needing the same major;
    ///    concurrent callers wait for the same download,
    /// 3. fallback (auto-download off, or the download failed): the closest
    ///    other managed runtime >= `required`, then the system Java.
    ///
    /// Returns the path of a `java` executable.
    pub async fn find_java_with_progress(
        &self,
        required_major: u32,
        progress: Option<&JavaProgressFn>,
    ) -> Result<PathBuf> {
        let target = managed_major(required_major);
        if let Some(binary) = self.managed_java(target) {
            tracing::debug!(?binary, required_major, "using managed runtime");
            return Ok(binary);
        }

        let download_error = if self.settings.auto_java_download {
            match self.ensure_runtime(target, progress).await {
                Ok(binary) => return Ok(binary),
                Err(err) => {
                    tracing::warn!(error = %err, target, "Java download failed");
                    Some(err)
                }
            }
        } else {
            None
        };

        if let Some(binary) = self.fallback_java(required_major) {
            tracing::warn!(
                ?binary,
                required_major,
                "managed Java {target} unavailable; using fallback"
            );
            return Ok(binary);
        }

        if let Some(err) = download_error {
            return Err(err);
        }
        Err(JavaError::JavaNotFound {
            required: required_major,
            system: self.system_java().map(|s| s.major),
            installed: self
                .installed_runtimes()
                .iter()
                .map(|(major, _)| *major)
                .max(),
            auto_download: self.settings.auto_java_download,
        })
    }

    /// Make sure the managed runtime for exactly `major` is installed,
    /// downloading it when missing. Concurrent calls for the same major
    /// share one download.
    pub async fn ensure_runtime(
        &self,
        major: u32,
        progress: Option<&JavaProgressFn>,
    ) -> Result<PathBuf> {
        let lock = runtime_lock(&self.runtime_dir(major));
        let _guard = lock.lock().await;
        // Another caller may have finished the download while we waited.
        if let Some(binary) = self.managed_java(major) {
            return Ok(binary);
        }
        self.download_runtime(major, progress).await
    }

    /// Download the newest GA Temurin for `major` (JRE when Adoptium has
    /// one, else the JDK), verify its SHA-256 and install it atomically into
    /// `<data_dir>/java/{major}/`, returning its java binary.
    ///
    /// Callers must hold the runtime lock ([`Self::ensure_runtime`]).
    async fn download_runtime(
        &self,
        major: u32,
        progress: Option<&JavaProgressFn>,
    ) -> Result<PathBuf> {
        let package = self.resolve_package(major).await?;
        let root = self.java_root();
        tokio::fs::create_dir_all(&root)
            .await
            .map_err(|source| JavaError::Io {
                path: root.clone(),
                source,
            })?;
        // Leftovers of an interrupted earlier attempt for this major.
        if let Ok(entries) = fs::read_dir(&root) {
            let prefix = format!("{STAGING_PREFIX}{major}-");
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().starts_with(&prefix) {
                    let _ = fs::remove_dir_all(entry.path());
                }
            }
        }
        let staging = root.join(format!(
            "{STAGING_PREFIX}{major}-{}-{}",
            std::process::id(),
            unix_now()
        ));
        let result = self
            .download_into_staging(&package, &staging, progress)
            .await;
        let _ = fs::remove_dir_all(&staging);
        result
    }

    async fn download_into_staging(
        &self,
        package: &TemurinPackage,
        staging: &Path,
        progress: Option<&JavaProgressFn>,
    ) -> Result<PathBuf> {
        let major = package.major;
        tokio::fs::create_dir_all(staging)
            .await
            .map_err(|source| JavaError::Io {
                path: staging.to_path_buf(),
                source,
            })?;

        tracing::info!(url = %package.link, "downloading Temurin {} {major}", package.image_type);
        let response = self
            .http
            .get(&package.link)
            .send()
            .await
            .map_err(|source| JavaError::Http {
                url: package.link.clone(),
                source,
            })?;
        let status = response.status();
        if !status.is_success() {
            return Err(JavaError::HttpStatus {
                url: package.link.clone(),
                status: status.as_u16(),
            });
        }
        let kind = if package.name.ends_with(".zip") {
            ArchiveKind::Zip
        } else if package.name.ends_with(".tar.gz") || package.name.ends_with(".tgz") {
            ArchiveKind::TarGz
        } else {
            detect_archive_kind(response.url(), default_archive_kind(adoptium_target().0))
        };
        let total = if package.size > 0 {
            package.size
        } else {
            response.content_length().unwrap_or(0)
        };

        // The archive, and about three times its size unpacked.
        disk_space::ensure_file(staging, Some(total.saturating_mul(4))).map_err(|source| {
            JavaError::Io {
                path: staging.to_path_buf(),
                source,
            }
        })?;

        let archive_path = staging.join(format!("runtime.{}", kind.extension()));
        let digest = self
            .download_stream(
                response,
                &archive_path,
                &package.link,
                major,
                total,
                progress,
            )
            .await?;
        if let Some(expected) = &package.sha256 {
            if !expected.eq_ignore_ascii_case(&digest) {
                return Err(JavaError::Checksum {
                    url: package.link.clone(),
                    expected: expected.clone(),
                    actual: digest,
                });
            }
        }

        if let Some(cb) = progress {
            cb(JavaDownloadProgress {
                major,
                downloaded: total,
                total,
                extracting: true,
            });
        }
        let extract_dir = staging.join("runtime");
        let archive_for_task = archive_path.clone();
        let extract_for_task = extract_dir.clone();
        tokio::task::spawn_blocking(move || {
            extract_archive(&archive_for_task, &extract_for_task, kind)
        })
        .await
        .map_err(JavaError::Spawn)??;
        // The archive is useless once extracted.
        let _ = fs::remove_file(&archive_path);
        if java_binary(&extract_dir).is_none() {
            return Err(JavaError::NoBinary { path: extract_dir });
        }

        let info = RuntimeInfo {
            major,
            image_type: package.image_type.clone(),
            release_name: package.release_name.clone(),
            version: package.semver.clone(),
            package: package.name.clone(),
            installed_at: unix_now(),
        };
        if let Ok(json) = serde_json::to_string_pretty(&info) {
            let _ = fs::write(extract_dir.join(RUNTIME_INFO_FILE), json);
        }

        // Move the finished runtime into place in one step, replacing any
        // unusable leftover directory.
        let target = self.runtime_dir(major);
        let target_for_task = target.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            if target_for_task.exists() {
                tracing::warn!(?target_for_task, "replacing unusable runtime directory");
                fs::remove_dir_all(&target_for_task).map_err(|source| JavaError::Io {
                    path: target_for_task.clone(),
                    source,
                })?;
            }
            rename_with_retry(&extract_dir, &target_for_task).map_err(|source| JavaError::Io {
                path: target_for_task.clone(),
                source,
            })
        })
        .await
        .map_err(JavaError::Spawn)??;

        let binary = java_binary(&target).ok_or(JavaError::NoBinary {
            path: target.clone(),
        })?;
        tracing::info!(?binary, major, version = %package.semver, "installed Temurin runtime");
        Ok(binary)
    }

    /// Ask Adoptium for the newest GA package of `major` for this host:
    /// the JRE (a fraction of the JDK's size) when one exists, else the JDK
    /// (e.g. Java 16 only ships JDKs).
    async fn resolve_package(&self, major: u32) -> Result<TemurinPackage> {
        for image_type in ["jre", "jdk"] {
            let url = assets_url(&self.api_base, major, image_type);
            let response = self
                .http
                .get(&url)
                .send()
                .await
                .map_err(|source| JavaError::Http {
                    url: url.clone(),
                    source,
                })?;
            let status = response.status();
            if status == reqwest::StatusCode::NOT_FOUND {
                continue;
            }
            if !status.is_success() {
                return Err(JavaError::HttpStatus {
                    url,
                    status: status.as_u16(),
                });
            }
            let assets: Vec<AdoptiumAsset> =
                response.json().await.map_err(|source| JavaError::Http {
                    url: url.clone(),
                    source,
                })?;
            let found = assets.into_iter().find_map(|asset| {
                let package = asset.binary.package?;
                Some(TemurinPackage {
                    major,
                    image_type: if asset.binary.image_type.is_empty() {
                        image_type.to_string()
                    } else {
                        asset.binary.image_type
                    },
                    release_name: asset.release_name,
                    semver: asset.version.map(|v| v.semver).unwrap_or_default(),
                    link: package.link,
                    name: package.name,
                    sha256: package.checksum.filter(|c| !c.trim().is_empty()),
                    size: package.size,
                })
            });
            if let Some(package) = found {
                return Ok(package);
            }
        }
        let (os, arch) = adoptium_target();
        Err(JavaError::NoRelease {
            major,
            os: os.to_string(),
            arch: arch.to_string(),
        })
    }

    /// Stream a response body to `dest`, reporting progress and returning
    /// the hex SHA-256 of the bytes written.
    async fn download_stream(
        &self,
        response: reqwest::Response,
        dest: &Path,
        url: &str,
        major: u32,
        total: u64,
        progress: Option<&JavaProgressFn>,
    ) -> Result<String> {
        use sha2::Digest;
        let mut file = tokio::fs::File::create(dest)
            .await
            .map_err(|source| JavaError::Io {
                path: dest.to_path_buf(),
                source,
            })?;
        let mut hasher = sha2::Sha256::new();
        let mut stream = response.bytes_stream();
        let mut downloaded: u64 = 0;
        let mut last_report: u64 = 0;
        while let Some(chunk) = stream.try_next().await.map_err(|source| JavaError::Http {
            url: url.to_string(),
            source,
        })? {
            downloaded += chunk.len() as u64;
            hasher.update(&chunk);
            file.write_all(&chunk)
                .await
                .map_err(|source| JavaError::Io {
                    path: dest.to_path_buf(),
                    source,
                })?;
            // Throttle to roughly every 256 KiB.
            if let Some(cb) = progress {
                if downloaded - last_report >= 256 * 1024 || downloaded == total {
                    last_report = downloaded;
                    cb(JavaDownloadProgress {
                        major,
                        downloaded,
                        total,
                        extracting: false,
                    });
                }
            }
        }
        file.flush().await.map_err(|source| JavaError::Io {
            path: dest.to_path_buf(),
            source,
        })?;
        tracing::info!(%url, bytes = downloaded, "download complete");
        let digest = hasher.finalize();
        Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mc-manager-java-test-{}-{}",
            name,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn cleanup(dir: &Path) {
        let _ = fs::remove_dir_all(dir);
    }

    // -- parse_java_version --------------------------------------------------

    #[test]
    fn parses_java_21() {
        assert_eq!(
            parse_java_version(r#"openjdk version "21.0.2" 2024-01-16"#).unwrap(),
            21
        );
    }

    #[test]
    fn parses_java_17() {
        assert_eq!(
            parse_java_version(r#"openjdk version "17.0.9" 2023-10-17"#).unwrap(),
            17
        );
    }

    #[test]
    fn parses_java_8_legacy() {
        assert_eq!(
            parse_java_version(r#"openjdk version "1.8.0_362" 2022-07-19"#).unwrap(),
            8
        );
    }

    #[test]
    fn parses_java_8_classic_jre() {
        assert_eq!(
            parse_java_version(
                r#"java version "1.8.0_202"
Java(TM) SE Runtime Environment (build 1.8.0_202-b08)
Java HotSpot(TM) 64-Bit Server VM (build 25.202-b08, mixed mode)"#
            )
            .unwrap(),
            8
        );
    }

    #[test]
    fn parses_multiline_temurin_banner() {
        let output = r#"openjdk version "21.0.2" 2024-01-16
OpenJDK Runtime Environment Temurin-21.0.2+13 (build 21.0.2+13-LTS)
OpenJDK 64-Bit Server VM Temurin-21.0.2+13 (build 21.0.2+13-LTS, mixed mode, sharing)"#;
        assert_eq!(parse_java_version(output).unwrap(), 21);
    }

    #[test]
    fn parses_unquoted_version() {
        assert_eq!(
            parse_java_version("openjdk version 17.0.2 2023-01-17").unwrap(),
            17
        );
    }

    #[test]
    fn parses_lts_suffix() {
        assert_eq!(
            parse_java_version(r#"openjdk version "25.0.1" 2025-10-21 LTS"#).unwrap(),
            25
        );
    }

    #[test]
    fn rejects_output_without_version() {
        let err = parse_java_version("OpenJDK 64-Bit Server VM (build 21.0.2+13)").unwrap_err();
        assert!(matches!(err, JavaError::InvalidVersion { .. }));
    }

    #[test]
    fn rejects_legacy_without_minor() {
        let err = parse_java_version(r#"openjdk version "1.x" 2020"#).unwrap_err();
        assert!(matches!(err, JavaError::InvalidVersion { .. }));
    }

    // -- required_major_for --------------------------------------------------

    #[test]
    fn maps_mojang_java_version_to_required_major() {
        assert_eq!(
            required_major_for(&JavaVersion {
                major: 8,
                component: None,
            }),
            8
        );
        assert_eq!(
            required_major_for(&JavaVersion {
                major: 17,
                component: Some("java-runtime-delta".to_string()),
            }),
            17
        );
        assert_eq!(
            required_major_for(&JavaVersion {
                major: 21,
                component: None,
            }),
            21
        );
    }

    // -- temurin URL / target ------------------------------------------------

    #[test]
    fn temurin_url_has_expected_shape() {
        let (os, arch) = adoptium_target();
        let supported = [
            ("windows", "x64"),
            ("linux", "x64"),
            ("mac", "aarch64"),
            ("mac", "x64"),
        ];
        assert!(
            supported.contains(&(os, arch)),
            "unsupported target {os}/{arch}"
        );
        let url = temurin_url(17);
        assert!(url.starts_with("https://api.adoptium.net/v3/binary/latest/17/ga/"));
        assert!(url.ends_with("/jdk/hotspot/normal/eclipse"), "{url}");
    }

    // -- java_binary ---------------------------------------------------------

    #[test]
    fn java_binary_finds_layouts() {
        let dir = temp_dir("bin-layouts");
        // Flat layout: <dir>/bin/java
        let flat_bin = dir.join("flat/bin");
        fs::create_dir_all(&flat_bin).unwrap();
        fs::write(flat_bin.join(java_exe_name()), b"").unwrap();
        assert_eq!(
            java_binary(&dir.join("flat")).unwrap(),
            dir.join("flat/bin").join(java_exe_name())
        );

        // Windows/Linux Temurin: <dir>/jdk-17.0.9+9/bin/java
        let win_bin = dir.join("temurin/jdk-17.0.9+9/bin");
        fs::create_dir_all(&win_bin).unwrap();
        fs::write(win_bin.join(java_exe_name()), b"").unwrap();
        let found = java_binary(&dir.join("temurin")).unwrap();
        assert!(
            found.ends_with(format!("jdk-17.0.9+9/bin/{}", java_exe_name())),
            "{found:?}"
        );

        // macOS bundle: <dir>/jdk-21.jdk/Contents/Home/bin/java
        let mac_bin = dir.join("mac/jdk-21.0.2+13.jdk/Contents/Home/bin");
        fs::create_dir_all(&mac_bin).unwrap();
        fs::write(mac_bin.join(java_exe_name()), b"").unwrap();
        let found = java_binary(&dir.join("mac")).unwrap();
        assert!(
            found.ends_with(format!("Contents/Home/bin/{}", java_exe_name())),
            "{found:?}"
        );

        // Empty dir -> None
        fs::create_dir_all(dir.join("empty/nested")).unwrap();
        assert!(java_binary(&dir.join("empty")).is_none());
        cleanup(&dir);
    }

    // -- JavaSettings --------------------------------------------------------

    #[test]
    fn settings_default_when_missing() {
        let dir = temp_dir("settings-missing");
        let settings = JavaSettings::load(&dir);
        assert!(settings.auto_java_download);
        cleanup(&dir);
    }

    #[test]
    fn settings_round_trip_preserves_unknown_fields() {
        let dir = temp_dir("settings-merge");
        fs::write(
            dir.join("settings.json"),
            r#"{"llm_url": "http://127.0.0.1:11434", "llm_api_key": "secret"}"#,
        )
        .unwrap();

        let mut settings = JavaSettings::load(&dir);
        assert!(settings.auto_java_download, "defaults to true");
        settings.auto_java_download = false;
        settings.save(&dir).unwrap();

        let json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(dir.join("settings.json")).unwrap()).unwrap();
        assert_eq!(
            json["llm_url"], "http://127.0.0.1:11434",
            "other fields must survive"
        );
        assert_eq!(json["llm_api_key"], "secret");
        assert_eq!(json["auto_java_download"], false);

        let reloaded = JavaSettings::load(&dir);
        assert!(!reloaded.auto_java_download);
        cleanup(&dir);
    }

    // -- managed major mapping -------------------------------------------------

    #[test]
    fn managed_major_rounds_up_to_lts() {
        assert_eq!(managed_major(0), 8, "unknown requirement -> Java 8");
        assert_eq!(managed_major(8), 8);
        assert_eq!(managed_major(11), 11);
        assert_eq!(managed_major(16), 17, "1.17 shares Java 17");
        assert_eq!(managed_major(17), 17);
        assert_eq!(managed_major(21), 21);
        assert_eq!(managed_major(22), 25);
        assert_eq!(managed_major(25), 25);
        assert_eq!(managed_major(26), 26, "newer than every LTS: exact");
    }

    fn fake_runtime(dir: &Path, major: u32) -> PathBuf {
        let bin = dir.join(JAVA_DIR).join(major.to_string()).join("bin");
        fs::create_dir_all(&bin).unwrap();
        let java = bin.join(java_exe_name());
        fs::write(&java, b"").unwrap();
        java
    }

    // -- has_java dry check ----------------------------------------------------

    #[test]
    fn has_java_requires_the_managed_runtime_when_auto_download_is_on() {
        let dir = temp_dir("has-java");
        let mut manager = JavaManager::new(&dir);
        manager.settings.auto_java_download = true;

        assert!(!manager.has_java(99), "no machine has Java 99");
        fake_runtime(&dir, 21);
        assert!(manager.has_java(21), "exact managed runtime");
        assert!(manager.has_java(18), "18 maps to the managed 21");
        assert!(
            !manager.has_java(17),
            "17 gets its own runtime; 21 is not used for it"
        );
        assert!(!manager.has_java(8), "old versions get Java 8, not 21");
        assert!(!manager.has_java(25));

        // Auto-download off: any runtime new enough counts as a fallback.
        manager.settings.auto_java_download = false;
        assert!(manager.has_java(17));
        assert!(manager.has_java(8));
        cleanup(&dir);
    }

    // -- find_java with installed runtimes ------------------------------------

    #[tokio::test]
    async fn find_java_uses_the_shared_runtime_for_the_managed_major() {
        let dir = temp_dir("find-installed");
        let mut manager = JavaManager::new(&dir);
        manager.settings.auto_java_download = false;
        let j17 = fake_runtime(&dir, 17);
        let j21 = fake_runtime(&dir, 21);

        assert_eq!(manager.find_java(17).await.unwrap(), j17);
        assert_eq!(manager.find_java(16).await.unwrap(), j17, "16 -> 17");
        assert_eq!(manager.find_java(21).await.unwrap(), j21);
        // Auto-download off and no Java 8: closest runtime >= 8 as fallback.
        assert_eq!(manager.find_java(8).await.unwrap(), j17);

        let err = manager.find_java(999).await.unwrap_err();
        assert!(
            matches!(err, JavaError::JavaNotFound { required: 999, .. }),
            "{err:?}"
        );
        cleanup(&dir);
    }

    #[test]
    fn list_and_remove_runtimes() {
        let dir = temp_dir("list-remove");
        let manager = JavaManager::new(&dir);
        fake_runtime(&dir, 8);
        let j21 = fake_runtime(&dir, 21);
        fs::write(
            dir.join(JAVA_DIR).join("21").join(RUNTIME_INFO_FILE),
            r#"{"major":21,"image_type":"jre","version":"21.0.13+9"}"#,
        )
        .unwrap();
        fs::write(
            dir.join(JAVA_DIR).join("8").join("release"),
            "JAVA_VERSION=\"1.8.0_512\"\n",
        )
        .unwrap();
        // Staging leftovers are never runtimes.
        fs::create_dir_all(dir.join(JAVA_DIR).join(".staging-17-1-2/runtime/bin")).unwrap();

        let list = manager.list_runtimes();
        assert_eq!(list.len(), 2, "{list:?}");
        assert_eq!(list[0].major, 8);
        assert_eq!(list[0].version.as_deref(), Some("1.8.0_512"));
        assert_eq!(list[1].java, j21);
        assert_eq!(list[1].label(), "Java 21 (21.0.13+9, JRE)");

        manager.remove_runtime(8).unwrap();
        manager.remove_runtime(8).unwrap(); // already gone: fine
        let majors: Vec<u32> = manager.list_runtimes().iter().map(|r| r.major).collect();
        assert_eq!(majors, vec![21]);
        cleanup(&dir);
    }

    // -- archive kind detection ----------------------------------------------

    fn url(s: &str) -> reqwest::Url {
        s.parse().expect("valid url")
    }

    #[test]
    fn detects_archive_kind_from_urls() {
        // GitHub release asset in the path (Adoptium redirect target).
        assert_eq!(
            detect_archive_kind(
                &url("https://github.com/adoptium/temurin17-binaries/releases/download/jdk-17.0.21%2B9/OpenJDK17U-jdk_x64_linux_hotspot_17.0.21_9.tar.gz"),
                ArchiveKind::Zip,
            ),
            ArchiveKind::TarGz
        );
        assert_eq!(
            detect_archive_kind(
                &url("https://github.com/adoptium/temurin17-binaries/releases/download/jdk-17.0.21%2B9/OpenJDK17U-jdk_x64_windows_hotspot_17.0.21_9.zip"),
                ArchiveKind::TarGz,
            ),
            ArchiveKind::Zip
        );
        // GitHub asset CDN: no extension in the path, filename in the query.
        assert_eq!(
            detect_archive_kind(
                &url("https://release-assets.githubusercontent.com/asset/xyz?sp=r&response-content-disposition=attachment%3B+filename%3DOpenJDK17U-jdk_x64_linux_hotspot_17.0.21_9.tar.gz"),
                ArchiveKind::Zip,
            ),
            ArchiveKind::TarGz
        );
        assert_eq!(
            detect_archive_kind(
                &url("https://release-assets.githubusercontent.com/asset/xyz?sp=r&response-content-disposition=attachment%3B+filename%3DOpenJDK17U-jdk_x64_windows_hotspot_17.0.21_9.zip"),
                ArchiveKind::TarGz,
            ),
            ArchiveKind::Zip
        );
        // Adoptium's own URL is extension-less: fall back to the default.
        assert_eq!(
            detect_archive_kind(
                &url("https://api.adoptium.net/v3/binary/latest/17/ga/linux/x64/jdk/hotspot/normal/eclipse"),
                ArchiveKind::TarGz,
            ),
            ArchiveKind::TarGz
        );
    }

    // -- download + extract (hermetic, local HTTP server) ---------------------

    /// A fake Temurin archive (zip): one top-level dir with a java binary.
    fn build_fake_zip(java_contents: &[u8]) -> anyhow::Result<Vec<u8>> {
        let mut buffer = std::io::Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(&mut buffer);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        writer.start_file("jdk-17.0.9+9/release", options)?;
        writer.write_all(b"JAVA_VERSION=\"17.0.9\"")?;
        writer.start_file("jdk-17.0.9+9/bin/java", options)?;
        writer.write_all(java_contents)?;
        writer.finish()?;
        Ok(buffer.into_inner())
    }

    /// A fake Temurin archive (tar.gz): same layout as the zip one.
    fn build_fake_tar_gz(java_contents: &[u8]) -> anyhow::Result<Vec<u8>> {
        let release = b"JAVA_VERSION=\"17.0.9\"";
        // Build the tar in memory first, then gzip it.
        let mut tar_buf: Vec<u8> = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_buf);
            let mut header = tar::Header::new_gnu();
            header.set_size(release.len() as u64);
            header.set_mode(0o644);
            header.set_uid(0);
            header.set_gid(0);
            header.set_cksum();
            builder.append_data(&mut header, "jdk-17.0.9+9/release", &release[..])?;
            let mut header = tar::Header::new_gnu();
            header.set_size(java_contents.len() as u64);
            header.set_mode(0o755);
            header.set_uid(0);
            header.set_gid(0);
            header.set_cksum();
            builder.append_data(&mut header, "jdk-17.0.9+9/bin/java", java_contents)?;
            builder.finish()?;
        }
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&tar_buf)?;
        Ok(gz.finish()?)
    }

    /// A tiny HTTP server on 127.0.0.1. `routes` receives the server's own
    /// address (so responses can link back to it) and returns
    /// `(path prefix, body)` pairs; the longest matching prefix answers 200,
    /// anything else 404. Request paths are recorded.
    struct MockServer {
        addr: std::net::SocketAddr,
        requests: Arc<StdMutex<Vec<String>>>,
    }

    impl MockServer {
        fn count(&self, prefix: &str) -> usize {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .filter(|p| p.starts_with(prefix))
                .count()
        }
    }

    fn serve_routes(
        routes: impl FnOnce(std::net::SocketAddr) -> Vec<(String, Vec<u8>)>,
    ) -> MockServer {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        let routes = routes(addr);
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let log = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                let mut request = [0u8; 4096];
                let n = stream.read(&mut request).unwrap_or(0);
                let head = String::from_utf8_lossy(&request[..n]).into_owned();
                let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
                log.lock().unwrap().push(path.clone());
                let body = routes
                    .iter()
                    .filter(|(prefix, _)| path.starts_with(prefix.as_str()))
                    .max_by_key(|(prefix, _)| prefix.len())
                    .map(|(_, body)| body.clone());
                let (status, body) = match body {
                    Some(body) => ("200 OK", body),
                    None => ("404 Not Found", b"not found".to_vec()),
                };
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        });
        MockServer { addr, requests }
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        use sha2::Digest;
        sha2::Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// Serve a fake Temurin 17 package (`archive_name`, image `image_type`)
    /// behind a fake Adoptium API. `checksum` overrides the advertised
    /// SHA-256. Returns the manager (auto-download on) and the server.
    fn mock_adoptium(
        dir: &Path,
        archive: Vec<u8>,
        archive_name: &str,
        image_type: &str,
        checksum: Option<&str>,
    ) -> (JavaManager, MockServer) {
        let checksum = checksum.map_or_else(|| sha256_hex(&archive), str::to_string);
        let size = archive.len();
        let name = archive_name.to_string();
        let image = image_type.to_string();
        let server = serve_routes(move |addr| {
            let json = serde_json::json!([{
                "binary": {
                    "image_type": image,
                    "package": {
                        "link": format!("http://{addr}/download/{name}"),
                        "name": name,
                        "checksum": checksum,
                        "size": size,
                    }
                },
                "release_name": "jdk-17.0.9+9",
                "version": {"semver": "17.0.9+9"}
            }])
            .to_string()
            .into_bytes();
            vec![
                (
                    format!(
                        "/v3/assets/latest/17/hotspot?architecture={}&image_type={image}",
                        adoptium_target().1
                    ),
                    json,
                ),
                (format!("/download/{name}"), archive),
            ]
        });
        let mut manager = JavaManager::new(dir);
        manager.settings.auto_java_download = true;
        let manager = manager.with_api_base(format!("http://{}", server.addr));
        (manager, server)
    }

    fn expected_binary(dir: &Path) -> PathBuf {
        dir.join(JAVA_DIR)
            .join("17")
            .join("jdk-17.0.9+9")
            .join("bin")
            .join(java_exe_name())
    }

    #[tokio::test]
    async fn downloads_zip_package_verifies_checksum_and_records_metadata() {
        let dir = temp_dir("download-zip");
        let fake_java = b"#!/bin/sh\necho fake java\n";
        let (manager, server) = mock_adoptium(
            &dir,
            build_fake_zip(fake_java).unwrap(),
            "OpenJDK17U-jre_x64_windows_hotspot_17.0.9_9.zip",
            "jre",
            None,
        );

        let seen = Arc::new(StdMutex::new(Vec::<JavaDownloadProgress>::new()));
        let sink = seen.clone();
        let cb = move |p: JavaDownloadProgress| sink.lock().unwrap().push(p);
        let path = manager
            .find_java_with_progress(16, Some(&cb))
            .await
            .expect("download should succeed");
        assert_eq!(path, expected_binary(&dir));
        assert_eq!(fs::read(&path).unwrap(), fake_java);
        let seen = seen.lock().unwrap().clone();
        assert!(seen
            .iter()
            .any(|p| p.major == 17 && !p.extracting && p.downloaded > 0));
        assert!(seen.last().is_some_and(|p| p.extracting), "{seen:?}");

        let runtimes = manager.list_runtimes();
        assert_eq!(runtimes.len(), 1);
        assert_eq!(runtimes[0].label(), "Java 17 (17.0.9+9, JRE)");
        assert_no_leftovers(&dir);

        // Second request (another installation on 17): no new download.
        let again = manager.find_java(17).await.unwrap();
        assert_eq!(again, path);
        assert_eq!(server.count("/download/"), 1);
        cleanup(&dir);
    }

    #[tokio::test]
    async fn downloads_tar_gz_package() {
        let dir = temp_dir("download-targz");
        let fake_java = b"#!/bin/sh\necho fake java\n";
        let (manager, _server) = mock_adoptium(
            &dir,
            build_fake_tar_gz(fake_java).unwrap(),
            "OpenJDK17U-jre_x64_linux_hotspot_17.0.9_9.tar.gz",
            "jre",
            None,
        );
        let path = manager.ensure_runtime(17, None).await.unwrap();
        assert_eq!(path, expected_binary(&dir));
        assert_eq!(fs::read(&path).unwrap(), fake_java);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert!(mode & 0o111 != 0, "java must stay executable: {mode:o}");
        }
        assert_no_leftovers(&dir);
        cleanup(&dir);
    }

    #[tokio::test]
    async fn falls_back_to_jdk_when_no_jre_exists() {
        let dir = temp_dir("download-jdk");
        // Only a JDK is published (like Java 16): the JRE query returns [].
        let (manager, server) = mock_adoptium(
            &dir,
            build_fake_zip(b"java").unwrap(),
            "OpenJDK17U-jdk_x64_windows_hotspot_17.0.9_9.zip",
            "jdk",
            None,
        );
        let path = manager.ensure_runtime(17, None).await.unwrap();
        assert_eq!(path, expected_binary(&dir));
        assert_eq!(server.count("/v3/assets/latest/17/"), 2, "jre then jdk");
        assert_eq!(
            manager.list_runtimes()[0].image_type.as_deref(),
            Some("jdk")
        );
        cleanup(&dir);
    }

    #[tokio::test]
    async fn concurrent_requests_share_one_download() {
        let dir = temp_dir("download-concurrent");
        let (manager, server) = mock_adoptium(
            &dir,
            build_fake_zip(b"java").unwrap(),
            "OpenJDK17U-jre_x64_windows_hotspot_17.0.9_9.zip",
            "jre",
            None,
        );
        let (a, b, c) = tokio::join!(
            manager.find_java(17),
            manager.find_java(16),
            manager.find_java(17)
        );
        assert_eq!(a.unwrap(), expected_binary(&dir));
        assert_eq!(b.unwrap(), expected_binary(&dir));
        assert_eq!(c.unwrap(), expected_binary(&dir));
        assert_eq!(server.count("/download/"), 1, "one shared download");
        cleanup(&dir);
    }

    #[tokio::test]
    async fn checksum_mismatch_installs_nothing() {
        let dir = temp_dir("download-badsum");
        let (manager, _server) = mock_adoptium(
            &dir,
            build_fake_zip(b"java").unwrap(),
            "OpenJDK17U-jre_x64_windows_hotspot_17.0.9_9.zip",
            "jre",
            Some(&"0".repeat(64)),
        );
        let err = manager.ensure_runtime(17, None).await.unwrap_err();
        assert!(matches!(err, JavaError::Checksum { .. }), "{err:?}");
        assert!(manager.list_runtimes().is_empty());
        assert!(!dir.join(JAVA_DIR).join("17").exists());
        assert_no_leftovers(&dir);
        cleanup(&dir);
    }

    #[tokio::test]
    async fn replaces_a_broken_runtime_directory() {
        let dir = temp_dir("download-replace");
        // An unusable leftover (no java binary) and a stale staging dir.
        fs::create_dir_all(dir.join(JAVA_DIR).join("17").join("junk")).unwrap();
        fs::create_dir_all(dir.join(JAVA_DIR).join(".staging-17-1-1")).unwrap();
        let (manager, _server) = mock_adoptium(
            &dir,
            build_fake_zip(b"java").unwrap(),
            "OpenJDK17U-jre_x64_windows_hotspot_17.0.9_9.zip",
            "jre",
            None,
        );
        let path = manager.find_java(17).await.unwrap();
        assert_eq!(path, expected_binary(&dir));
        assert!(!dir.join(JAVA_DIR).join("17").join("junk").exists());
        assert_no_leftovers(&dir);
        cleanup(&dir);
    }

    /// After a download no archives or staging directories may remain.
    fn assert_no_leftovers(dir: &Path) {
        let leftovers: Vec<String> = fs::read_dir(dir.join(JAVA_DIR))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.parse::<u32>().is_err())
            .collect();
        assert!(leftovers.is_empty(), "leftovers: {leftovers:?}");
    }

    #[tokio::test]
    async fn download_failure_is_reported() {
        let dir = temp_dir("find-download-fail");
        // No server: connection refused.
        let mut manager = JavaManager::new(&dir);
        manager.settings.auto_java_download = true;
        let manager = manager.with_api_base("http://127.0.0.1:1");
        let err = manager.ensure_runtime(17, None).await.unwrap_err();
        assert!(matches!(err, JavaError::Http { .. }), "{err:?}");
        assert!(manager.list_runtimes().is_empty());
        cleanup(&dir);
    }

    #[tokio::test]
    async fn missing_release_is_reported() {
        let dir = temp_dir("download-norelease");
        let server = serve_routes(|_| vec![("/v3/assets/".to_string(), b"[]".to_vec())]);
        let mut manager = JavaManager::new(&dir);
        manager.settings.auto_java_download = true;
        let manager = manager.with_api_base(format!("http://{}", server.addr));
        let err = manager.ensure_runtime(17, None).await.unwrap_err();
        assert!(
            matches!(err, JavaError::NoRelease { major: 17, .. }),
            "{err:?}"
        );
        cleanup(&dir);
    }
}
