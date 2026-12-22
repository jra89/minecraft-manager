//! Dedicated server file download and provisioning.
//!
//! Storage layout (all under the MCManager data dir):
//!
//! ```text
//! servers/{version}/server.jar        ← shared store: one jar per Minecraft version
//! installations/{name}/server/
//! ├── server.jar                      ← copy of the shared jar (what gets run)
//! ├── server.properties               ← mc-managed options (written when absent)
//! └── …                               ← the server's world, libraries, logs, …
//! ```
//!
//! Modern Minecraft versions (1.13+) ship an *auto-installer* jar: the
//! first `java -jar server.jar` self-extracts the real server, libraries
//! and version file into its own directory. We store the installer as-is —
//! the extraction happens on first run, which is exactly what Mojang
//! intends.
//!
//! Provisioning is deliberately boring and idempotent:
//!
//! 1. Ensure `servers/{version}/server.jar` exists (download + sha1
//!    verification via [`MojangClient`], skipped when already present).
//! 2. Copy it into the installation's `server/` directory (a plain copy,
//!    not a symlink — Windows friendliness).
//! 3. Write a minimal default `server.properties` when absent.
//!
//! Modded installations get their loader's server (see [`super::loader`]), plus a copy of the installation's mods in
//! `server/mods/`. User overrides are layered on top of the default file by
//! later features — this module never rewrites an existing
//! `server.properties`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use thiserror::Error;

use super::disk_space;
use crate::core::java::{self, JavaError, JavaManager};
use crate::core::loader::{self, Loader, LoaderError, Loaders};
use crate::core::mojang::{self, MojangClient};
use crate::model::installation::{Installation, SERVER_SUBDIR};

/// `data/servers/` — shared store for per-version server jars.
pub const SERVERS_DIR: &str = "servers";
/// File name of the server jar (shared store and installation alike).
pub const SERVER_JAR: &str = "server.jar";
/// File name of the managed server properties file.
pub const SERVER_PROPERTIES: &str = "server.properties";

/// Default port when the installation's `ServerConfig` has none set.
pub const DEFAULT_SERVER_PORT: u16 = 25565;
/// Default world folder name.
pub const DEFAULT_LEVEL_NAME: &str = "world";
/// Default player cap.
pub const DEFAULT_MAX_PLAYERS: u16 = 10;
/// Default MOTD.
pub const DEFAULT_MOTD: &str = "Minecraft Manager Server";

/// Errors produced while fetching or provisioning server files.
#[derive(Debug, Error)]
pub enum ServerFilesError {
    /// The version id is not in the version manifest (no JSON to work from).
    #[error("Minecraft version '{0}' was not found in the version manifest")]
    VersionNotFound(String),

    /// The version JSON exists but declares no dedicated server artifact
    /// (very old releases have no `downloads.server`).
    #[error("Minecraft {version} has no dedicated server download in its version JSON")]
    NoServerDownload { version: String },

    /// The downloaded jar's sha1 did not match the version JSON.
    #[error("sha1 mismatch for the {version} server jar: expected {expected}, got {actual}")]
    Sha1Mismatch {
        version: String,
        expected: String,
        actual: String,
    },

    /// A network failure while downloading the server jar.
    #[error("failed to download the {version} server jar: {reason}")]
    Download { version: String, reason: String },

    /// The Java runtime the loader's installer needs is not available.
    #[error("java: {0}")]
    Java(#[from] JavaError),

    /// The mod loader's server could not be installed.
    #[error("mod loader: {0}")]
    Loader(#[from] LoaderError),

    /// Local filesystem failure (creating dirs, copying, writing files).
    #[error("I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Convenience result type for this module.
pub type Result<T> = std::result::Result<T, ServerFilesError>;

/// Map a [`MojangError`] onto the server-files error space, adding the
/// Minecraft version for context where the source error lacks it.
fn wrap_mojang(error: mojang::MojangError, version: &str) -> ServerFilesError {
    match error {
        mojang::MojangError::VersionNotFound(version) => ServerFilesError::VersionNotFound(version),
        mojang::MojangError::Sha1Mismatch {
            expected, actual, ..
        } => ServerFilesError::Sha1Mismatch {
            version: version.to_string(),
            expected,
            actual,
        },
        mojang::MojangError::Io { path, source } => ServerFilesError::Io { path, source },
        other => ServerFilesError::Download {
            version: version.to_string(),
            reason: other.to_string(),
        },
    }
}

// ---------------------------------------------------------------------------
// Path helpers
// ---------------------------------------------------------------------------

/// `data/servers/{version}` — shared store directory for one Minecraft version.
pub fn shared_server_dir(data_dir: &Path, version: &str) -> PathBuf {
    data_dir.join(SERVERS_DIR).join(version)
}

/// `data/servers/{version}/server.jar` — the shared server jar.
pub fn shared_server_jar(data_dir: &Path, version: &str) -> PathBuf {
    shared_server_dir(data_dir, version).join(SERVER_JAR)
}

/// `data/installations/{name}/server` — the installation's server directory.
pub fn installation_server_dir(data_dir: &Path, installation: &Installation) -> PathBuf {
    installation.dir(data_dir).join(SERVER_SUBDIR)
}

/// True when `path` is an existing, non-empty file.
fn is_nonempty_file(path: &Path) -> bool {
    path.is_file() && path.metadata().map(|meta| meta.len() > 0).unwrap_or(false)
}

// ---------------------------------------------------------------------------
// server.properties
// ---------------------------------------------------------------------------

/// The port mc-manager should use for this installation.
///
/// Reads `server-port` from [`crate::model::ServerConfig`] (with a legacy
/// `port` key for manifests written before the rename) and falls back to
/// [`DEFAULT_SERVER_PORT`] when absent or not a valid u16.
pub fn configured_port(installation: &Installation) -> u16 {
    installation
        .server
        .properties
        .get("server-port")
        .or_else(|| installation.server.properties.get("port"))
        .and_then(|value| value.trim().parse::<u16>().ok())
        .unwrap_or(DEFAULT_SERVER_PORT)
}

/// The default `server.properties` text: only the options managed by
/// mc-manager, everything else falls back to the vanilla defaults.
pub fn default_server_properties(port: u16) -> String {
    format!(
        "# server.properties — created by mc-manager\n\
         # Only the options managed by mc-manager are listed here; everything\n\
         # else falls back to the vanilla defaults.\n\
         server-port={port}\n\
         level-name={DEFAULT_LEVEL_NAME}\n\
         max-players={DEFAULT_MAX_PLAYERS}\n\
         motd={DEFAULT_MOTD}\n"
    )
}

/// Write a default [`SERVER_PROPERTIES`] file into `server_dir` **when absent**.
///
/// An existing file is always left untouched (the user may have edited it);
/// only its absence triggers the default. Returns `true` when a file was
/// written, `false` when one already existed. The write is atomic
/// (temp file + rename) so a crash can never leave a truncated file behind.
pub fn ensure_default_server_properties(
    server_dir: &Path,
    installation: &Installation,
) -> std::io::Result<bool> {
    let path = server_dir.join(SERVER_PROPERTIES);
    if path.exists() {
        return Ok(false);
    }
    std::fs::create_dir_all(server_dir)?;
    let text = default_server_properties(configured_port(installation));
    let tmp = server_dir.join(format!("{SERVER_PROPERTIES}.tmp.{}", std::process::id()));
    std::fs::write(&tmp, text)?;
    if let Err(err) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(true)
}

// ---------------------------------------------------------------------------
// Shared store download
// ---------------------------------------------------------------------------

/// Ensure the server jar for `version` is in the shared store
/// (`data/servers/{version}/server.jar`) and return its path.
///
/// Skips the network entirely when the file is already present and
/// non-empty (idempotent, and safe offline). Otherwise fetches the version
/// JSON (cached under `mojang-cache/`) and downloads
/// `downloads.server.url`, verifying its sha1 against the version JSON
/// before it is renamed into place.
pub async fn ensure_server_jar(data_dir: &Path, version: &str) -> Result<PathBuf> {
    let dest = shared_server_jar(data_dir, version);
    if is_nonempty_file(&dest) {
        tracing::debug!(version, path = %dest.display(), "server jar already in shared store");
        return Ok(dest);
    }

    let client = MojangClient::new(data_dir);
    let manifest = client
        .version(version, false)
        .await
        .map_err(|e| wrap_mojang(e, version))?;
    let server =
        manifest
            .downloads
            .server
            .as_ref()
            .ok_or_else(|| ServerFilesError::NoServerDownload {
                version: version.to_string(),
            })?;

    client
        .download_with_sha1(&server.url, &dest, Some(&server.sha1))
        .await
        .map_err(|e| wrap_mojang(e, version))?;
    Ok(dest)
}

/// Remove the installation's local `server/server.jar` (after its
/// Minecraft version changed): [`provision_server`] never overwrites an
/// existing jar, so the old version's copy would keep running otherwise.
/// Worlds, `server.properties` and everything else stay. A missing jar is
/// not an error.
pub fn forget_server_jar(data_dir: &Path, installation: &Installation) -> Result<()> {
    let server_dir = installation_server_dir(data_dir, installation);
    loader::forget_server(&server_dir).map_err(|source| ServerFilesError::Io {
        path: server_dir.clone(),
        source,
    })?;
    let jar = server_dir.join(SERVER_JAR);
    match std::fs::remove_file(&jar) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(ServerFilesError::Io { path: jar, source }),
    }
}

// ---------------------------------------------------------------------------
// Provisioning + status
// ---------------------------------------------------------------------------

/// The dedicated-server readiness of one installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerStatus {
    /// The installation has no dedicated server, or its `server/`
    /// directory does not hold a `server.jar` yet.
    NotProvisioned,
    /// The server is in place and ready to run: `server/server.jar`, or
    /// the loader's argument file for a modded server.
    Ready { jar_path: PathBuf },
}

/// Cheap, synchronous view of the installation's local server state
/// (never touches the network or the shared store).
pub fn server_status(data_dir: &Path, installation: &Installation) -> ServerStatus {
    if !installation.server.enabled {
        return ServerStatus::NotProvisioned;
    }
    let server_dir = installation_server_dir(data_dir, installation);
    if installation.active_loader().is_some() {
        return match loader::installed_server(&server_dir, installation) {
            Some(jar_path) => ServerStatus::Ready { jar_path },
            None => ServerStatus::NotProvisioned,
        };
    }
    let jar_path = server_dir.join(SERVER_JAR);
    if is_nonempty_file(&jar_path) {
        ServerStatus::Ready { jar_path }
    } else {
        ServerStatus::NotProvisioned
    }
}

/// Provision the dedicated server for an installation.
///
/// When `server.enabled`:
/// 1. Ensure the version's jar is in the shared store
///    ([`ensure_server_jar`]).
/// 2. Create `data/installations/{name}/server/` and copy the shared jar
///    into it as `server.jar` (a plain file copy, not a symlink, for
///    Windows friendliness).
/// 3. Write a default `server.properties` when absent.
///
/// Returns [`ServerStatus::Ready`] with the local jar path. For
/// installations without a server this is a no-op returning
/// [`ServerStatus::NotProvisioned`]. The whole operation is idempotent:
/// existing files are never re-downloaded or overwritten.
pub async fn provision_server(
    data_dir: &Path,
    installation: &Installation,
) -> Result<ServerStatus> {
    if !installation.server.enabled {
        return Ok(ServerStatus::NotProvisioned);
    }

    let server_dir = installation_server_dir(data_dir, installation);
    std::fs::create_dir_all(&server_dir).map_err(|source| ServerFilesError::Io {
        path: server_dir.clone(),
        source,
    })?;

    let jar_path = if installation.active_loader().is_some() {
        provision_modded(data_dir, installation, &server_dir).await?
    } else {
        provision_vanilla(data_dir, installation, &server_dir).await?
    };

    ensure_default_server_properties(&server_dir, installation).map_err(|source| {
        ServerFilesError::Io {
            path: server_dir.join(SERVER_PROPERTIES),
            source,
        }
    })?;

    Ok(ServerStatus::Ready { jar_path })
}

async fn provision_modded(
    data_dir: &Path,
    installation: &Installation,
    server_dir: &Path,
) -> Result<PathBuf> {
    if let Some(args) = loader::installed_server(server_dir, installation) {
        return Ok(args);
    }
    let version = &installation.mc_version;
    let manifest = MojangClient::new(data_dir)
        .version(version, false)
        .await
        .map_err(|e| wrap_mojang(e, version))?;
    let java = JavaManager::new(data_dir)
        .find_java(java::required_major_for(&manifest.java_version))
        .await?;
    if installation.active_loader() == Some(Loader::Fabric.id()) {
        provision_vanilla(data_dir, installation, server_dir).await?;
    }
    Ok(Loaders::new(data_dir)
        .ensure_server(installation, &java, server_dir)
        .await?)
}

async fn provision_vanilla(
    data_dir: &Path,
    installation: &Installation,
    server_dir: &Path,
) -> Result<PathBuf> {
    let shared = ensure_server_jar(data_dir, &installation.mc_version).await?;
    let jar_path = server_dir.join(SERVER_JAR);
    if !is_nonempty_file(&jar_path) {
        let copied = std::fs::metadata(&shared)
            .and_then(|jar| disk_space::ensure(&jar_path, jar.len()))
            .and_then(|()| std::fs::copy(&shared, &jar_path));
        copied.map_err(|source| ServerFilesError::Io {
            path: jar_path.clone(),
            source,
        })?;
        tracing::info!(
            installation = %installation.name,
            version = %installation.mc_version,
            "copied shared server jar into installation"
        );
    }
    Ok(jar_path)
}

// ---------------------------------------------------------------------------
// Server mods
// ---------------------------------------------------------------------------

/// Names the files [`sync_server_mods`] copied, so it never removes mods the
/// user put into `server/mods/` themselves.
const SYNCED_MODS_FILE: &str = ".mc-manager-mods.json";

/// Make `server/mods/` follow the installation's mod list: copy new and
/// changed jars, and remove earlier copies of mods that are gone. Returns
/// the mods whose jar is missing.
pub fn sync_server_mods(
    data_dir: &Path,
    installation: &Installation,
) -> std::io::Result<Vec<String>> {
    let source_dir = installation.dir(data_dir).join("mods");
    let server_dir = installation_server_dir(data_dir, installation);
    let target_dir = server_dir.join("mods");
    let record = server_dir.join(SYNCED_MODS_FILE);
    let previous: BTreeSet<String> = match std::fs::read_to_string(&record) {
        Ok(text) => serde_json::from_str(&text)?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => BTreeSet::new(),
        Err(err) => return Err(err),
    };

    std::fs::create_dir_all(&target_dir)?;
    let mut missing = Vec::new();
    let mut copies = Vec::new();
    for entry in &installation.mods {
        let source = source_dir.join(&entry.file);
        if !is_plain_file_name(&entry.file) || !source.is_file() {
            missing.push(entry.project_name.clone());
        } else if previous.contains(&entry.file) || !target_dir.join(&entry.file).exists() {
            copies.push((source, entry.file.clone()));
        }
    }
    let current: BTreeSet<String> = copies.iter().map(|(_, file)| file.clone()).collect();

    // Recorded before copying: after a crash, every copy is still known.
    let known: BTreeSet<&String> = previous.union(&current).collect();
    write_synced_mods(&record, &known)?;
    let changed = copies
        .iter()
        .map(|(source, file)| (source, file, target_dir.join(file)))
        .filter(|(source, _, target)| !same_size_and_not_older(source, target));
    for (source, file, target) in changed {
        disk_space::ensure(&target_dir, source.metadata()?.len())?;
        let part = target_dir.join(format!("{file}.part"));
        std::fs::copy(source, &part)?;
        std::fs::rename(&part, &target)?;
    }
    for file in previous.difference(&current) {
        if is_plain_file_name(file) {
            match std::fs::remove_file(target_dir.join(file)) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err),
                _ => {}
            }
        }
    }
    write_synced_mods(&record, &current.iter().collect())?;
    Ok(missing)
}

fn write_synced_mods(record: &Path, files: &BTreeSet<&String>) -> std::io::Result<()> {
    let part = record.with_extension("part");
    std::fs::write(&part, serde_json::to_string(files)?)?;
    std::fs::rename(&part, record)
}

/// Manifests can come from imports; a name with a path must not escape.
fn is_plain_file_name(name: &str) -> bool {
    Path::new(name).file_name() == Some(std::ffi::OsStr::new(name))
}

fn same_size_and_not_older(source: &Path, copy: &Path) -> bool {
    let (Ok(source), Ok(copy)) = (source.metadata(), copy.metadata()) else {
        return false;
    };
    source.len() == copy.len()
        && matches!((source.modified(), copy.modified()), (Ok(s), Ok(c)) if c >= s)
}

// ---------------------------------------------------------------------------
// Tests (offline; fake jars, cached Mojang JSON)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_mods_follow_the_manifest_and_keep_the_users_own() {
        use crate::model::installation::{create_installation, ModEntry, ModSource};
        let dir = std::env::temp_dir().join(format!("mc-manager-srvmods-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut inst = create_installation(&dir, "Srv", "1.21.1", true).unwrap();
        let mods = inst.dir(&dir).join("mods");
        let server_mods = installation_server_dir(&dir, &inst).join("mods");
        std::fs::create_dir_all(&server_mods).unwrap();
        let entry = |file: &str| ModEntry {
            source: ModSource::Modrinth { slug: file.into() },
            project_name: file.to_string(),
            version_number: "1".into(),
            file: file.to_string(),
            dependencies: Vec::new(),
            added_at: 0,
        };
        let names = || {
            let mut names: Vec<String> = std::fs::read_dir(&server_mods)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        for file in ["a.jar", "b.jar", "mine.jar"] {
            std::fs::write(mods.join(file), "new").unwrap();
        }
        std::fs::write(server_mods.join("mine.jar"), "user's own").unwrap();
        inst.mods = vec![
            entry("a.jar"),
            entry("b.jar"),
            entry("mine.jar"),
            entry("gone.jar"),
            entry("../escape.jar"),
        ];
        let missing = sync_server_mods(&dir, &inst).unwrap();
        assert_eq!(missing, ["gone.jar", "../escape.jar"]);
        assert_eq!(names(), ["a.jar", "b.jar", "mine.jar"]);

        // An update is copied; a removed mod goes; the user's file stays.
        std::fs::write(mods.join("a.jar"), "newer build").unwrap();
        inst.mods = vec![entry("a.jar")];
        assert!(sync_server_mods(&dir, &inst).unwrap().is_empty());
        assert_eq!(names(), ["a.jar", "mine.jar"]);
        let read = |file| std::fs::read_to_string(server_mods.join(file)).unwrap();
        assert_eq!(read("a.jar"), "newer build");
        assert_eq!(read("mine.jar"), "user's own");
        let _ = std::fs::remove_dir_all(&dir);
    }
    use crate::model::installation;

    const FAKE_JAR: &[u8] = b"fake-server-jar-bytes";

    fn temp_dir(name: &str) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mc-manager-server-files-{name}-{n}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn seed_shared_jar(data_dir: &Path, version: &str, bytes: &[u8]) -> PathBuf {
        let jar = shared_server_jar(data_dir, version);
        std::fs::create_dir_all(jar.parent().unwrap()).unwrap();
        std::fs::write(&jar, bytes).unwrap();
        jar
    }

    /// Manifest cache containing only `1.21.11`, so any other version id
    /// fails with `VersionNotFound` without touching the network.
    fn seed_manifest_cache(data_dir: &Path, extra_versions: &[&str]) {
        let versions = std::iter::once(serde_json::json!({
            "id": "1.21.11", "type": "release",
            "url": "https://piston-meta.mojang.com/v1/packages/deadbeef/1.21.11.json",
            "sha1": "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
            "releaseTime": "2025-12-09T12:23:30+00:00",
            "time": "2025-12-09T12:23:30+00:00"
        }))
        .chain(extra_versions.iter().map(|id| {
            serde_json::json!({
                "id": id, "type": "release",
                "url": format!("https://example.invalid/{id}.json"),
                "sha1": "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
                "releaseTime": "2025-01-01T00:00:00+00:00",
                "time": "2025-01-01T00:00:00+00:00"
            })
        }))
        .collect::<Vec<_>>();
        let manifest = serde_json::json!({
            "latest": {"release": "1.21.11", "snapshot": "1.21.11"},
            "versions": versions
        });
        let cache = data_dir.join(mojang::CACHE_DIR);
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("version_manifest_v2.json"), manifest.to_string()).unwrap();
    }

    // -- pure helpers ---------------------------------------------------------

    #[test]
    fn default_server_properties_lists_only_managed_options() {
        let text = default_server_properties(27015);
        assert!(text.contains("server-port=27015\n"), "{text}");
        assert!(text.contains("level-name=world\n"), "{text}");
        assert!(text.contains("max-players=10\n"), "{text}");
        assert!(text.contains("motd=Minecraft Manager Server\n"), "{text}");
        // Nothing but the four managed options (plus comments).
        let keys: Vec<&str> = text
            .lines()
            .filter(|line| !line.trim_start().starts_with('#'))
            .map(|line| line.split('=').next().unwrap())
            .collect();
        assert_eq!(keys, ["server-port", "level-name", "max-players", "motd"]);
    }

    #[test]
    fn configured_port_prefers_server_port_and_falls_back() {
        let base = || installation::Installation::new("p", "1.21.11", true);

        let mut inst = base();
        assert_eq!(configured_port(&inst), DEFAULT_SERVER_PORT);

        inst.server.properties.insert("port".into(), "27015".into());
        assert_eq!(configured_port(&inst), 27015);

        inst.server
            .properties
            .insert("server-port".into(), "27100".into());
        assert_eq!(
            configured_port(&inst),
            27100,
            "server-port wins over legacy port"
        );

        let mut bad = base();
        bad.server
            .properties
            .insert("server-port".into(), "not-a-port".into());
        assert_eq!(configured_port(&bad), DEFAULT_SERVER_PORT);

        let mut oob = base();
        oob.server
            .properties
            .insert("server-port".into(), "99999".into());
        assert_eq!(
            configured_port(&oob),
            DEFAULT_SERVER_PORT,
            "out-of-range falls back"
        );

        let mut blank = base();
        blank
            .server
            .properties
            .insert("server-port".into(), "  27016  ".into());
        assert_eq!(
            configured_port(&blank),
            27016,
            "surrounding whitespace is trimmed"
        );
    }

    #[test]
    fn ensure_default_properties_writes_only_when_absent() {
        let dir = temp_dir("props");
        let server_dir = dir.join("server");
        let mut inst = installation::Installation::new("p", "1.21.11", true);
        inst.server
            .properties
            .insert("server-port".into(), "27015".into());

        assert!(!server_dir.join(SERVER_PROPERTIES).exists());
        assert!(ensure_default_server_properties(&server_dir, &inst).unwrap());
        let written = std::fs::read_to_string(server_dir.join(SERVER_PROPERTIES)).unwrap();
        assert!(written.contains("server-port=27015"), "{written}");

        // A user-edited file is never rewritten.
        let user_text = "server-port=1\n# mine\n";
        std::fs::write(server_dir.join(SERVER_PROPERTIES), user_text).unwrap();
        assert!(!ensure_default_server_properties(&server_dir, &inst).unwrap());
        assert_eq!(
            std::fs::read_to_string(server_dir.join(SERVER_PROPERTIES)).unwrap(),
            user_text
        );
        // No temp litter left behind.
        let leftovers: Vec<_> = std::fs::read_dir(&server_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- provisioning ---------------------------------------------------------

    #[tokio::test]
    async fn provision_copies_shared_jar_and_writes_defaults() {
        let data_dir = temp_dir("provision");
        installation::create_installation(&data_dir, "Srv", "1.21.11", true).unwrap();
        let inst = installation::load_installation(&data_dir, "Srv").unwrap();
        let shared = seed_shared_jar(&data_dir, "1.21.11", FAKE_JAR);

        let status = provision_server(&data_dir, &inst).await.unwrap();
        match status {
            ServerStatus::Ready { jar_path } => {
                assert_eq!(
                    jar_path,
                    data_dir
                        .join("installations")
                        .join("Srv")
                        .join(SERVER_SUBDIR)
                        .join(SERVER_JAR)
                );
            }
            other => panic!("expected Ready, got {other:?}"),
        }

        // The copy is byte-identical and a real file (not a link to the store).
        let local = data_dir
            .join("installations")
            .join("Srv")
            .join(SERVER_SUBDIR)
            .join(SERVER_JAR);
        assert!(local.is_file());
        assert!(!local.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read(&local).unwrap(), FAKE_JAR);
        // The shared store is untouched.
        assert_eq!(std::fs::read(&shared).unwrap(), FAKE_JAR);

        // Default properties with the fallback port.
        let props =
            std::fs::read_to_string(local.parent().unwrap().join(SERVER_PROPERTIES)).unwrap();
        assert!(props.contains("server-port=25565"), "{props}");
        assert!(props.contains("level-name=world"), "{props}");
        assert!(props.contains("max-players=10"), "{props}");
        assert!(props.contains("motd=Minecraft Manager Server"), "{props}");

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    async fn provision_uses_server_port_from_config() {
        let data_dir = temp_dir("port-config");
        let mut inst =
            installation::create_installation(&data_dir, "Srv", "1.21.11", true).unwrap();
        inst.server
            .properties
            .insert("server-port".into(), "27015".into());
        installation::save_installation(&data_dir, &mut inst).unwrap();
        let inst = installation::load_installation(&data_dir, "Srv").unwrap();
        seed_shared_jar(&data_dir, "1.21.11", FAKE_JAR);

        let status = provision_server(&data_dir, &inst).await.unwrap();
        assert!(matches!(status, ServerStatus::Ready { .. }));
        let props = std::fs::read_to_string(
            installation_server_dir(&data_dir, &inst).join(SERVER_PROPERTIES),
        )
        .unwrap();
        assert!(props.contains("server-port=27015"), "{props}");

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    async fn provision_is_idempotent_on_second_call() {
        let data_dir = temp_dir("idempotent");
        installation::create_installation(&data_dir, "Srv", "1.21.11", true).unwrap();
        let inst = installation::load_installation(&data_dir, "Srv").unwrap();
        let shared = seed_shared_jar(&data_dir, "1.21.11", FAKE_JAR);

        let first = provision_server(&data_dir, &inst).await.unwrap();
        let local = match &first {
            ServerStatus::Ready { jar_path } => jar_path.clone(),
            other => panic!("expected Ready, got {other:?}"),
        };
        let props = local.parent().unwrap().join(SERVER_PROPERTIES);

        let jar_mtime = std::fs::metadata(&local).unwrap().modified().unwrap();
        let props_mtime = std::fs::metadata(&props).unwrap().modified().unwrap();
        let shared_mtime = std::fs::metadata(&shared).unwrap().modified().unwrap();

        // Second call: same result, nothing re-copied or rewritten.
        let second = provision_server(&data_dir, &inst).await.unwrap();
        assert_eq!(first, second);
        assert_eq!(
            std::fs::metadata(&local).unwrap().modified().unwrap(),
            jar_mtime
        );
        assert_eq!(
            std::fs::metadata(&props).unwrap().modified().unwrap(),
            props_mtime
        );
        assert_eq!(
            std::fs::metadata(&shared).unwrap().modified().unwrap(),
            shared_mtime
        );
        assert_eq!(std::fs::read(&local).unwrap(), FAKE_JAR);

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    async fn provision_disabled_server_is_a_noop() {
        let data_dir = temp_dir("disabled");
        installation::create_installation(&data_dir, "Plain", "1.21.11", false).unwrap();
        let inst = installation::load_installation(&data_dir, "Plain").unwrap();

        let status = provision_server(&data_dir, &inst).await.unwrap();
        assert_eq!(status, ServerStatus::NotProvisioned);
        // No server dir, no shared store, nothing at all.
        assert!(!inst.dir(&data_dir).join(SERVER_SUBDIR).exists());
        assert!(!data_dir.join(SERVERS_DIR).exists());

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    async fn provision_recovers_from_empty_local_jar() {
        let data_dir = temp_dir("empty-jar");
        installation::create_installation(&data_dir, "Srv", "1.21.11", true).unwrap();
        let inst = installation::load_installation(&data_dir, "Srv").unwrap();
        seed_shared_jar(&data_dir, "1.21.11", FAKE_JAR);

        // A zero-byte local jar (e.g. interrupted copy) is replaced.
        let server_dir = installation_server_dir(&data_dir, &inst);
        std::fs::create_dir_all(&server_dir).unwrap();
        std::fs::write(server_dir.join(SERVER_JAR), []).unwrap();
        assert_eq!(
            server_status(&data_dir, &inst),
            ServerStatus::NotProvisioned
        );

        let status = provision_server(&data_dir, &inst).await.unwrap();
        assert!(matches!(status, ServerStatus::Ready { .. }));
        assert_eq!(
            std::fs::read(server_dir.join(SERVER_JAR)).unwrap(),
            FAKE_JAR
        );

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    async fn version_switch_reprovisions_the_new_jar() {
        let data_dir = temp_dir("switch");
        installation::create_installation(&data_dir, "Srv", "1.21.11", true).unwrap();
        let inst = installation::load_installation(&data_dir, "Srv").unwrap();
        seed_shared_jar(&data_dir, "1.21.11", FAKE_JAR);
        seed_shared_jar(&data_dir, "1.20.1", b"older server jar");
        provision_server(&data_dir, &inst).await.unwrap();
        let server_dir = installation_server_dir(&data_dir, &inst);
        std::fs::write(server_dir.join("world.dat"), b"keep me").unwrap();

        let inst = installation::set_installation_version(&data_dir, "Srv", "1.20.1").unwrap();
        forget_server_jar(&data_dir, &inst).unwrap();
        assert_eq!(
            server_status(&data_dir, &inst),
            ServerStatus::NotProvisioned
        );
        // Forgetting twice (no jar) is fine.
        forget_server_jar(&data_dir, &inst).unwrap();

        provision_server(&data_dir, &inst).await.unwrap();
        assert_eq!(
            std::fs::read(server_dir.join(SERVER_JAR)).unwrap(),
            b"older server jar"
        );
        assert_eq!(
            std::fs::read(server_dir.join("world.dat")).unwrap(),
            b"keep me"
        );
        assert!(server_dir.join(SERVER_PROPERTIES).is_file());

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    // -- typed errors ---------------------------------------------------------

    #[tokio::test]
    async fn missing_version_json_returns_typed_error() {
        let data_dir = temp_dir("missing-version");
        seed_manifest_cache(&data_dir, &[]);
        installation::create_installation(&data_dir, "Srv", "0.0.1", true).unwrap();
        let inst = installation::load_installation(&data_dir, "Srv").unwrap();

        let err = provision_server(&data_dir, &inst).await.unwrap_err();
        assert!(
            matches!(err, ServerFilesError::VersionNotFound(ref v) if v == "0.0.1"),
            "got: {err}"
        );
        assert_eq!(
            err.to_string(),
            "Minecraft version '0.0.1' was not found in the version manifest"
        );

        // ensure_server_jar fails the same way, and nothing was written.
        let err = ensure_server_jar(&data_dir, "0.0.1").await.unwrap_err();
        assert!(
            matches!(err, ServerFilesError::VersionNotFound(ref v) if v == "0.0.1"),
            "got: {err}"
        );
        assert!(!data_dir.join(SERVERS_DIR).exists());

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    async fn version_json_without_server_download_returns_typed_error() {
        let data_dir = temp_dir("no-server-download");
        seed_manifest_cache(&data_dir, &["1.8.9"]);
        // Cached 1.8.9 JSON that declares no server artifact (offline-safe).
        let cache = data_dir.join(mojang::CACHE_DIR).join("versions");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(
            cache.join("1.8.9.json"),
            r#"{
                "id": "1.8.9",
                "type": "old_release",
                "releaseTime": "t",
                "time": "t",
                "assets": "13",
                "assetIndex": {"id": "13", "sha1": "s", "size": 1, "url": "u"},
                "mainClass": "net.minecraft.client.main.Main",
                "javaVersion": {"majorVersion": 8},
                "downloads": {}
            }"#,
        )
        .unwrap();

        let err = ensure_server_jar(&data_dir, "1.8.9").await.unwrap_err();
        assert!(
            matches!(err, ServerFilesError::NoServerDownload { ref version } if version == "1.8.9"),
            "got: {err}"
        );
        assert!(!data_dir.join(SERVERS_DIR).exists());

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    // -- status ---------------------------------------------------------------

    #[test]
    fn server_status_reflects_local_jar() {
        let data_dir = temp_dir("status");
        installation::create_installation(&data_dir, "Srv", "1.21.11", true).unwrap();
        let inst = installation::load_installation(&data_dir, "Srv").unwrap();

        // Enabled but nothing provisioned yet.
        assert_eq!(
            server_status(&data_dir, &inst),
            ServerStatus::NotProvisioned
        );

        let jar = installation_server_dir(&data_dir, &inst).join(SERVER_JAR);
        std::fs::create_dir_all(jar.parent().unwrap()).unwrap();
        std::fs::write(&jar, FAKE_JAR).unwrap();
        assert_eq!(
            server_status(&data_dir, &inst),
            ServerStatus::Ready {
                jar_path: jar.clone()
            }
        );

        // Disabled installations are never Ready, jar or not.
        installation::create_installation(&data_dir, "Plain", "1.21.11", false).unwrap();
        let plain = installation::load_installation(&data_dir, "Plain").unwrap();
        assert_eq!(
            server_status(&data_dir, &plain),
            ServerStatus::NotProvisioned
        );

        let _ = std::fs::remove_dir_all(&data_dir);
    }
}
