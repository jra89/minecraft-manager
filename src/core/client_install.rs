//! Client game file installer.
//!
//! Given a Minecraft version id, ensures every *client* file exists in the
//! shared data store. The install is idempotent: each file is verified
//! against its sha1 when present and only downloaded when missing or corrupt.
//!
//! What gets installed (all under the MCManager data dir):
//!
//! 1. **Client jar** (`downloads.client`) at the maven-style path
//!    `libraries/net/minecraft/minecraft/{version}/minecraft-{version}-client.jar`
//! 2. **Libraries** — every library from the version JSON whose `rules`
//!    apply to the current OS/features, at its maven path under
//!    `libraries/` (using `downloads.artifact` when present, otherwise the
//!    path derived from the maven coordinates).
//! 3. **Natives** — for each applicable library that ships platform
//!    natives, the native archive is downloaded to its maven path under
//!    `libraries/`, then its native files are extracted into
//!    `natives/{artifact-sha1}/` (files are flattened to the top level,
//!    since the JVM resolves `java.library.path` entries
//!    non-recursively). Two declaration formats are supported:
//!    - *legacy* (pre-compliance-1): a per-library `natives` map naming a
//!      classifier (old) or a file name template (1.13+); zip entries are
//!      filtered by the declared file name (`${arch}` substituted) and
//!      `extract.exclude` patterns;
//!    - *compliance level 1* (1.20.4+): the native archive is its own
//!      library entry with a `:natives-{os}` maven classifier, gated by OS
//!      rules; every non-excluded file is extracted.
//! 4. **Assets** — every object of the version's asset index at
//!    `assets/objects/{first-2-hash-chars}/{hash}`.
//!
//! The pure, version-independent pieces — rule evaluation, native
//! classifier resolution, exclusion matching, path derivation — are unit
//! tested offline against the fixtures in `tests/fixtures/mojang/`.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde::Deserialize;
use thiserror::Error;

use super::disk_space;
use super::java;
use super::mojang::{self, AssetIndex, Library, LibraryArtifact, MojangClient, VersionManifest};

/// Directory (under the data dir) holding extracted native libraries, one
/// subdirectory per native artifact (`{artifact-sha1}/`).
pub const NATIVES_DIR: &str = "natives";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors produced by the client installer.
#[derive(Debug, Error)]
pub enum ClientInstallError {
    /// The user cancelled the installation; files downloaded so far are
    /// still valid and a re-run resumes where this one stopped.
    #[error("client installation cancelled")]
    Cancelled,
    #[error(transparent)]
    Mojang(#[from] mojang::MojangError),
    #[error("version '{0}' has no client jar artifact")]
    MissingClientArtifact(String),
    #[error("asset '{name}' has an invalid object hash: {reason}")]
    InvalidAsset { name: String, reason: String },
    #[error("failed to read zip archive {path}: {source}")]
    Zip {
        path: PathBuf,
        #[source]
        source: zip::result::ZipError,
    },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("background task failed: {0}")]
    Spawn(#[from] tokio::task::JoinError),
}

/// Convenience result type for client install calls.
pub type Result<T> = std::result::Result<T, ClientInstallError>;

// ---------------------------------------------------------------------------
// Progress and cancellation
// ---------------------------------------------------------------------------

/// Progress snapshot handed to the progress callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallProgress {
    /// Files fully processed so far.
    pub files_done: u64,
    /// Total number of files in the install plan.
    pub files_total: u64,
    /// The file currently being processed; `None` in the final progress
    /// snapshot emitted once everything is done.
    pub current_name: Option<String>,
}

/// Progress reporting closure (`files_done`, `files_total`, `current_name`).
pub type ProgressCallback = Box<dyn FnMut(InstallProgress) + Send>;

/// Cancellation flag shared between the UI and the installer. The installer
/// checks it between files; setting it stops the install at the next file
/// boundary.
pub type CancellationToken = Arc<AtomicBool>;

/// Create a fresh (not cancelled) token.
pub fn new_cancel_token() -> CancellationToken {
    Arc::new(AtomicBool::new(false))
}

// ---------------------------------------------------------------------------
// Rule evaluation (pure)
// ---------------------------------------------------------------------------

/// The OS/feature context a version's library rules are evaluated against.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RuleContext {
    /// Mojang OS name: `"windows"`, `"osx"` or `"linux"`.
    pub os_name: String,
    /// Architecture as used in Mojang rules: `"x86"`, `"x86_64"`, `"aarch64"`.
    pub os_arch: String,
    /// OS version string (Java `os.version` style, e.g. `"10.0.22631"`).
    /// When empty, `os.version` rule conditions are treated as satisfied
    /// (we cannot verify them rather than wrongly dropping a library).
    pub os_version: String,
    /// Enabled feature flags (e.g. `"is_demo_user"`,
    /// `"has_custom_resolution"`).
    pub features: HashSet<String>,
}

impl RuleContext {
    /// Context describing the host this process runs on.
    pub fn current() -> Self {
        let os_name = if cfg!(windows) {
            "windows"
        } else if cfg!(target_os = "macos") {
            "osx"
        } else {
            "linux"
        };
        Self {
            os_name: os_name.to_string(),
            os_arch: std::env::consts::ARCH.to_string(),
            os_version: String::new(),
            features: HashSet::new(),
        }
    }

    /// Return a copy with one extra feature flag enabled.
    pub fn with_feature(mut self, feature: impl Into<String>) -> Self {
        self.features.insert(feature.into());
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuleAction {
    Allow,
    Disallow,
}

#[derive(Debug)]
struct Rule {
    action: RuleAction,
    os_name: Option<String>,
    os_version: Option<String>,
    os_arch: Option<String>,
    features: HashMap<String, bool>,
}

#[derive(Debug, Deserialize)]
struct RawRule {
    action: Option<String>,
    #[serde(default)]
    os: Option<RawRuleOs>,
    #[serde(default)]
    features: Option<HashMap<String, bool>>,
}

#[derive(Debug, Deserialize)]
struct RawRuleOs {
    name: Option<String>,
    version: Option<String>,
    arch: Option<String>,
}

fn parse_rule(value: &serde_json::Value) -> Option<Rule> {
    let raw: RawRule = serde_json::from_value(value.clone()).ok()?;
    let action = match raw.action.as_deref()? {
        "allow" => RuleAction::Allow,
        "disallow" => RuleAction::Disallow,
        other => {
            tracing::warn!(action = %other, "ignoring rule with unknown action");
            return None;
        }
    };
    Some(Rule {
        action,
        os_name: raw.os.as_ref().and_then(|os| os.name.clone()),
        os_version: raw.os.as_ref().and_then(|os| os.version.clone()),
        os_arch: raw.os.as_ref().and_then(|os| os.arch.clone()),
        features: raw.features.unwrap_or_default(),
    })
}

/// Whether a single rule matches the context. All present conditions must
/// match; a rule with no conditions matches everything.
fn rule_matches(rule: &Rule, ctx: &RuleContext) -> bool {
    if let Some(name) = &rule.os_name {
        if name != &ctx.os_name {
            return false;
        }
    }
    if let Some(arch) = &rule.os_arch {
        if arch != &ctx.os_arch {
            return false;
        }
    }
    if let Some(pattern) = &rule.os_version {
        // An empty context version means "unknown": treat the condition as
        // satisfied instead of failing on a regex we cannot check.
        if !ctx.os_version.is_empty() {
            match regex::Regex::new(pattern) {
                Ok(re) if !re.is_match(&ctx.os_version) => return false,
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(pattern, error = %e, "ignoring invalid os.version rule regex");
                }
            }
        }
    }
    for (feature, required) in &rule.features {
        let present = ctx.features.contains(feature);
        if present != *required {
            return false;
        }
    }
    true
}

/// Evaluate Mojang `rules` for a library against a [`RuleContext`].
///
/// Semantics (matching Mojang's launcher):
/// - no rules (`None`) → allowed;
/// - an empty rules array → disallowed (nothing grants access);
/// - otherwise the *last* matching rule wins (a rule matches when all of its
///   `os`/`features` conditions are satisfied).
///
/// Malformed rules are handled leniently: a rules value that is not an array
/// is treated as absent (allowed); individual unparseable rules or rules
/// with an unknown action are skipped.
pub fn evaluate_rules(rules: Option<&serde_json::Value>, ctx: &RuleContext) -> bool {
    let Some(rules) = rules else {
        return true;
    };
    let Some(items) = rules.as_array() else {
        tracing::warn!(?rules, "library rules are not an array; treating as absent");
        return true;
    };
    if items.is_empty() {
        return false;
    }
    let mut allowed = false;
    for item in items {
        match parse_rule(item) {
            Some(rule) if rule_matches(&rule, ctx) => {
                allowed = rule.action == RuleAction::Allow;
            }
            Some(_) => {}
            None => {}
        }
    }
    allowed
}

// ---------------------------------------------------------------------------
// Native resolution (pure)
// ---------------------------------------------------------------------------

/// Which entries of a native archive are extracted.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum NativeFileFilter {
    #[default]
    /// Extract every non-excluded entry (legacy classifier archives are
    /// known to contain only the platform's own native files).
    All,
    /// Extract only entries with a native library file name
    /// (see [`is_native_file_name`]). Compliance-level-1 `:natives-*`
    /// archives also ship auxiliary files (`.sha1`, `.git`, `INDEX.LIST`,
    /// `MANIFEST.MF`, `module-info.class`, ...), so only real native
    /// libraries are kept.
    NativeExtensions,
    /// Extract only the entry with this exact (post-`${arch}` substitution)
    /// file name (legacy 1.13+ file name templates).
    Exact(String),
}

impl NativeFileFilter {
    /// Whether a flattened native file name passes the filter.
    pub fn matches(&self, file_name: &str) -> bool {
        match self {
            NativeFileFilter::All => true,
            NativeFileFilter::NativeExtensions => is_native_file_name(file_name),
            NativeFileFilter::Exact(name) => name == file_name,
        }
    }
}

/// True for file names with a native library extension (`*.dll`, `*.so`,
/// `*.dylib`, `*.jnilib`).
pub fn is_native_file_name(file_name: &str) -> bool {
    matches!(
        file_name.rsplit_once('.').map(|(_, ext)| ext),
        Some("dll" | "so" | "dylib" | "jnilib")
    )
}

/// Resolved plan for a library's platform-native files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativePlan {
    /// Native classifier (e.g. `"natives-windows"`).
    pub classifier: String,
    /// Maven-style relative path of the native archive under `libraries/`.
    pub archive_rel: String,
    /// Download URL of the native archive.
    pub url: String,
    /// sha1 of the archive (when known from the version JSON).
    pub sha1: Option<String>,
    /// Which archive entries are extracted.
    pub filter: NativeFileFilter,
    /// `extract.exclude` patterns from the version JSON.
    pub exclude: Vec<String>,
}

impl NativePlan {
    /// Name of the extraction directory under `natives/` (the artifact sha1,
    /// or a sha1 of the maven path when the sha1 is unknown).
    pub fn dir_name(&self) -> String {
        self.sha1
            .clone()
            .unwrap_or_else(|| mojang::sha1_hex(self.archive_rel.as_bytes()))
    }
}

/// True for 32-bit x86 architecture spellings.
pub fn is_32bit_arch(arch: &str) -> bool {
    arch == "x86" || arch == "i686"
}

/// Value used for `${arch}` substitution in native file name templates
/// (`"64"` / `"32"`).
pub fn arch_suffix(os_arch: &str) -> &'static str {
    if is_32bit_arch(os_arch) {
        "32"
    } else {
        "64"
    }
}

/// Substitute `${arch}` in a native file name template.
pub fn substitute_arch(template: &str, os_arch: &str) -> String {
    template.replace("${arch}", arch_suffix(os_arch))
}

/// Native classifier archive for a given OS/arch
/// (e.g. `("osx", "aarch64")` → `Some("natives-macos-arm64")`).
/// Returns `None` for unknown OS names.
pub fn native_classifier_for(os_name: &str, os_arch: &str) -> Option<&'static str> {
    match os_name {
        "linux" => Some("natives-linux"),
        "osx" | "macos" => Some(if os_arch == "aarch64" {
            "natives-macos-arm64"
        } else {
            "natives-macos"
        }),
        "windows" => Some(if is_32bit_arch(os_arch) {
            "natives-windows-x86"
        } else {
            "natives-windows"
        }),
        _ => None,
    }
}

/// Maven-style relative path for a *classifier* artifact
/// (`org.lwjgl:lwjgl:3.3.3` + `natives-windows` →
/// `org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3-natives-windows.jar`).
pub fn maven_classifier_rel(name: &str, classifier: &str) -> Option<String> {
    let mut parts = name.splitn(4, ':');
    let group = parts.next()?;
    let artifact = parts.next()?;
    let version = parts.next()?;
    for part in [group, artifact, version] {
        if part.is_empty() {
            return None;
        }
    }
    Some(format!(
        "{}/{}/{}/{}-{}-{classifier}.jar",
        group.replace('.', "/"),
        artifact,
        version,
        artifact,
        version
    ))
}

/// True when a maven coordinate's classifier marks a native archive
/// (e.g. `org.lwjgl:lwjgl:3.3.3:natives-linux` → `Some("natives-linux")`).
///
/// Compliance-level-1 version JSON (1.20.4+) declares platform natives as
/// *separate library entries* with a `natives-*` classifier, gated by OS
/// rules, instead of the legacy per-library `natives` map.
pub fn native_classifier_from_name(name: &str) -> Option<&str> {
    let classifier = name.splitn(4, ':').nth(3)?;
    if classifier.starts_with("natives") {
        Some(classifier)
    } else {
        None
    }
}

/// Resolve a native plan for a library entry that *is* a native archive
/// (the compliance-level-1 format: a `:natives-*` classifier entry). The
/// entry's artifact is downloaded and every non-excluded file is extracted
/// (the archive only contains the platform's own native files).
pub fn native_plan_from_entry(library: &Library) -> Option<NativePlan> {
    let classifier = native_classifier_from_name(&library.name)?;
    let archive_rel = mojang::library_artifact_rel_path(library).ok()?;
    let artifact = library.downloads.as_ref().and_then(|d| d.artifact.as_ref());
    let exclude = library
        .extract
        .as_ref()
        .map(|e| e.exclude.clone())
        .unwrap_or_default();
    Some(NativePlan {
        classifier: classifier.to_string(),
        archive_rel: archive_rel.clone(),
        url: artifact
            .map(|a| a.url.clone())
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| format!("{}/{archive_rel}", mojang::LIBRARY_MAVEN_BASE_URL)),
        sha1: artifact.map(|a| a.sha1.clone()).filter(|s| !s.is_empty()),
        filter: NativeFileFilter::NativeExtensions,
        exclude,
    })
}

/// Resolve the native archive of `library` for the given context, if the
/// library ships natives for that OS (legacy/1.13+ `natives` map format).
///
/// Two `natives` formats exist in the legacy version JSON:
/// - *legacy* (≤1.12.2): the map value is the native **classifier name**
///   (e.g. `"windows": "natives-windows"`), found in `downloads.classifiers`;
/// - *modern* (≥1.13): the map value is a **file name template**
///   (e.g. `"linux": "liblwjgl${arch}.so"`); the classifier is derived from
///   the OS/arch and only the matching file is extracted.
///
/// When the version JSON carries no `downloads` information at all (old
/// manifests), the classifier's maven path and URL are derived from the
/// library coordinates and no sha1 is available. When `downloads` *is*
/// present but lacks the platform classifier, resolution fails rather than
/// guessing (the archive would not exist on the maven).
pub fn resolve_native_plan(library: &Library, ctx: &RuleContext) -> Option<NativePlan> {
    let natives = library.natives.as_ref()?.as_object()?;
    let template = natives.get(&ctx.os_name)?.as_str()?;
    if template.is_empty() {
        return None;
    }

    let classifiers = library
        .downloads
        .as_ref()
        .and_then(|d| d.classifiers.as_ref());

    let exclude = library
        .extract
        .as_ref()
        .map(|e| e.exclude.clone())
        .unwrap_or_default();

    // Legacy format: the natives value *is* the classifier name.
    if let Some(artifact) = classifiers.and_then(|c| c.get(template)) {
        return artifact_plan(library, template, artifact, NativeFileFilter::All, exclude);
    }

    // Modern format: value is a file name template; derive the classifier.
    let classifier = native_classifier_for(&ctx.os_name, &ctx.os_arch)?;
    let filter = NativeFileFilter::Exact(substitute_arch(template, &ctx.os_arch));
    match classifiers {
        Some(classifiers) => {
            let artifact = classifiers.get(classifier)?;
            artifact_plan(library, classifier, artifact, filter.clone(), exclude)
        }
        None => {
            let rel = maven_classifier_rel(&library.name, classifier)?;
            Some(NativePlan {
                classifier: classifier.to_string(),
                archive_rel: rel.clone(),
                url: format!("{}/{rel}", mojang::LIBRARY_MAVEN_BASE_URL),
                sha1: None,
                filter,
                exclude,
            })
        }
    }
}

/// The directories `version`'s native libraries are extracted to, in the
/// order of its library list. `data/natives` is shared by all versions, so a
/// game must only be given its own: another version's LWJGL crashes it.
pub fn native_dirs(version: &VersionManifest, data_dir: &Path, ctx: &RuleContext) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for library in &version.libraries {
        if !evaluate_rules(library.rules.as_ref(), ctx) {
            continue;
        }
        let plan = native_plan_from_entry(library).or_else(|| resolve_native_plan(library, ctx));
        if let Some(plan) = plan {
            let dir = data_dir.join(NATIVES_DIR).join(plan.dir_name());
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    dirs
}

/// Build a [`NativePlan`] from a classifier artifact from the version JSON,
/// falling back to the derived maven path/URL when fields are missing.
fn artifact_plan(
    library: &Library,
    classifier: &str,
    artifact: &LibraryArtifact,
    filter: NativeFileFilter,
    exclude: Vec<String>,
) -> Option<NativePlan> {
    let archive_rel = if artifact.path.is_empty() {
        maven_classifier_rel(&library.name, classifier)?
    } else {
        artifact.path.replace('\\', "/")
    };
    Some(NativePlan {
        classifier: classifier.to_string(),
        archive_rel: archive_rel.clone(),
        url: if artifact.url.is_empty() {
            format!("{}/{archive_rel}", mojang::LIBRARY_MAVEN_BASE_URL)
        } else {
            artifact.url.clone()
        },
        sha1: Some(artifact.sha1.clone()),
        filter,
        exclude,
    })
}

// ---------------------------------------------------------------------------
// Zip helpers (pure where possible)
// ---------------------------------------------------------------------------

/// Whether the leading bytes look like a zip (local file header or empty
/// archive). Bare native files (`.dll`, `.so`, ...) start with `MZ` / ELF.
pub fn looks_like_zip(data: &[u8]) -> bool {
    data.len() >= 4 && (data.starts_with(b"PK\x03\x04") || data.starts_with(b"PK\x05\x06"))
}

/// Whether the file at `path` is a zip (magic byte probe).
fn is_zip_file(path: &Path) -> std::result::Result<bool, ClientInstallError> {
    let mut file = std::fs::File::open(path)?;
    let mut buf = [0u8; 4];
    let n = file.read(&mut buf)?;
    Ok(looks_like_zip(&buf[..n]))
}

/// Whether a zip entry name is excluded by the given patterns.
/// Patterns ending in `/` match the directory itself and everything inside
/// it; other patterns match only the exact name.
pub fn is_excluded(entry_name: &str, exclude: &[String]) -> bool {
    exclude.iter().any(|pattern| {
        if pattern.ends_with('/') {
            entry_name.starts_with(pattern.as_str())
        } else {
            entry_name == pattern.as_str()
        }
    })
}

/// Extract native files from `archive` into `out_dir`.
///
/// Zip archives: entries are flattened to their file name (the JVM resolves
/// `java.library.path` entries non-recursively), filtered by `filter` and
/// `exclude` patterns. A non-zip archive is treated as a single native file
/// and copied under its original file name.
///
/// Returns the list of extracted file names.
fn extract_natives_sync(
    archive: &Path,
    out_dir: &Path,
    filter: &NativeFileFilter,
    exclude: &[String],
) -> std::result::Result<Vec<String>, ClientInstallError> {
    if !is_zip_file(archive)? {
        let file_name = archive
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "archive has no file name")
            })?;
        std::fs::create_dir_all(out_dir)?;
        std::fs::copy(archive, out_dir.join(file_name))?;
        return Ok(vec![file_name.to_string()]);
    }

    let out_name = out_dir
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "out_dir has no file name")
        })?
        .to_string();
    // Extract into a sibling dir first and rename, so a crash mid-extract
    // never leaves a half-populated directory that the idempotency check
    // (`out_dir exists`) would mistake for finished.
    let tmp_dir = out_dir.with_file_name(format!("{out_name}.tmp"));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir)?;

    let extracted = extract_zip_natives(archive, &tmp_dir, filter, exclude)?;

    std::fs::rename(&tmp_dir, out_dir).inspect_err(|_| {
        let _ = std::fs::remove_dir_all(&tmp_dir);
    })?;
    Ok(extracted)
}

fn extract_zip_natives(
    archive: &Path,
    out_dir: &Path,
    filter: &NativeFileFilter,
    exclude: &[String],
) -> std::result::Result<Vec<String>, ClientInstallError> {
    let file = std::fs::File::open(archive)?;
    let mut zip = zip::ZipArchive::new(file).map_err(|source| ClientInstallError::Zip {
        path: archive.to_path_buf(),
        source,
    })?;
    let mut extracted = Vec::new();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(|source| ClientInstallError::Zip {
            path: archive.to_path_buf(),
            source,
        })?;
        if entry.is_dir() {
            continue;
        }
        let raw_name = entry.name().to_string();
        // Flatten to the bare file name — also makes zip-slip impossible.
        let file_name = Path::new(&raw_name)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if file_name.is_empty() {
            continue;
        }
        if !filter.matches(file_name) {
            continue;
        }
        if is_excluded(&raw_name, exclude) {
            continue;
        }
        let mut buf = Vec::new();
        std::io::copy(&mut entry, &mut buf)?;
        std::fs::write(out_dir.join(file_name), &buf)?;
        extracted.push(file_name.to_string());
    }
    Ok(extracted)
}

// ---------------------------------------------------------------------------
// Install plan
// ---------------------------------------------------------------------------

/// Maven-style relative path (under `libraries/`) of a version's client jar.
///
/// Mojang's client jar has no maven coordinates; we store it under the
/// conventional `net.minecraft:minecraft:{version}:client` layout so the
/// shared store stays uniform.
pub fn client_jar_rel_path(version_id: &str) -> String {
    format!("net/minecraft/minecraft/{version_id}/minecraft-{version_id}-client.jar")
}

/// One unit of work in the install plan (a single downloadable file).
enum Step {
    ClientJar {
        url: String,
        sha1: String,
        dest: PathBuf,
        name: String,
    },
    Library {
        library_name: String,
        index: usize,
    },
    Native {
        library_name: String,
        classifier: String,
        archive_rel: String,
        url: String,
        sha1: Option<String>,
        out_dir: PathBuf,
        filter: NativeFileFilter,
        exclude: Vec<String>,
    },
    Asset {
        name: String,
        hash: String,
        dest: PathBuf,
    },
}

impl Step {
    fn display_name(&self) -> String {
        match self {
            Step::ClientJar { name, .. } => name.clone(),
            Step::Library { library_name, .. } => library_name.clone(),
            Step::Native {
                library_name,
                classifier,
                ..
            } => format!("{library_name} [natives: {classifier}]"),
            Step::Asset { name, .. } => name.clone(),
        }
    }
}

/// Size of the game jar and assets that are not there yet; libraries are
/// small in comparison and checked one by one.
fn missing_bytes(plan: &InstallPlan, version: &VersionManifest, assets: &AssetIndex) -> u64 {
    let size = |step: &Step| match step {
        Step::ClientJar { dest, .. } if !dest.exists() => version.downloads.client.as_ref()?.size,
        Step::Asset { name, dest, .. } if !dest.exists() => Some(assets.objects.get(name)?.size),
        _ => None,
    };
    plan.steps.iter().filter_map(size).sum()
}

struct InstallPlan {
    steps: Vec<Step>,
    natives_dir: PathBuf,
    client_jar: PathBuf,
    asset_index: String,
    java_required: u32,
}

impl std::fmt::Debug for InstallPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InstallPlan")
            .field("steps", &self.steps.len())
            .finish_non_exhaustive()
    }
}

/// Build the ordered, de-duplicated list of files to ensure for a version.
fn build_plan(
    version: &VersionManifest,
    asset_index: &AssetIndex,
    ctx: &RuleContext,
    data_dir: &Path,
) -> Result<InstallPlan> {
    let natives_dir = data_dir.join(NATIVES_DIR);
    let mut steps = Vec::new();

    // (1) Client jar.
    let client = version
        .downloads
        .client
        .as_ref()
        .ok_or_else(|| ClientInstallError::MissingClientArtifact(version.id.clone()))?;
    let client_dest = data_dir
        .join(mojang::LIBRARIES_DIR)
        .join(client_jar_rel_path(&version.id));
    steps.push(Step::ClientJar {
        url: client.url.clone(),
        sha1: client.sha1.clone(),
        dest: client_dest.clone(),
        name: format!("client.jar ({})", version.id),
    });

    // (2)+(3) Libraries and their natives.
    for (index, library) in version.libraries.iter().enumerate() {
        if !evaluate_rules(library.rules.as_ref(), ctx) {
            continue;
        }

        // Compliance-level-1 format: the entry itself is a platform native
        // archive (`...:natives-linux` etc.); it is not a classpath library.
        if let Some(native) = native_plan_from_entry(library) {
            let out_dir = natives_dir.join(native.dir_name());
            steps.push(Step::Native {
                library_name: library.name.clone(),
                classifier: native.classifier,
                archive_rel: native.archive_rel,
                url: native.url,
                sha1: native.sha1,
                out_dir,
                filter: native.filter,
                exclude: native.exclude,
            });
            continue;
        }

        // Validate coordinates up front so a broken library surfaces before
        // any downloading starts.
        mojang::library_artifact_rel_path(library)?;
        steps.push(Step::Library {
            library_name: library.name.clone(),
            index,
        });

        match resolve_native_plan(library, ctx) {
            Some(native) => {
                let out_dir = natives_dir.join(native.dir_name());
                steps.push(Step::Native {
                    library_name: library.name.clone(),
                    classifier: native.classifier,
                    archive_rel: native.archive_rel,
                    url: native.url,
                    sha1: native.sha1,
                    out_dir,
                    filter: native.filter,
                    exclude: native.exclude,
                });
            }
            None if library.natives.is_some() => {
                tracing::warn!(
                    library = %library.name,
                    os = %ctx.os_name,
                    "library declares natives but none apply to this platform; skipping natives"
                );
            }
            None => {}
        }
    }

    // (4) Assets (objects are addressed by hash; several paths may share
    // one object, so de-duplicate by hash).
    let mut seen_hashes = HashSet::new();
    for (name, object) in &asset_index.objects {
        if !seen_hashes.insert(object.hash.clone()) {
            continue;
        }
        if object.hash.len() < 2 {
            return Err(ClientInstallError::InvalidAsset {
                name: name.clone(),
                reason: object.hash.clone(),
            });
        }
        let dest = data_dir
            .join(mojang::ASSETS_DIR)
            .join("objects")
            .join(&object.hash[..2])
            .join(&object.hash);
        steps.push(Step::Asset {
            name: name.clone(),
            hash: object.hash.clone(),
            dest,
        });
    }

    Ok(InstallPlan {
        steps,
        natives_dir,
        client_jar: client_dest,
        asset_index: version.asset_index.id.clone(),
        java_required: java::required_major_for(&version.java_version),
    })
}

// ---------------------------------------------------------------------------
// Installer
// ---------------------------------------------------------------------------

/// Options for one [`ClientInstaller::install`] run.
pub struct InstallOptions {
    /// OS/feature context for library rule evaluation.
    pub context: RuleContext,
    /// When set to `true`, the installer stops at the next file boundary.
    pub cancel_token: Option<CancellationToken>,
    /// Progress reporting (`files_done`, `files_total`, `current_name`).
    pub progress: Option<ProgressCallback>,
}

impl InstallOptions {
    /// Options for the current host with no cancellation and no progress
    /// reporting.
    pub fn current() -> Self {
        Self::default()
    }
}

impl Default for InstallOptions {
    fn default() -> Self {
        Self {
            context: RuleContext::current(),
            cancel_token: None,
            progress: None,
        }
    }
}

/// Result of a completed client install.
#[derive(Debug, Clone)]
pub struct ClientInstallResult {
    /// `true` when every client file for the version is present in the
    /// shared data store and verified.
    pub game_dir_ready: bool,
    /// `data/natives`, containing one subdirectory per native artifact
    /// (`{artifact-sha1}/`). The launcher must add each subdirectory to
    /// `java.library.path`.
    pub natives_dir: PathBuf,
    /// Minimum Java major version this game version requires.
    pub java_required: u32,
    /// Path of the (verified) client jar in the shared store.
    pub client_jar: PathBuf,
    /// Asset index id used for this version (e.g. `"29"`).
    pub asset_index: String,
}

/// Idempotent installer for the client files of a Minecraft version,
/// backed by a [`MojangClient`] (all files land in its data dir).
#[derive(Debug, Clone)]
pub struct ClientInstaller {
    mojang: MojangClient,
}

impl ClientInstaller {
    /// Create an installer sharing `mojang`'s data dir.
    pub fn new(mojang: MojangClient) -> Self {
        Self { mojang }
    }

    /// Create an installer using a fresh Mojang client under `data_dir`.
    pub fn for_data_dir(data_dir: impl Into<PathBuf>) -> Self {
        Self::new(MojangClient::new(data_dir))
    }

    /// The underlying Mojang client (for reuse, e.g. the Java manager).
    pub fn mojang(&self) -> &MojangClient {
        &self.mojang
    }

    /// Ensure all client files for `version_id` exist in the shared data
    /// store, then return the install summary.
    ///
    /// Missing or corrupt files are (re)downloaded and sha1-verified;
    /// existing verified files are skipped, so the call is safe to repeat.
    /// Cancellation is checked between files (see [`InstallOptions`]).
    pub async fn install(
        &self,
        version_id: &str,
        options: &mut InstallOptions,
    ) -> Result<ClientInstallResult> {
        let version = self.mojang.version(version_id, false).await?;
        let asset_index = self.mojang.asset_index(&version.asset_index, false).await?;
        let data_dir = self.mojang.data_dir().to_path_buf();
        let plan = build_plan(&version, &asset_index, &options.context, &data_dir)?;

        disk_space::ensure(&data_dir, missing_bytes(&plan, &version, &asset_index))?;

        let files_total = plan.steps.len() as u64;
        tracing::info!(
            version = %version.id,
            files = files_total,
            os = %options.context.os_name,
            "client install plan ready"
        );

        for (i, step) in plan.steps.iter().enumerate() {
            if let Some(token) = &options.cancel_token {
                if token.load(Ordering::Relaxed) {
                    tracing::info!(
                        version = %version.id,
                        done = i,
                        total = files_total,
                        "client install cancelled"
                    );
                    return Err(ClientInstallError::Cancelled);
                }
            }
            let name = step.display_name();
            if let Some(callback) = options.progress.as_deref_mut() {
                callback(InstallProgress {
                    files_done: i as u64,
                    files_total,
                    current_name: Some(name.clone()),
                });
            }
            tracing::debug!(file = %name, "ensuring client file");
            self.execute_step(&version, &data_dir, step).await?;
        }

        if let Some(callback) = options.progress.as_deref_mut() {
            callback(InstallProgress {
                files_done: files_total,
                files_total,
                current_name: None,
            });
        }

        Ok(ClientInstallResult {
            game_dir_ready: true,
            natives_dir: plan.natives_dir,
            java_required: plan.java_required,
            client_jar: plan.client_jar,
            asset_index: plan.asset_index,
        })
    }

    async fn execute_step(
        &self,
        version: &VersionManifest,
        data_dir: &Path,
        step: &Step,
    ) -> Result<()> {
        match step {
            Step::ClientJar {
                url, sha1, dest, ..
            } => {
                self.mojang
                    .download_with_sha1(url, dest, Some(sha1))
                    .await?;
            }
            Step::Library { index, .. } => {
                self.mojang
                    .download_library(&version.libraries[*index])
                    .await?;
            }
            Step::Native {
                archive_rel,
                url,
                sha1,
                out_dir,
                filter,
                exclude,
                ..
            } => {
                let archive = data_dir.join(mojang::LIBRARIES_DIR).join(archive_rel);
                self.mojang
                    .download_with_sha1(url, &archive, sha1.as_deref())
                    .await?;
                if !out_dir.exists() {
                    let extracted = self
                        .extract_natives(&archive, out_dir, filter, exclude)
                        .await?;
                    tracing::info!(
                        archive = %archive.display(),
                        files = extracted.len(),
                        "extracted natives into {}",
                        out_dir.display()
                    );
                }
            }
            Step::Asset { hash, dest, .. } => {
                let url = self.mojang.asset_url(hash)?;
                self.mojang
                    .download_with_sha1(&url, dest, Some(hash))
                    .await?;
            }
        }
        Ok(())
    }

    /// Extract native files from a downloaded archive (off the async
    /// executor), unless the target directory was already populated.
    async fn extract_natives(
        &self,
        archive: &Path,
        out_dir: &Path,
        filter: &NativeFileFilter,
        exclude: &[String],
    ) -> Result<Vec<String>> {
        let (archive_c, out_dir_c, filter_c, exclude_c) = (
            archive.to_path_buf(),
            out_dir.to_path_buf(),
            filter.clone(),
            exclude.to_vec(),
        );
        let extracted = tokio::task::spawn_blocking(move || {
            extract_natives_sync(&archive_c, &out_dir_c, &filter_c, &exclude_c)
        })
        .await
        .map_err(ClientInstallError::Spawn)?;
        extracted
    }
}

// ---------------------------------------------------------------------------
// Tests (offline; fixtures under tests/fixtures/mojang)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write as _;

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/mojang");

    fn ctx(os_name: &str, os_arch: &str) -> RuleContext {
        RuleContext {
            os_name: os_name.to_string(),
            os_arch: os_arch.to_string(),
            os_version: String::new(),
            features: HashSet::new(),
        }
    }

    fn rules(value: &serde_json::Value) -> Option<&serde_json::Value> {
        Some(value)
    }

    fn fixture_version() -> VersionManifest {
        let path = Path::new(FIXTURES).join("1.21.11.json");
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
        serde_json::from_str(&text).unwrap()
    }

    fn fixture_asset_index() -> AssetIndex {
        let path = Path::new(FIXTURES).join("asset_index_29.json");
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
        serde_json::from_str(&text).unwrap()
    }

    // -- rule evaluation ------------------------------------------------------

    #[test]
    fn rules_none_means_allowed() {
        assert!(evaluate_rules(None, &ctx("windows", "x86_64")));
    }

    #[test]
    fn rules_empty_array_means_disallowed() {
        assert!(!evaluate_rules(
            rules(&json!([])),
            &ctx("windows", "x86_64")
        ));
    }

    #[test]
    fn rules_unconditional_allow_and_disallow() {
        assert!(evaluate_rules(
            rules(&json!([{"action": "allow"}])),
            &ctx("windows", "x86_64")
        ));
        assert!(!evaluate_rules(
            rules(&json!([{"action": "disallow"}])),
            &ctx("windows", "x86_64")
        ));
    }

    #[test]
    fn rules_os_name_match() {
        let r = json!([{"action": "allow", "os": {"name": "osx"}}]);
        assert!(!evaluate_rules(rules(&r), &ctx("windows", "x86_64")));
        assert!(evaluate_rules(rules(&r), &ctx("osx", "aarch64")));
        assert!(!evaluate_rules(rules(&r), &ctx("linux", "x86_64")));
    }

    #[test]
    fn rules_os_arch_match() {
        let r = json!([{"action": "allow", "os": {"arch": "x86"}}]);
        assert!(evaluate_rules(rules(&r), &ctx("windows", "x86")));
        assert!(!evaluate_rules(rules(&r), &ctx("windows", "x86_64")));
        assert!(!evaluate_rules(rules(&r), &ctx("linux", "aarch64")));
    }

    #[test]
    fn rules_last_matching_rule_wins() {
        let r = json!([
            {"action": "allow"},
            {"action": "disallow", "os": {"name": "windows"}}
        ]);
        assert!(!evaluate_rules(rules(&r), &ctx("windows", "x86_64")));
        assert!(evaluate_rules(rules(&r), &ctx("linux", "x86_64")));

        let r = json!([
            {"action": "disallow"},
            {"action": "allow", "os": {"name": "windows"}}
        ]);
        assert!(evaluate_rules(rules(&r), &ctx("windows", "x86_64")));
        assert!(!evaluate_rules(rules(&r), &ctx("linux", "x86_64")));
    }

    #[test]
    fn rules_features_required() {
        let r = json!([{"action": "allow", "features": {"is_demo_user": true}}]);
        let plain = ctx("windows", "x86_64");
        assert!(!evaluate_rules(rules(&r), &plain));
        let demo = plain.clone().with_feature("is_demo_user");
        assert!(evaluate_rules(rules(&r), &demo));

        // A `false` feature value requires the feature to be absent.
        let r = json!([{"action": "allow", "features": {"is_demo_user": false}}]);
        assert!(evaluate_rules(rules(&r), &plain));
        assert!(!evaluate_rules(rules(&r), &demo));
    }

    #[test]
    fn rules_os_version_regex() {
        let r = json!([{"action": "allow", "os": {"name": "windows", "version": "10.*"}}]);
        let mut c = ctx("windows", "x86_64");
        c.os_version = "10.0.22631".to_string();
        assert!(evaluate_rules(rules(&r), &c));
        c.os_version = "11.0.1".to_string();
        assert!(!evaluate_rules(rules(&r), &c));
        // Empty version = unknown: condition treated as satisfied.
        c.os_version = String::new();
        assert!(evaluate_rules(rules(&r), &c));
    }

    #[test]
    fn rules_malformed_values_are_lenient() {
        // Not an array: treated as no rules at all -> allowed.
        assert!(evaluate_rules(
            rules(&json!({"action": "allow"})),
            &ctx("windows", "x86_64")
        ));
        // Unrecognized action: the rule is skipped; nothing then grants
        // access, so the library is disallowed.
        assert!(!evaluate_rules(
            rules(&json!([{"action": "maybe"}])),
            &ctx("windows", "x86_64")
        ));
        // Mixed: a bad rule is skipped, a good one still applies.
        assert!(evaluate_rules(
            rules(&json!([{"action": "maybe"}, {"action": "allow"}])),
            &ctx("windows", "x86_64")
        ));
    }

    #[test]
    fn rules_fixture_1_21_11() {
        let version = fixture_version();
        // No rules -> allowed everywhere.
        let lz4 = &version.libraries[0];
        assert!(lz4.rules.is_none());
        assert!(evaluate_rules(
            lz4.rules.as_ref(),
            &ctx("windows", "x86_64")
        ));
        // osx-only objc bridge.
        let objc = &version.libraries[1];
        assert!(!evaluate_rules(
            objc.rules.as_ref(),
            &ctx("windows", "x86_64")
        ));
        assert!(!evaluate_rules(
            objc.rules.as_ref(),
            &ctx("linux", "x86_64")
        ));
        assert!(evaluate_rules(objc.rules.as_ref(), &ctx("osx", "x86_64")));
        assert!(evaluate_rules(objc.rules.as_ref(), &ctx("osx", "aarch64")));
    }

    // -- path derivation --------------------------------------------------------

    #[test]
    fn client_jar_rel_path_formats() {
        assert_eq!(
            client_jar_rel_path("1.21.11"),
            "net/minecraft/minecraft/1.21.11/minecraft-1.21.11-client.jar"
        );
        assert_eq!(
            client_jar_rel_path("26.3"),
            "net/minecraft/minecraft/26.3/minecraft-26.3-client.jar"
        );
    }

    #[test]
    fn maven_classifier_rel_formats() {
        assert_eq!(
            maven_classifier_rel("org.lwjgl:lwjgl:3.3.3", "natives-windows").unwrap(),
            "org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3-natives-windows.jar"
        );
        assert_eq!(
            maven_classifier_rel("com.mojang:patchy:2.2.10", "natives-macos").unwrap(),
            "com/mojang/patchy/2.2.10/patchy-2.2.10-natives-macos.jar"
        );
        assert!(maven_classifier_rel("not-maven", "natives-linux").is_none());
        assert!(maven_classifier_rel("a:b", "natives-linux").is_none());
    }

    // -- native resolution --------------------------------------------------------

    fn lib(name: &str, natives: serde_json::Value, downloads: serde_json::Value) -> Library {
        serde_json::from_value(json!({
            "name": name,
            "natives": natives,
            "downloads": downloads
        }))
        .unwrap()
    }

    #[test]
    fn native_classifier_for_os_formats() {
        assert_eq!(
            native_classifier_for("linux", "x86_64"),
            Some("natives-linux")
        );
        assert_eq!(
            native_classifier_for("osx", "x86_64"),
            Some("natives-macos")
        );
        assert_eq!(
            native_classifier_for("osx", "aarch64"),
            Some("natives-macos-arm64")
        );
        assert_eq!(
            native_classifier_for("windows", "x86_64"),
            Some("natives-windows")
        );
        assert_eq!(
            native_classifier_for("windows", "x86"),
            Some("natives-windows-x86")
        );
        assert_eq!(native_classifier_for("beos", "x86_64"), None);
    }

    #[test]
    fn native_dirs_cover_both_formats_and_skip_other_systems() {
        let mut version = fixture_version();
        let natives = json!({"windows": "natives-windows", "linux": "natives-linux"});
        let downloads = json!({"classifiers": {
            "natives-windows": {"path": "a/b/1/b-1-natives-windows.jar", "url": "u", "sha1": "win"},
            "natives-linux": {"path": "a/b/1/b-1-natives-linux.jar", "url": "u", "sha1": "old"}
        }});
        let legacy = || lib("a:b:1", natives.clone(), downloads.clone());
        let entry: Library = serde_json::from_value(json!({
            "name": "a:c:1:natives-linux",
            "downloads": {"artifact": {"path": "a/c/1/c-1-natives-linux.jar", "url": "u", "sha1": "new"}},
            "rules": [{"action": "allow", "os": {"name": "linux"}}]
        }))
        .unwrap();
        // Old versions list the same library twice.
        version.libraries = vec![legacy(), legacy(), entry];

        let dirs = |os| native_dirs(&version, Path::new("/data"), &ctx(os, "x86_64"));
        let dir = |name| Path::new("/data/natives").join(name);
        assert_eq!(dirs("linux"), [dir("old"), dir("new")]);
        assert_eq!(dirs("windows"), [dir("win")]);
    }

    #[test]
    fn arch_suffix_and_substitution() {
        assert_eq!(arch_suffix("x86_64"), "64");
        assert_eq!(arch_suffix("aarch64"), "64");
        assert_eq!(arch_suffix("x86"), "32");
        assert!(is_32bit_arch("x86"));
        assert!(is_32bit_arch("i686"));
        assert!(!is_32bit_arch("x86_64"));
        assert_eq!(
            substitute_arch("liblwjgl${arch}.so", "x86_64"),
            "liblwjgl64.so"
        );
        assert_eq!(
            substitute_arch("liblwjgl${arch}.so", "x86"),
            "liblwjgl32.so"
        );
        assert_eq!(substitute_arch("liblwjgl.dll", "x86_64"), "liblwjgl.dll");
    }

    #[test]
    fn resolve_native_legacy_format_classifier_value() {
        let l = lib(
            "org.lwjgl.lwjgl:lwjgl:2.9.4-nightly-20150209",
            json!({"windows": "natives-windows", "linux": "natives-linux"}),
            json!({"classifiers": {
                "natives-windows": {"path": "org/lwjgl/lwjgl/2.9.4-nightly-20150209/lwjgl-2.9.4-nightly-20150209-natives-windows.jar",
                                    "url": "https://x/w.jar", "sha1": "aaa"},
                "natives-linux": {"path": "org/lwjgl/lwjgl/2.9.4-nightly-20150209/lwjgl-2.9.4-nightly-20150209-natives-linux.jar",
                                   "url": "https://x/l.jar", "sha1": "bbb"}
            }}),
        );
        let plan = resolve_native_plan(&l, &ctx("windows", "x86_64")).unwrap();
        assert_eq!(plan.classifier, "natives-windows");
        assert_eq!(plan.url, "https://x/w.jar");
        assert_eq!(plan.sha1.as_deref(), Some("aaa"));
        assert_eq!(plan.filter, NativeFileFilter::All);
        assert_eq!(plan.dir_name(), "aaa");

        let plan = resolve_native_plan(&l, &ctx("linux", "x86_64")).unwrap();
        assert_eq!(plan.classifier, "natives-linux");
        assert_eq!(plan.url, "https://x/l.jar");

        // No natives entry for osx.
        assert!(resolve_native_plan(&l, &ctx("osx", "x86_64")).is_none());
    }

    #[test]
    fn resolve_native_modern_format_file_template() {
        let l = lib(
            "org.lwjgl:lwjgl:3.3.3",
            json!({"windows": "liblwjgl.dll", "linux": "liblwjgl${arch}.so", "osx": "liblwjgl.dylib"}),
            json!({"classifiers": {
                "natives-windows": {"path": "org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3-natives-windows.jar", "url": "u-w", "sha1": "s1"},
                "natives-windows-x86": {"path": "org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3-natives-windows-x86.jar", "url": "u-wx", "sha1": "s2"},
                "natives-linux": {"path": "org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3-natives-linux.jar", "url": "u-l", "sha1": "s3"},
                "natives-macos": {"path": "org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3-natives-macos.jar", "url": "u-m", "sha1": "s4"},
                "natives-macos-arm64": {"path": "org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3-natives-macos-arm64.jar", "url": "u-ma", "sha1": "s5"}
            }}),
        );
        let plan = resolve_native_plan(&l, &ctx("windows", "x86_64")).unwrap();
        assert_eq!(plan.classifier, "natives-windows");
        assert_eq!(plan.url, "u-w");
        assert_eq!(
            plan.filter,
            NativeFileFilter::Exact("liblwjgl.dll".to_string())
        );
        assert_eq!(plan.dir_name(), "s1");

        let plan = resolve_native_plan(&l, &ctx("windows", "x86")).unwrap();
        assert_eq!(plan.classifier, "natives-windows-x86");
        assert_eq!(plan.url, "u-wx");

        let plan = resolve_native_plan(&l, &ctx("linux", "x86_64")).unwrap();
        assert_eq!(
            plan.filter,
            NativeFileFilter::Exact("liblwjgl64.so".to_string())
        );
        let plan = resolve_native_plan(&l, &ctx("linux", "x86")).unwrap();
        assert_eq!(
            plan.filter,
            NativeFileFilter::Exact("liblwjgl32.so".to_string())
        );

        let plan = resolve_native_plan(&l, &ctx("osx", "x86_64")).unwrap();
        assert_eq!(plan.classifier, "natives-macos");
        let plan = resolve_native_plan(&l, &ctx("osx", "aarch64")).unwrap();
        assert_eq!(plan.classifier, "natives-macos-arm64");
        assert_eq!(
            plan.filter,
            NativeFileFilter::Exact("liblwjgl.dylib".to_string())
        );
    }

    #[test]
    fn resolve_native_without_downloads_derives_maven_path() {
        let l = lib(
            "org.lwjgl:lwjgl:3.3.3",
            json!({"linux": "liblwjgl${arch}.so"}),
            json!({}),
        );
        let plan = resolve_native_plan(&l, &ctx("linux", "x86_64")).unwrap();
        assert_eq!(
            plan.archive_rel,
            "org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3-natives-linux.jar"
        );
        assert_eq!(
            plan.url,
            "https://libraries.minecraft.net/org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3-natives-linux.jar"
        );
        assert_eq!(
            plan.filter,
            NativeFileFilter::Exact("liblwjgl64.so".to_string())
        );
        // Unknown sha1 -> dir name derived from the maven path.
        assert_eq!(
            plan.dir_name(),
            mojang::sha1_hex(plan.archive_rel.as_bytes())
        );
    }

    #[test]
    fn resolve_native_missing_classifier_is_none() {
        let l = lib(
            "org.lwjgl:lwjgl:3.3.3",
            json!({"linux": "liblwjgl${arch}.so"}),
            json!({"classifiers": {"natives-windows": {"path": "w", "url": "u", "sha1": "s"}}}),
        );
        assert!(resolve_native_plan(&l, &ctx("linux", "x86_64")).is_none());
    }

    #[test]
    fn resolve_native_no_natives_section_is_none() {
        let l = lib("at.yawk.lz4:lz4-java:1.8.1", json!({}), json!({}));
        // natives: {} has no entry for the current OS.
        assert!(resolve_native_plan(&l, &ctx("windows", "x86_64")).is_none());
        let l2: Library = serde_json::from_value(json!({"name": "a:b:1"})).unwrap();
        assert!(resolve_native_plan(&l2, &ctx("windows", "x86_64")).is_none());
    }

    #[test]
    fn resolve_native_carries_extract_exclude() {
        let l: Library = serde_json::from_value(json!({
            "name": "org.lwjgl:lwjgl:3.3.3",
            "natives": {"linux": "liblwjgl${arch}.so"},
            "extract": {"exclude": ["META-INF/"]},
            "downloads": {"classifiers": {"natives-linux": {"path": "l", "url": "ul", "sha1": "s"}}}
        }))
        .unwrap();
        let plan = resolve_native_plan(&l, &ctx("linux", "x86_64")).unwrap();
        assert_eq!(plan.exclude, vec!["META-INF/".to_string()]);
    }

    // -- compliance-level-1 native entries ----------------------------------------

    #[test]
    fn native_classifier_from_name_formats() {
        assert_eq!(
            native_classifier_from_name("org.lwjgl:lwjgl:3.3.3:natives-linux"),
            Some("natives-linux")
        );
        assert_eq!(
            native_classifier_from_name("org.lwjgl:lwjgl:3.3.3:natives-windows-x86"),
            Some("natives-windows-x86")
        );
        // Three-part coordinates: no classifier.
        assert_eq!(native_classifier_from_name("org.lwjgl:lwjgl:3.3.3"), None);
        // Non-native classifiers are ordinary libraries.
        assert_eq!(native_classifier_from_name("a:b:1:sources"), None);
        assert_eq!(native_classifier_from_name("a:b:1:win"), None);
    }

    #[test]
    fn native_plan_from_entry_uses_artifact() {
        let l: Library = serde_json::from_value(json!({
            "name": "org.lwjgl:lwjgl-freetype:3.4.3:natives-linux",
            "downloads": {"artifact": {"path": "org/lwjgl/lwjgl-freetype/3.4.3/lwjgl-freetype-3.4.3-natives-linux.jar",
                                       "url": "https://x/f.jar", "sha1": "deadbeef", "size": 1}}
        }))
        .unwrap();
        let plan = native_plan_from_entry(&l).unwrap();
        assert_eq!(plan.classifier, "natives-linux");
        assert_eq!(
            plan.archive_rel,
            "org/lwjgl/lwjgl-freetype/3.4.3/lwjgl-freetype-3.4.3-natives-linux.jar"
        );
        assert_eq!(plan.url, "https://x/f.jar");
        assert_eq!(plan.sha1.as_deref(), Some("deadbeef"));
        assert_eq!(plan.filter, NativeFileFilter::NativeExtensions);
        assert_eq!(plan.dir_name(), "deadbeef");

        // Without a downloads block: maven path and URL are derived, no sha1.
        let l2: Library =
            serde_json::from_value(json!({"name": "org.lwjgl:lwjgl:3.3.3:natives-osx"})).unwrap();
        let plan = native_plan_from_entry(&l2).unwrap();
        assert_eq!(
            plan.archive_rel,
            "org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3-natives-osx.jar"
        );
        assert_eq!(
            plan.url,
            "https://libraries.minecraft.net/org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3-natives-osx.jar"
        );
        assert!(plan.sha1.is_none());

        // A plain library is not a native entry.
        let l3: Library = serde_json::from_value(json!({"name": "org.lwjgl:lwjgl:3.3.3"})).unwrap();
        assert!(native_plan_from_entry(&l3).is_none());
    }

    #[test]
    fn build_plan_new_format_native_entries() {
        let mut version = fixture_version();
        version.libraries.push(
            serde_json::from_value(json!({
                "name": "org.lwjgl:lwjgl:3.3.3:natives-linux",
                "rules": [{"action": "allow", "os": {"name": "linux"}}],
                "downloads": {"artifact": {"path": "org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3-natives-linux.jar",
                                           "url": "https://x/nl.jar", "sha1": "a".repeat(40)}}
            }))
            .unwrap(),
        );
        version.libraries.push(
            serde_json::from_value(json!({
                "name": "org.lwjgl:lwjgl:3.3.3:natives-windows",
                "rules": [{"action": "allow", "os": {"name": "windows"}}],
                "downloads": {"artifact": {"path": "org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3-natives-windows.jar",
                                           "url": "https://x/nw.jar", "sha1": "b".repeat(40)}}
            }))
            .unwrap(),
        );
        let index = fixture_asset_index();
        let dir = std::env::temp_dir().join("mc-manager-plan-test-newfmt");

        // On linux: exactly one native step (the linux entry), and it is
        // NOT also a classpath library.
        let plan = build_plan(&version, &index, &ctx("linux", "x86_64"), &dir).unwrap();
        let natives: Vec<_> = plan
            .steps
            .iter()
            .filter_map(|s| match s {
                Step::Native {
                    classifier,
                    out_dir,
                    filter,
                    ..
                } => Some((classifier.clone(), out_dir.clone(), filter.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(natives.len(), 1);
        assert_eq!(natives[0].0, "natives-linux");
        assert_eq!(natives[0].1, dir.join("natives").join("a".repeat(40)));
        assert_eq!(natives[0].2, NativeFileFilter::NativeExtensions);
        assert!(!plan.steps.iter().any(|s| matches!(
            s,
            Step::Library { library_name, .. }
                if library_name.starts_with("org.lwjgl:lwjgl:3.3.3:natives")
        )));

        // On windows: the windows entry applies instead.
        let plan = build_plan(&version, &index, &ctx("windows", "x86_64"), &dir).unwrap();
        let natives: Vec<_> = plan
            .steps
            .iter()
            .filter_map(|s| match s {
                Step::Native { classifier, .. } => Some(classifier.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(natives, vec!["natives-windows".to_string()]);
    }

    // -- exclusion + zip magic ------------------------------------------------------

    #[test]
    fn exclusion_patterns() {
        assert!(is_excluded(
            "META-INF/MANIFEST.MF",
            &["META-INF/".to_string()]
        ));
        assert!(is_excluded("META-INF/", &["META-INF/".to_string()]));
        assert!(!is_excluded("META-INF", &["META-INF/".to_string()]));
        assert!(!is_excluded("liblwjgl64.so", &["META-INF/".to_string()]));
        assert!(!is_excluded("meta-inf/x.so", &["META-INF/".to_string()]));
        assert!(is_excluded("keep.txt", &["keep.txt".to_string()]));
        assert!(!is_excluded("dir/keep.txt", &["keep.txt".to_string()]));
        assert!(!is_excluded("anything", &[]));
        assert!(is_excluded(
            "a.bin",
            &["a.bin".to_string(), "b.bin".to_string()]
        ));
    }

    #[test]
    fn looks_like_zip_magic() {
        assert!(looks_like_zip(b"PK\x03\x04rest"));
        assert!(looks_like_zip(b"PK\x05\x06rest"));
        assert!(!looks_like_zip(b"MZ900000")); // PE (.dll)
        assert!(!looks_like_zip(b"\x7fELF\x02\x01")); // ELF (.so)
        assert!(!looks_like_zip(b"PK"));
        assert!(!looks_like_zip(b""));
    }

    // -- native extraction (hermetic zip) ---------------------------------------------

    fn build_fake_native_zip() -> Vec<u8> {
        let mut buffer = std::io::Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(&mut buffer);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        writer.start_file("liblwjgl64.so", options).unwrap();
        writer.write_all(b"so64").unwrap();
        writer.start_file("liblwjgl32.so", options).unwrap();
        writer.write_all(b"so32").unwrap();
        writer.start_file("META-INF/MANIFEST.MF", options).unwrap();
        writer.write_all(b"meta").unwrap();
        writer.start_file("nested/other.so", options).unwrap();
        writer.write_all(b"other").unwrap();
        writer.finish().unwrap();
        buffer.into_inner()
    }

    #[test]
    fn extract_natives_sync_filters_and_flattens() {
        let dir =
            std::env::temp_dir().join(format!("mc-manager-native-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let archive = dir.join("lwjgl-natives-linux.jar");
        std::fs::write(&archive, build_fake_native_zip()).unwrap();

        // With a file filter: only the matching file, nested paths flattened,
        // excluded entries dropped.
        let out = dir.join("natives").join("abc123");
        let extracted = extract_natives_sync(
            &archive,
            &out,
            &NativeFileFilter::Exact("liblwjgl64.so".to_string()),
            &["META-INF/".to_string()],
        )
        .unwrap();
        assert_eq!(extracted, vec!["liblwjgl64.so".to_string()]);
        assert_eq!(std::fs::read(out.join("liblwjgl64.so")).unwrap(), b"so64");
        assert!(!out.join("liblwjgl32.so").exists());
        assert!(!out.join("nested").exists());
        assert!(!out.join("META-INF").exists());

        // Without a filter: everything except the excluded entries.
        let out2 = dir.join("natives").join("def456");
        let extracted = extract_natives_sync(
            &archive,
            &out2,
            &NativeFileFilter::All,
            &["META-INF/".to_string()],
        )
        .unwrap();
        assert_eq!(
            extracted,
            vec![
                "liblwjgl64.so".to_string(),
                "liblwjgl32.so".to_string(),
                "other.so".to_string()
            ]
        );
        assert!(out2.join("other.so").is_file());
        assert!(!out2.join("nested").exists());
        // No leftover tmp dir after a successful rename.
        assert!(!dir.join("natives").join("def456.tmp").exists());

        // A non-zip "archive" is treated as a single native file.
        let dll = dir.join("jinput.dll");
        std::fs::write(&dll, b"MZfake").unwrap();
        let out3 = dir.join("natives").join("789");
        let extracted = extract_natives_sync(&dll, &out3, &NativeFileFilter::All, &[]).unwrap();
        assert_eq!(extracted, vec!["jinput.dll".to_string()]);
        assert_eq!(std::fs::read(out3.join("jinput.dll")).unwrap(), b"MZfake");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn is_native_file_name_formats() {
        assert!(is_native_file_name("liblwjgl64.so"));
        assert!(is_native_file_name("lwjgl.dll"));
        assert!(is_native_file_name("liblwjgl.dylib"));
        assert!(is_native_file_name("liblwjgl.jnilib"));
        assert!(!is_native_file_name("liblwjgl.so.sha1"));
        assert!(!is_native_file_name("liblwjgl.so.git"));
        assert!(!is_native_file_name("INDEX.LIST"));
        assert!(!is_native_file_name("module-info.class"));
        assert!(!is_native_file_name("MANIFEST.MF"));
        assert!(!is_native_file_name("noext"));
    }

    #[test]
    fn extract_natives_native_extensions_filter_drops_aux_files() {
        // Mimics a compliance-level-1 natives archive: the real native file
        // plus auxiliary metadata files.
        let mut buffer = std::io::Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(&mut buffer);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        writer.start_file("libfreetype.so", options).unwrap();
        writer.write_all(b"so").unwrap();
        writer.start_file("libfreetype.so.sha1", options).unwrap();
        writer.write_all(b"sha1").unwrap();
        writer.start_file("libfreetype.so.git", options).unwrap();
        writer.write_all(b"git").unwrap();
        writer.start_file("INDEX.LIST", options).unwrap();
        writer.write_all(b"index").unwrap();
        writer.start_file("MANIFEST.MF", options).unwrap();
        writer.write_all(b"manifest").unwrap();
        writer.finish().unwrap();

        let dir =
            std::env::temp_dir().join(format!("mc-manager-native-ext-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let archive = dir.join("lwjgl-freetype-natives-linux.jar");
        std::fs::write(&archive, buffer.into_inner()).unwrap();

        let out = dir.join("natives").join("ext");
        let extracted =
            extract_natives_sync(&archive, &out, &NativeFileFilter::NativeExtensions, &[]).unwrap();
        assert_eq!(extracted, vec!["libfreetype.so".to_string()]);
        assert!(!out.join("libfreetype.so.sha1").exists());
        assert!(!out.join("INDEX.LIST").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_natives_sync_zip_error_on_garbage() {
        let dir =
            std::env::temp_dir().join(format!("mc-manager-native-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bad = dir.join("bad.zip");
        std::fs::write(&bad, b"PK\x03\x04garbage-not-a-real-zip").unwrap();
        let err =
            extract_natives_sync(&bad, &dir.join("out"), &NativeFileFilter::All, &[]).unwrap_err();
        assert!(matches!(err, ClientInstallError::Zip { .. }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- plan building ------------------------------------------------------------------

    #[test]
    fn build_plan_windows_counts() {
        let dir = std::env::temp_dir().join("mc-manager-plan-test");
        let version = fixture_version();
        let index = fixture_asset_index();
        let plan = build_plan(&version, &index, &ctx("windows", "x86_64"), &dir).unwrap();
        // 1 client jar + 3 libraries (the objc bridge is osx-only) +
        // 5 fixture assets; the fixture libraries have no natives.
        assert_eq!(plan.steps.len(), 9);
        assert_eq!(plan.java_required, 21);
        assert_eq!(plan.asset_index, "29");
        assert_eq!(plan.natives_dir, dir.join("natives"));
        assert_eq!(
            plan.client_jar,
            dir.join("libraries")
                .join("net/minecraft/minecraft/1.21.11/minecraft-1.21.11-client.jar")
        );
        // Every step's destination lives under the data dir.
        for step in &plan.steps {
            match step {
                Step::ClientJar { dest, .. }
                | Step::Asset { dest, .. }
                | Step::Native { out_dir: dest, .. } => {
                    assert!(
                        dest.starts_with(&dir),
                        "step outside data dir: {}",
                        dest.display()
                    )
                }
                Step::Library { index, .. } => {
                    let rel =
                        mojang::library_artifact_rel_path(&version.libraries[*index]).unwrap();
                    let dest = dir.join(mojang::LIBRARIES_DIR).join(&rel);
                    assert!(
                        dest.starts_with(&dir),
                        "step outside data dir: {}",
                        dest.display()
                    )
                }
            }
        }
    }

    #[test]
    fn build_plan_osx_includes_all_fixture_libraries() {
        let dir = std::env::temp_dir().join("mc-manager-plan-test-osx");
        let version = fixture_version();
        let index = fixture_asset_index();
        let plan = build_plan(&version, &index, &ctx("osx", "aarch64"), &dir).unwrap();
        // 1 client jar + 4 libraries (objc bridge applies on osx) + 5 assets.
        assert_eq!(plan.steps.len(), 10);
    }

    #[test]
    fn build_plan_dedupes_shared_asset_hashes() {
        let mut index = fixture_asset_index();
        // Two paths pointing at the same object.
        index.objects.insert(
            "aliases/same.png".to_string(),
            index.objects["icons/icon_128x128.png"].clone(),
        );
        let dir = std::env::temp_dir().join("mc-manager-plan-test-dedupe");
        let version = fixture_version();
        let plan = build_plan(&version, &index, &ctx("windows", "x86_64"), &dir).unwrap();
        // 1 client + 3 libs + 5 unique asset hashes.
        assert_eq!(plan.steps.len(), 9);
    }

    #[test]
    fn build_plan_missing_client_jar_errors() {
        let mut version = fixture_version();
        version.downloads.client = None;
        let err = build_plan(
            &version,
            &fixture_asset_index(),
            &ctx("windows", "x86_64"),
            Path::new("/tmp"),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            ClientInstallError::MissingClientArtifact(id) if id == "1.21.11"
        ));
    }

    #[test]
    fn build_plan_emits_native_steps() {
        let mut version = fixture_version();
        version.libraries.push(
            serde_json::from_value(json!({
                "name": "org.lwjgl:lwjgl:3.3.3",
                "natives": {"linux": "liblwjgl${arch}.so", "windows": "liblwjgl.dll"},
                "extract": {"exclude": ["META-INF/"]},
                "downloads": {"classifiers": {
                    "natives-linux": {"path": "org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3-natives-linux.jar",
                                      "url": "https://x/l.jar", "sha1": "cafecafecafecafecafecafecafecafecafecafe"},
                    "natives-windows": {"path": "org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3-natives-windows.jar",
                                        "url": "https://x/w.jar", "sha1": "1234567890abcdef1234567890abcdef12345678"}
                }}
            }))
            .unwrap(),
        );
        let index = fixture_asset_index();
        let dir = std::env::temp_dir().join("mc-manager-plan-test-natives");

        let plan = build_plan(&version, &index, &ctx("linux", "x86_64"), &dir).unwrap();
        let mut natives: Vec<_> = plan
            .steps
            .iter()
            .filter_map(|s| match s {
                Step::Native {
                    archive_rel,
                    url,
                    sha1,
                    out_dir,
                    filter,
                    exclude,
                    ..
                } => Some((
                    archive_rel.clone(),
                    url.clone(),
                    sha1.clone(),
                    out_dir.clone(),
                    filter.clone(),
                    exclude.clone(),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(natives.len(), 1);
        let (rel, url, sha1, out_dir, filter, exclude) = natives.pop().unwrap();
        assert_eq!(rel, "org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3-natives-linux.jar");
        assert_eq!(url, "https://x/l.jar");
        assert_eq!(
            sha1.as_deref(),
            Some("cafecafecafecafecafecafecafecafecafecafe")
        );
        assert_eq!(
            out_dir,
            dir.join("natives")
                .join("cafecafecafecafecafecafecafecafecafecafe")
        );
        assert_eq!(filter, NativeFileFilter::Exact("liblwjgl64.so".to_string()));
        assert_eq!(exclude, vec!["META-INF/".to_string()]);

        // The same library on windows picks the windows classifier.
        let plan = build_plan(&version, &index, &ctx("windows", "x86_64"), &dir).unwrap();
        let natives: Vec<_> = plan
            .steps
            .iter()
            .filter_map(|s| match s {
                Step::Native {
                    sha1,
                    out_dir,
                    filter,
                    ..
                } => Some((sha1.clone(), out_dir.clone(), filter.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(natives.len(), 1);
        assert_eq!(
            natives[0].0.as_deref(),
            Some("1234567890abcdef1234567890abcdef12345678")
        );
        assert_eq!(
            natives[0].1,
            dir.join("natives")
                .join("1234567890abcdef1234567890abcdef12345678")
        );
        assert_eq!(
            natives[0].2,
            NativeFileFilter::Exact("liblwjgl.dll".to_string())
        );
    }

    #[test]
    fn build_plan_rule_excluded_library_has_no_natives_step() {
        // A library with natives but rules restricting it to osx must not
        // produce a natives step on windows (or a jar step either).
        let mut version = fixture_version();
        version.libraries.push(
            serde_json::from_value(json!({
                "name": "com.example:osx-natives:1.0",
                "natives": {"osx": "libx.dylib"},
                "rules": [{"action": "allow", "os": {"name": "osx"}}],
                "downloads": {"classifiers": {"natives-macos": {"path": "c/e/osx-natives/1.0/osx-natives-1.0-natives-macos.jar", "url": "u", "sha1": "s"}}}
            }))
            .unwrap(),
        );
        let index = fixture_asset_index();
        let dir = std::env::temp_dir().join("mc-manager-plan-test-native-rules");

        let plan = build_plan(&version, &index, &ctx("windows", "x86_64"), &dir).unwrap();
        assert!(!plan.steps.iter().any(|s| matches!(
            s,
            Step::Native { library_name, .. } if library_name == "com.example:osx-natives:1.0"
        )));
        assert!(!plan.steps.iter().any(|s| matches!(
            s,
            Step::Library { library_name, .. } if library_name == "com.example:osx-natives:1.0"
        )));

        let plan = build_plan(&version, &index, &ctx("osx", "x86_64"), &dir).unwrap();
        assert!(plan.steps.iter().any(|s| matches!(
            s,
            Step::Native { library_name, filter, .. }
                if library_name == "com.example:osx-natives:1.0"
                    && filter == &NativeFileFilter::Exact("libx.dylib".to_string())
        )));
    }

    #[test]
    fn only_missing_files_need_disk_space() {
        let (version, index) = (fixture_version(), fixture_asset_index());
        let dir = std::env::temp_dir().join(format!("mc-manager-missing-{}", std::process::id()));
        let plan = build_plan(&version, &index, &ctx("linux", "x86_64"), &dir).unwrap();
        let jar = version.downloads.client.as_ref().unwrap().size.unwrap();
        let all = missing_bytes(&plan, &version, &index);
        assert!(all > jar, "the assets count too");

        std::fs::create_dir_all(plan.client_jar.parent().unwrap()).unwrap();
        std::fs::write(&plan.client_jar, "jar").unwrap();
        assert_eq!(missing_bytes(&plan, &version, &index), all - jar);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- progress / cancellation helpers ------------------------------------------------

    #[test]
    fn cancel_token_starts_uncancelled() {
        let token = new_cancel_token();
        assert!(!token.load(Ordering::Relaxed));
        token.store(true, Ordering::Relaxed);
        assert!(token.load(Ordering::Relaxed));
    }

    #[test]
    fn rule_context_current_sane() {
        let ctx = RuleContext::current();
        assert!(
            matches!(ctx.os_name.as_str(), "windows" | "osx" | "linux"),
            "unexpected os_name: {}",
            ctx.os_name
        );
        assert!(!ctx.os_arch.is_empty());
        assert!(ctx.features.is_empty());
    }

    // -- install(): download once, then skip verified files -------------------

    /// sha1 hex of `bytes` (the fake Mojang docs must carry the real hash of
    /// the bytes they serve, since every download is sha1-verified).
    fn sha1_hex_of(bytes: &[u8]) -> String {
        use sha1::Digest;
        let mut hasher = sha1::Sha1::new();
        hasher.update(bytes);
        hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn bind_loopback() -> (std::net::TcpListener, std::net::SocketAddr) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        (listener, addr)
    }

    /// Serve fixed bytes per request path on loopback, counting every
    /// request (and remembering the paths) so tests can assert on the
    /// network traffic of each install() call.
    fn spawn_serving(
        listener: std::net::TcpListener,
        docs: std::collections::BTreeMap<String, Vec<u8>>,
    ) -> (
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let paths = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (requests_c, paths_c) = (Arc::clone(&requests), Arc::clone(&paths));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
                let mut head = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    match stream.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            head.extend_from_slice(&chunk[..n]);
                            if head.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let text = String::from_utf8_lossy(&head);
                let path = text.split_whitespace().nth(1).unwrap_or_default();
                requests_c.fetch_add(1, Ordering::SeqCst);
                paths_c.lock().unwrap().push(path.to_string());
                let (status, body) = match docs.get(path) {
                    Some(body) => ("200 OK", body.clone()),
                    None => ("404 Not Found", b"not found".to_vec()),
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        });
        (requests, paths)
    }

    /// Full hermetic `install()` against a local fake Mojang API:
    /// the first call downloads every file (client jar, a data-driven
    /// library artifact, a maven-base library, one asset object); the
    /// second call is a no-op network-wise (everything verified); and a
    /// corrupted file is refetched in isolation on the third call.
    #[tokio::test]
    async fn install_downloads_files_and_skips_verified_on_rerun() {
        let (listener, addr) = bind_loopback();
        let base = format!("http://{addr}");

        let client_bytes = b"fake-client-jar-bytes";
        let lib_bytes = b"fake-library-artifact-bytes";
        let plain_bytes = b"fake-plain-maven-artifact-bytes";
        let asset_bytes = b"fake-asset-object-bytes";
        let client_sha1 = sha1_hex_of(client_bytes);
        let lib_sha1 = sha1_hex_of(lib_bytes);
        let asset_sha1 = sha1_hex_of(asset_bytes);

        let version_doc = json!({
            "id": "0.0.1-fake",
            "type": "release",
            "releaseTime": "2020-01-01T00:00:00Z",
            "time": "2020-01-01T00:00:00Z",
            "assets": "1",
            "assetIndex": {
                "id": "1",
                "sha1": "1111111111111111111111111111111111111111",
                "size": 64,
                "url": format!("{base}/asset_index.json")
            },
            "mainClass": "fake.Main",
            "javaVersion": { "majorVersion": 8 },
            "downloads": {
                "client": {
                    "url": format!("{base}/client.jar"),
                    "sha1": client_sha1,
                    "size": client_bytes.len()
                }
            },
            "libraries": [
                {
                    "name": "com.example:lib:1.0",
                    "downloads": { "artifact": {
                        "path": "com/example/lib/1.0/lib-1.0.jar",
                        "url": format!("{base}/com/example/lib/1.0/lib-1.0.jar"),
                        "sha1": lib_sha1,
                        "size": lib_bytes.len()
                    } }
                },
                { "name": "com.example:plain:2.0" }
            ],
            "arguments": { "game": ["--fake"], "jvm": [] }
        });
        let index_doc = json!({
            "map_to_resources": false,
            "objects": {
                "textures/fake/pixel.png": { "hash": asset_sha1, "size": asset_bytes.len() }
            }
        });
        let manifest_doc = json!({
            "latest": { "release": "0.0.1-fake", "snapshot": "0.0.1-fake" },
            "versions": [{
                "id": "0.0.1-fake",
                "type": "release",
                "url": format!("{base}/version.json"),
                "sha1": "2222222222222222222222222222222222222222",
                "releaseTime": "2020-01-01T00:00:00Z",
                "time": "2020-01-01T00:00:00Z"
            }]
        });

        let mut docs: std::collections::BTreeMap<String, Vec<u8>> =
            std::collections::BTreeMap::new();
        docs.insert(
            "/mc/game/version_manifest_v2.json".to_string(),
            serde_json::to_vec(&manifest_doc).unwrap(),
        );
        docs.insert(
            "/version.json".to_string(),
            serde_json::to_vec(&version_doc).unwrap(),
        );
        docs.insert(
            "/asset_index.json".to_string(),
            serde_json::to_vec(&index_doc).unwrap(),
        );
        docs.insert("/client.jar".to_string(), client_bytes.to_vec());
        docs.insert(
            "/com/example/lib/1.0/lib-1.0.jar".to_string(),
            lib_bytes.to_vec(),
        );
        docs.insert(
            "/com/example/plain/2.0/plain-2.0.jar".to_string(),
            plain_bytes.to_vec(),
        );
        docs.insert(
            format!("/{}/{}", &asset_sha1[..2], asset_sha1),
            asset_bytes.to_vec(),
        );
        let (requests, paths) = spawn_serving(listener, docs);

        let dir = std::env::temp_dir().join(format!(
            "mc-manager-install-skip-{}-{}",
            std::process::id(),
            &asset_sha1[..8]
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let installer = ClientInstaller::new(MojangClient::new(&dir).with_api_base(&base));
        let mut options = InstallOptions::default();

        // -- first install: everything is fetched ------------------------
        let result = installer
            .install("0.0.1-fake", &mut options)
            .await
            .expect("first install should succeed");
        assert_eq!(result.java_required, 8);
        assert_eq!(std::fs::read(&result.client_jar).unwrap(), client_bytes);
        let lib_path = dir
            .join(mojang::LIBRARIES_DIR)
            .join("com/example/lib/1.0/lib-1.0.jar");
        assert_eq!(std::fs::read(&lib_path).unwrap(), lib_bytes);
        // No downloads.artifact -> the maven path under the (redirected)
        // maven base is used.
        let plain_path = dir
            .join(mojang::LIBRARIES_DIR)
            .join("com/example/plain/2.0/plain-2.0.jar");
        assert_eq!(std::fs::read(&plain_path).unwrap(), plain_bytes);
        let asset_path = dir
            .join(mojang::ASSETS_DIR)
            .join("objects")
            .join(&asset_sha1[..2])
            .join(&asset_sha1);
        assert_eq!(std::fs::read(&asset_path).unwrap(), asset_bytes);
        let first_requests = requests.load(Ordering::SeqCst);
        assert!(
            first_requests >= 7,
            "expected manifest + version + index + 4 files, got {first_requests}: {:?}",
            paths.lock().unwrap().clone()
        );

        // -- second install: all files verified -> zero network ----------
        let before = requests.load(Ordering::SeqCst);
        let mtimes = |p: &Path| -> std::time::SystemTime {
            std::fs::metadata(p).unwrap().modified().unwrap()
        };
        let lib_mtime = mtimes(&lib_path);
        let plain_mtime = mtimes(&plain_path);
        let asset_mtime = mtimes(&asset_path);
        installer
            .install("0.0.1-fake", &mut options)
            .await
            .expect("second install should succeed");
        assert_eq!(
            requests.load(Ordering::SeqCst),
            before,
            "second install must not touch the network; all requests: {:?}",
            paths.lock().unwrap().clone()
        );
        assert_eq!(
            mtimes(&lib_path),
            lib_mtime,
            "verified files stay untouched"
        );
        assert_eq!(mtimes(&plain_path), plain_mtime);
        assert_eq!(mtimes(&asset_path), asset_mtime);

        // -- third install after corruption: only that file refetches ----
        std::fs::write(&asset_path, b"corrupted").unwrap();
        installer
            .install("0.0.1-fake", &mut options)
            .await
            .expect("third install should succeed");
        assert_eq!(
            std::fs::read(&asset_path).unwrap(),
            asset_bytes,
            "the corrupt asset is replaced with the verified bytes"
        );
        assert_eq!(
            requests.load(Ordering::SeqCst),
            before + 1,
            "only the corrupt file is refetched; all requests: {:?}",
            paths.lock().unwrap().clone()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
