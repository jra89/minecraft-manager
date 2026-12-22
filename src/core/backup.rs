//! Installation configuration backups.
//!
//! A backup captures only the "necessary" files — the parts of an
//! installation that cannot be re-downloaded:
//!
//! - `mc-manager.json` — the manifest (mod/pack lists, server options),
//! - `config/` — game/server configuration files (recursively, if
//!   non-empty),
//! - `options.txt` — the client options, when present,
//! - `server/server.properties` — when the installation has a server.
//!
//! The large re-downloadable artifacts (Minecraft jars, mod and resource
//! pack files, worlds/saves, logs) are never copied.
//!
//! Each backup lands in `data/backups/{installation}/{stamp}/` where
//! `stamp` is a UTC timestamp like `20250115T143022Z` (a second backup in
//! the same second gets a `-2`, `-3`, ... suffix). Every backup directory
//! also carries a `backup.json` manifest:
//!
//! ```json
//! {
//!   "installation": "Hub",
//!   "created_at": "2025-01-15T14:30:22Z",
//!   "files": [{ "path": "mc-manager.json", "sha256": "…", "size": 123 }]
//! }
//! ```
//!
//! Retention: only the newest [`MAX_BACKUPS_PER_INSTALLATION`] (10)
//! backups per installation are kept; older ones are deleted after every
//! new backup ([`prune_backups`]).
//!
//! Automatic backups ([`maybe_auto_backup`], run in the background by
//! [`spawn_auto_backup`]) fire when an installation is created or its
//! manifest changes (mods, resource packs, server settings). They are
//! throttled to at most once per [`AUTO_BACKUP_THROTTLE`] (10 minutes)
//! per installation and only run while `backups.enabled` is set. The
//! throttle is anchored on the newest existing backup's timestamp (from
//! the directory name), so it survives restarts — and a manual backup
//! also resets the window, which is what keeps "backup storms" (e.g. a
//! wizard adding ten mods, each a manifest save) to a single backup.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use super::disk_space;
use crate::model::installation::{
    installation_dir, list_installations, load_installation, validate_name, MANIFEST_FILE,
};

/// File name of the per-backup manifest (`backup.json`).
pub const BACKUP_META_FILE: &str = "backup.json";
/// How many backups are kept per installation (older ones are pruned).
pub const MAX_BACKUPS_PER_INSTALLATION: usize = 10;
/// Minimum gap between two automatic backups of the same installation.
pub const AUTO_BACKUP_THROTTLE: Duration = Duration::from_secs(10 * 60);

/// Directory-name stamp format (`20250115T143022Z`, UTC).
const STAMP_FORMAT: &[time::format_description::FormatItem<'static>] =
    time::macros::format_description!("[year][month][day]T[hour][minute][second]Z");
/// The ISO-8601 format used for `created_at` in `backup.json`.
const ISO_FORMAT: &[time::format_description::FormatItem<'static>] =
    time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]Z");

/// `data/backups/` — the backup root.
pub fn backups_root(data_dir: &Path) -> PathBuf {
    data_dir.join("backups")
}

/// Errors produced by the backup service.
#[derive(Debug, Error)]
pub enum BackupError {
    #[error(transparent)]
    Installation(#[from] crate::model::installation::InstallationError),

    #[error(transparent)]
    Json(#[from] serde_json::Error),

    #[error(transparent)]
    Io(#[from] std::io::Error),

    /// `dir_name` is not a single, safe path component (traversal guard
    /// for [`delete_backup`]).
    #[error("invalid backup name {0:?}")]
    InvalidBackupName(String),

    /// The named backup directory does not exist.
    #[error("backup {0:?} not found")]
    BackupNotFound(String),
}

// ---------------------------------------------------------------------------
// Timestamps
// ---------------------------------------------------------------------------

/// `now` as (directory stamp, unix seconds) — `20250115T143022Z`, UTC.
pub fn backup_stamp_at(now: SystemTime) -> (String, i64) {
    let secs = now
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let stamp = time::OffsetDateTime::from_unix_timestamp(secs)
        .ok()
        .and_then(|dt| dt.format(STAMP_FORMAT).ok())
        .unwrap_or_else(|| "unknown-time".to_string());
    (stamp, secs)
}

/// `base/stamp`, or the first free `base/stamp-2`, `base/stamp-3`, ...
pub(crate) fn free_dir(base: &Path, stamp: &str) -> PathBuf {
    let mut dir = base.join(stamp);
    let mut n = 1u32;
    while dir.exists() {
        n += 1;
        dir = base.join(format!("{stamp}-{n}"));
    }
    dir
}

/// Parse a backup directory name (the stamp, optionally followed by a
/// `-2`, `-3`, ... same-second suffix) into its unix timestamp.
///
/// Returns `None` for anything that is not a well-formed stamp, so stray
/// directories in `data/backups/{installation}/` are ignored by the
/// listing and the retention logic.
pub fn parse_backup_stamp(dir_name: &str) -> Option<i64> {
    let stem = dir_name.split('-').next().unwrap_or(dir_name);
    if stem.len() != 16 {
        return None;
    }
    // YYYYMMDDTHHMMSSZ — validate the shape before parsing.
    let bytes = stem.as_bytes();
    if bytes[8] != b'T' || bytes[15] != b'Z' {
        return None;
    }
    for (i, c) in bytes.iter().enumerate() {
        if i != 8 && i != 15 && !c.is_ascii_digit() {
            return None;
        }
    }
    let comp = |range: std::ops::Range<usize>| -> Option<u8> { stem[range].parse().ok() };
    let year: i32 = stem[0..4].parse().ok()?;
    let date =
        time::Date::from_calendar_date(year, time::Month::try_from(comp(4..6)?).ok()?, comp(6..8)?)
            .ok()?;
    let time = time::Time::from_hms(comp(9..11)?, comp(11..13)?, comp(13..15)?).ok()?;
    Some(
        time::PrimitiveDateTime::new(date, time)
            .assume_utc()
            .unix_timestamp(),
    )
}

/// `secs` as the ISO-8601 UTC string used in `backup.json`.
fn iso_utc(secs: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp(secs)
        .ok()
        .and_then(|dt| dt.format(ISO_FORMAT).ok())
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string())
}

// ---------------------------------------------------------------------------
// Backup contents
// ---------------------------------------------------------------------------

/// One backed-up file (an entry of `backup.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupFile {
    /// Path relative to the backup directory (forward separators).
    pub path: String,
    /// Lowercase hex SHA-256 of the file contents.
    pub sha256: String,
    /// Size in bytes.
    pub size: u64,
}

/// The `backup.json` manifest of one backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupManifest {
    /// The installation this backup belongs to.
    pub installation: String,
    /// Creation time, e.g. `2025-01-15T14:30:22Z` (UTC).
    pub created_at: String,
    /// Every backed-up file with its hash and size.
    pub files: Vec<BackupFile>,
}

/// The outcome of one backup: where it went and which files it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupInfo {
    /// The installation that was backed up.
    pub installation: String,
    /// Its Minecraft version (context for whoever restores it).
    pub mc_version: String,
    /// Creation time (unix seconds, UTC).
    pub created_at: i64,
    /// The directory the backup was written to.
    pub dir: PathBuf,
    /// Backed-up files, relative to [`Self::dir`] (sorted, forward
    /// separators).
    pub files: Vec<String>,
}

impl BackupInfo {
    /// `backups/{installation}/{timestamp}` — the backup's location
    /// relative to the data directory.
    pub fn rel_dir(&self) -> String {
        let tail = self
            .dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        format!("backups/{}/{}", self.installation, tail)
    }

    /// One-sentence, human-readable summary (toasts, LLM results).
    pub fn summary(&self) -> String {
        format!(
            "Backed up '{}' ({} file{}) to {}.",
            self.installation,
            self.files.len(),
            if self.files.len() == 1 { "" } else { "s" },
            self.rel_dir()
        )
    }
}

/// One stored backup as shown in the UI list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupMeta {
    /// The installation this backup belongs to (the directory it is
    /// stored under — it may outlive the installation).
    pub installation: String,
    /// The backup directory name (the UTC timestamp stamp).
    pub dir_name: String,
    /// Creation time (unix seconds, UTC).
    pub created_at: i64,
    /// Number of backed-up files.
    pub file_count: usize,
    /// Total size of the backed-up files in bytes (excludes
    /// [`BACKUP_META_FILE`]).
    pub total_size: u64,
}

/// Back up one installation's necessary files (see the module docs) into
/// `data/backups/{installation}/{stamp}/`.
///
/// After writing the backup, the installation's older backups are pruned
/// down to [`MAX_BACKUPS_PER_INSTALLATION`].
pub fn backup_installation(data_dir: &Path, name: &str) -> Result<BackupInfo, BackupError> {
    let installation = load_installation(data_dir, name)?;
    let src = installation_dir(data_dir, &installation.name);
    let base = backups_root(data_dir).join(&installation.name);
    disk_space::ensure_file(&base, None)?;
    fs::create_dir_all(&base)?;

    // Second-precision stamp; suffix it while this second is taken.
    let (stamp, created_at) = backup_stamp_at(SystemTime::now());
    let dest = free_dir(&base, &stamp);
    fs::create_dir_all(&dest)?;

    // Collect the necessary files: (relative path, source path), in a
    // deterministic (sorted) order.
    let mut sources: Vec<(String, PathBuf)> =
        vec![(MANIFEST_FILE.to_string(), src.join(MANIFEST_FILE))];

    // config/ — everything under it, recursively (empty dir => nothing).
    if src.join("config").is_dir() {
        let mut config_files: Vec<(PathBuf, PathBuf)> = Vec::new();
        list_files_recursive(&src.join("config"), Path::new(""), &mut config_files)?;
        for (rel, path) in config_files {
            sources.push((
                format!("config/{}", rel.to_string_lossy().replace('\\', "/")),
                path,
            ));
        }
    }

    // options.txt — the client options, when present.
    if src.join("options.txt").is_file() {
        sources.push(("options.txt".to_string(), src.join("options.txt")));
    }

    // server/server.properties — when the installation has a server.
    let props_src = src.join("server").join("server.properties");
    if props_src.is_file() {
        sources.push(("server/server.properties".to_string(), props_src));
    }

    sources.sort_by(|a, b| a.0.cmp(&b.0));

    // Copy each file into the backup directory, hashing as we go.
    let mut entries: Vec<BackupFile> = Vec::with_capacity(sources.len());
    for (rel, source) in &sources {
        let file = copy_and_hash(rel, source, &dest.join(rel))?;
        entries.push(file);
    }

    // Write backup.json last (temp + rename) so a crashed backup never
    // leaves a manifest behind.
    let manifest = BackupManifest {
        installation: installation.name.clone(),
        created_at: iso_utc(created_at),
        files: entries.clone(),
    };
    let meta_path = dest.join(BACKUP_META_FILE);
    let tmp = meta_path.with_file_name(format!("{BACKUP_META_FILE}.tmp.{}", std::process::id()));
    fs::write(&tmp, serde_json::to_string_pretty(&manifest)?)?;
    if let Err(err) = fs::rename(&tmp, &meta_path) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }

    let info = BackupInfo {
        installation: installation.name.clone(),
        mc_version: installation.mc_version,
        created_at,
        dir: dest,
        files: entries.into_iter().map(|f| f.path).collect(),
    };
    prune_backups(data_dir, &info.installation);
    Ok(info)
}

/// Back up every installation (in registry order).
pub fn backup_all(data_dir: &Path) -> Result<Vec<BackupInfo>, BackupError> {
    let installations = list_installations(data_dir)?;
    let mut out = Vec::with_capacity(installations.len());
    for installation in installations {
        out.push(backup_installation(data_dir, &installation.name)?);
    }
    Ok(out)
}

/// Copy `source` to `dest` (parents created), recording its SHA-256 and
/// size. `rel` is the path recorded in `backup.json` (relative to the
/// backup directory, forward separators).
fn copy_and_hash(rel: &str, source: &Path, dest: &Path) -> std::io::Result<BackupFile> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut input = fs::File::open(source)?;
    let mut output = fs::File::create(dest)?;
    let mut hasher = Sha256::new();
    let mut size: u64 = 0;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        output.write_all(&buf[..n])?;
        size += n as u64;
    }
    let digest = hasher.finalize();
    Ok(BackupFile {
        path: rel.to_string(),
        sha256: digest.iter().map(|b| format!("{b:02x}")).collect(),
        size,
    })
}

/// All regular files under `dir`, as (path relative to `dir`, absolute
/// path) pairs. Non-regular entries (symlinks, ...) are skipped.
fn list_files_recursive(
    dir: &Path,
    rel: &Path,
    out: &mut Vec<(PathBuf, PathBuf)>,
) -> std::io::Result<()> {
    for entry in fs::read_dir(dir.join(rel))? {
        let entry = entry?;
        let rel_path = rel.join(entry.file_name());
        match entry.file_type()? {
            ft if ft.is_dir() => list_files_recursive(dir, &rel_path, out)?,
            ft if ft.is_file() => out.push((rel_path.clone(), dir.join(&rel_path))),
            _ => {}
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Listing, retention, deletion
// ---------------------------------------------------------------------------

/// The installation's stored backups, newest first.
///
/// Directories without a parseable timestamp name are ignored (they may
/// be user files); a missing/corrupt `backup.json` falls back to walking
/// the directory for the file count and size.
pub fn list_backups(data_dir: &Path, name: &str) -> Vec<BackupMeta> {
    let base = backups_root(data_dir).join(name);
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir(&base) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let dir_name = entry.file_name().to_string_lossy().into_owned();
            let Some(created_at) = parse_backup_stamp(&dir_name) else {
                continue;
            };
            let (file_count, total_size) = backup_file_stats(&path);
            out.push(BackupMeta {
                installation: name.to_string(),
                dir_name,
                created_at,
                file_count,
                total_size,
            });
        }
    }
    sort_backups_newest_first(&mut out);
    out
}

/// Every stored backup across all installations, newest first.
pub fn list_all_backups(data_dir: &Path) -> Vec<BackupMeta> {
    let root = backups_root(data_dir);
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir(&root) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.path().is_dir() && !name.starts_with('.') {
                out.extend(list_backups(data_dir, &name));
            }
        }
    }
    sort_backups_newest_first(&mut out);
    out
}

/// The newest stored backup of `name`, if any.
pub fn newest_backup(data_dir: &Path, name: &str) -> Option<BackupMeta> {
    list_backups(data_dir, name).into_iter().next()
}

fn sort_backups_newest_first(out: &mut [BackupMeta]) {
    out.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| b.dir_name.cmp(&a.dir_name))
            .then_with(|| b.installation.cmp(&a.installation))
    });
}

/// (File count, total bytes) from `backup.json`, falling back to a
/// directory walk (excluding `backup.json` itself) when it is missing or
/// unparseable.
fn backup_file_stats(dir: &Path) -> (usize, u64) {
    let meta_path = dir.join(BACKUP_META_FILE);
    if let Ok(text) = fs::read_to_string(&meta_path) {
        if let Ok(manifest) = serde_json::from_str::<BackupManifest>(&text) {
            return (
                manifest.files.len(),
                manifest.files.iter().map(|f| f.size).sum(),
            );
        }
    }
    let mut count = 0usize;
    let mut size = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        if let Ok(entries) = fs::read_dir(&d) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    // Skip the manifest and any temp files of a crashed
                    // manifest write.
                    if name != BACKUP_META_FILE && !name.contains(".tmp.") {
                        count += 1;
                        size += entry.metadata().map(|m| m.len()).unwrap_or(0);
                    }
                }
            }
        }
    }
    (count, size)
}

/// Delete the installation's old backups, keeping only the newest
/// [`MAX_BACKUPS_PER_INSTALLATION`].
///
/// Directories without a parseable timestamp name are left untouched.
/// Returns the number of backups deleted.
pub fn prune_backups(data_dir: &Path, name: &str) -> usize {
    let base = backups_root(data_dir).join(name);
    let mut stamped: Vec<(i64, PathBuf)> = Vec::new();
    if let Ok(entries) = fs::read_dir(&base) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Some(ts) = parse_backup_stamp(&entry.file_name().to_string_lossy()) {
                    stamped.push((ts, path));
                }
            }
        }
    }
    // Newest first; a same-second tie goes to the higher suffix
    // (`20250115T143022Z-2` sorts after `20250115T143022Z`).
    stamped.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.file_name().as_ref().cmp(&a.1.file_name().as_ref()))
    });
    let mut removed = 0;
    for (_, path) in stamped.iter().skip(MAX_BACKUPS_PER_INSTALLATION) {
        if fs::remove_dir_all(path).is_ok() {
            removed += 1;
            tracing::info!(dir = %path.display(), "pruned old installation backup");
        }
    }
    removed
}

/// Delete one stored backup (its whole directory).
///
/// `dir_name` must be a single, safe path component — this is the guard
/// against path traversal from the UI's per-backup delete buttons.
pub fn delete_backup(data_dir: &Path, name: &str, dir_name: &str) -> Result<(), BackupError> {
    validate_name(name)?;
    if dir_name.is_empty()
        || dir_name == "."
        || dir_name == ".."
        || dir_name.contains(['/', '\\', '\0'])
    {
        return Err(BackupError::InvalidBackupName(dir_name.to_string()));
    }
    let base = backups_root(data_dir).join(name);
    let path = base.join(dir_name);
    if !path.is_dir() {
        return Err(BackupError::BackupNotFound(dir_name.to_string()));
    }
    fs::remove_dir_all(path)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Automatic backups (throttled)
// ---------------------------------------------------------------------------

/// Whether an automatic backup of `name` is due at time `now`.
///
/// Due when no backup exists yet, or when the newest backup is at least
/// [`AUTO_BACKUP_THROTTLE`] old. (Manual and automatic backups share the
/// window: a fresh manual backup resets it, which is the whole point of
/// the throttle.)
pub fn auto_backup_due(data_dir: &Path, name: &str, now: SystemTime) -> bool {
    let Some(newest) = newest_backup(data_dir, name) else {
        return true;
    };
    if newest.created_at < 0 {
        return true; // a pre-epoch timestamp cannot be "recent"
    }
    let then = UNIX_EPOCH + Duration::from_secs(newest.created_at as u64);
    now.duration_since(then)
        .map(|age| age >= AUTO_BACKUP_THROTTLE)
        // The clock moved backwards: do not back up (the next attempt
        // will have a sane age again).
        .unwrap_or(false)
}

/// Run an automatic backup of `name` — if (and only if) backups are
/// `enabled` and the throttle window allows it.
///
/// Returns `Ok(Some(info))` when a backup was written, `Ok(None)` when it
/// was skipped (disabled or throttled).
pub fn maybe_auto_backup(
    data_dir: &Path,
    enabled: bool,
    name: &str,
) -> Result<Option<BackupInfo>, BackupError> {
    if !enabled {
        return Ok(None);
    }
    if !auto_backup_due(data_dir, name, SystemTime::now()) {
        return Ok(None);
    }
    let info = backup_installation(data_dir, name)?;
    tracing::info!(
        installation = %info.installation,
        dir = %info.dir.display(),
        files = info.files.len(),
        "automatic installation backup written"
    );
    Ok(Some(info))
}

// ---------------------------------------------------------------------------
// Fire-and-forget background tasks
// ---------------------------------------------------------------------------

/// The result of one fire-and-forget backup task, routed back to the UI
/// thread (toasts) over a channel.
#[derive(Debug, Clone)]
pub struct BackupEvent {
    /// The installation that was backed up (`"(all)"` for a backup-all
    /// run).
    pub installation: String,
    /// `true` for a user-initiated backup (buttons), `false` for an
    /// automatic one.
    pub manual: bool,
    /// The human-readable outcome. `Ok(None)` means the run was skipped
    /// (automatic only — backups disabled or within the throttle
    /// window); failures are always `Err`.
    pub outcome: Result<Option<String>, String>,
}

/// What a user-initiated (manual) backup covers.
#[derive(Debug, Clone)]
pub enum ManualBackupTarget {
    /// One installation.
    One(String),
    /// Every installation.
    All,
}

/// Run a user-initiated backup in the background (fire-and-forget).
///
/// The task never blocks its caller; its outcome is a `tracing` log line
/// plus a [`BackupEvent`] (when `events` is given) that the UI turns into
/// a toast — failures always toast, manual successes toast too, so the
/// user always sees the result.
pub fn spawn_manual_backup(
    runtime: &tokio::runtime::Handle,
    data_dir: PathBuf,
    target: ManualBackupTarget,
    events: Option<std::sync::mpsc::Sender<BackupEvent>>,
) {
    let installation_label = match &target {
        ManualBackupTarget::One(name) => name.clone(),
        ManualBackupTarget::All => "(all)".to_string(),
    };
    runtime.spawn_blocking(move || {
        let outcome = match &target {
            ManualBackupTarget::One(name) => backup_installation(&data_dir, name)
                .map(|info| Some(info.summary()))
                .map_err(|err| err.to_string()),
            ManualBackupTarget::All => backup_all(&data_dir)
                .map(|infos| {
                    if infos.is_empty() {
                        Some("No installations to back up.".to_string())
                    } else {
                        let files: usize = infos.iter().map(|i| i.files.len()).sum();
                        Some(format!(
                            "Backed up {} installation{} ({} files) to data/backups/.",
                            infos.len(),
                            if infos.len() == 1 { "" } else { "s" },
                            files
                        ))
                    }
                })
                .map_err(|err| err.to_string()),
        };
        match &outcome {
            Ok(msg) => tracing::info!(
                installation = %installation_label,
                "manual backup finished: {}",
                msg.as_deref().unwrap_or("skipped")
            ),
            Err(err) => tracing::error!(
                error = %err,
                installation = %installation_label,
                "manual backup failed"
            ),
        }
        if let Some(tx) = &events {
            let _ = tx.send(BackupEvent {
                installation: installation_label,
                manual: true,
                outcome,
            });
        }
    });
}

/// Trigger an automatic backup of `name` in the background
/// (fire-and-forget).
///
/// The task checks [`maybe_auto_backup`] — so it is a no-op when backups
/// are disabled in the settings or the installation was backed up less
/// than [`AUTO_BACKUP_THROTTLE`] ago — and reports the outcome the same
/// way [`spawn_manual_backup`] does (log line + [`BackupEvent`]).
pub fn spawn_auto_backup(
    runtime: &tokio::runtime::Handle,
    data_dir: PathBuf,
    name: String,
    enabled: bool,
    events: Option<std::sync::mpsc::Sender<BackupEvent>>,
) {
    runtime.spawn_blocking(move || {
        let outcome = maybe_auto_backup(&data_dir, enabled, &name)
            .map(|maybe| maybe.map(|info| info.summary()))
            .map_err(|err| err.to_string());
        if let Err(err) = &outcome {
            tracing::error!(
                error = %err,
                installation = %name,
                "automatic backup failed"
            );
        }
        if let Some(tx) = &events {
            let _ = tx.send(BackupEvent {
                installation: name,
                manual: false,
                outcome,
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn temp_data_dir() -> PathBuf {
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("mc-manager-backup-test-{}-{n}", std::process::id()));
        fs::create_dir_all(crate::model::installation::installations_root(&dir)).unwrap();
        dir
    }

    fn cleanup(dir: &Path) {
        let _ = fs::remove_dir_all(dir);
    }

    fn create_test_installation(dir: &Path) -> crate::model::installation::Installation {
        crate::model::installation::create_installation(dir, "Test", "1.21.4", true).unwrap()
    }

    /// Seed a valid (fake) backup directory with stamp `name`.
    fn seed_backup(dir: &Path, installation: &str, name: &str) {
        let dest = backups_root(dir).join(installation).join(name);
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join(MANIFEST_FILE), b"{}").unwrap();
        fs::write(dest.join(BACKUP_META_FILE),
            format!(
                r#"{{"installation":{i:?},"created_at":"1970-01-01T00:00:00Z","files":[{{"path":"{m}","sha256":"{h}","size":2}}]}}"#,
                i = installation,
                m = MANIFEST_FILE,
                h = "ab".repeat(32)
            )
        ).unwrap();
    }

    fn dir_names(dir: &Path, installation: &str) -> Vec<String> {
        let base = backups_root(dir).join(installation);
        fs::read_dir(&base)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|e| e.path().is_dir())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    // ------------------------------------------------------------------
    // Contents: exactly the necessary files
    // ------------------------------------------------------------------

    #[test]
    fn backup_contains_exactly_the_necessary_files() {
        let dir = temp_data_dir();
        let inst = create_test_installation(&dir);
        let base = installation_dir(&dir, &inst.name);
        // Re-downloadable / excluded stuff that must NOT end up in the
        // backup.
        fs::write(base.join("mods").join("sodium-0.6.0.jar"), b"mod-bytes").unwrap();
        fs::write(base.join("resourcepacks").join("fafula.zip"), b"pack-bytes").unwrap();
        fs::write(base.join("server").join("server.jar"), b"jar-bytes").unwrap();
        fs::write(base.join("server").join("level.dat"), b"world").unwrap();
        fs::write(base.join("logs").join("latest.log"), b"log").unwrap();
        // The necessary files.
        fs::write(base.join("options.txt"), b"fov:1.0").unwrap();
        fs::write(base.join("config").join("fabric.properties"), b"i18n").unwrap();
        fs::create_dir_all(base.join("config").join("sub")).unwrap();
        fs::write(base.join("config").join("sub").join("nested.toml"), b"v=1").unwrap();
        fs::write(base.join("server").join("server.properties"), b"port=25565").unwrap();

        let info = backup_installation(&dir, &inst.name).unwrap();

        assert_eq!(info.installation, inst.name);
        assert_eq!(info.mc_version, inst.mc_version);
        assert_eq!(
            info.files,
            vec![
                "config/fabric.properties".to_string(),
                "config/sub/nested.toml".to_string(),
                "mc-manager.json".to_string(),
                "options.txt".to_string(),
                "server/server.properties".to_string(),
            ]
        );
        // Nothing excluded leaked in.
        assert!(!info.files.iter().any(|f| f.contains("sodium")));
        assert!(!info.files.iter().any(|f| f.contains("resourcepacks")));
        assert!(!info.files.iter().any(|f| f.contains("level.dat")));
        assert!(!info.files.iter().any(|f| f.contains("logs")));
        assert!(!info.dir.join("mods").exists());
        assert!(!info.dir.join("resourcepacks").exists());
        assert!(!info.dir.join("server").join("server.jar").exists());
        // Contents are preserved.
        assert_eq!(
            fs::read(info.dir.join(MANIFEST_FILE)).unwrap(),
            fs::read(base.join(MANIFEST_FILE)).unwrap()
        );
        assert_eq!(fs::read(info.dir.join("options.txt")).unwrap(), b"fov:1.0");
        assert_eq!(
            fs::read(info.dir.join("server").join("server.properties")).unwrap(),
            b"port=25565"
        );
        cleanup(&dir);
    }

    #[test]
    fn bare_installation_backs_up_just_the_manifest() {
        let dir = temp_data_dir();
        let inst = create_test_installation(&dir);
        let info = backup_installation(&dir, &inst.name).unwrap();
        // An empty config/ dir and a server/ dir without
        // server.properties contribute nothing.
        assert_eq!(info.files, vec![MANIFEST_FILE.to_string()]);
        assert!(!info.dir.join("config").exists());
        assert!(!info.dir.join("server").exists());
        cleanup(&dir);
    }

    #[test]
    fn backup_json_records_hashes_sizes_and_shape() {
        let dir = temp_data_dir();
        let inst = create_test_installation(&dir);
        let base = installation_dir(&dir, &inst.name);
        fs::write(base.join("options.txt"), b"fov:1.0").unwrap();

        let info = backup_installation(&dir, &inst.name).unwrap();
        let text = fs::read_to_string(info.dir.join(BACKUP_META_FILE)).unwrap();
        let manifest: BackupManifest = serde_json::from_str(&text).unwrap();

        assert_eq!(manifest.installation, inst.name);
        // ISO-8601 UTC, matching the directory stamp.
        let (stamp, secs) = backup_stamp_at(SystemTime::now());
        assert!(
            manifest.created_at.ends_with('Z'),
            "{}",
            manifest.created_at
        );
        assert_eq!(
            manifest.created_at.len(),
            20,
            "unexpected created_at: {}",
            manifest.created_at
        );
        assert_eq!(info.created_at, secs);
        assert!(
            info.dir
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(&stamp)
                || info.created_at.abs_diff(secs) <= 2,
            "stamp/created_at mismatch"
        );

        assert_eq!(
            manifest
                .files
                .iter()
                .map(|f| f.path.clone())
                .collect::<Vec<_>>(),
            vec![MANIFEST_FILE.to_string(), "options.txt".to_string()]
        );
        for file in &manifest.files {
            let path = info.dir.join(&file.path);
            let bytes = fs::read(&path).unwrap();
            assert_eq!(file.size as usize, bytes.len());
            let digest = Sha256::digest(&bytes);
            let expected: String = digest.iter().map(|b| format!("{b:02x}")).collect();
            assert_eq!(file.sha256, expected, "sha256 mismatch for {}", file.path);
        }
        cleanup(&dir);
    }

    #[test]
    fn same_second_backups_get_distinct_dirs() {
        let dir = temp_data_dir();
        let inst = create_test_installation(&dir);
        let a = backup_installation(&dir, &inst.name).unwrap();
        let b = backup_installation(&dir, &inst.name).unwrap();
        assert_ne!(a.dir, b.dir, "backups must never overwrite each other");
        let a_name = a.dir.file_name().unwrap().to_string_lossy().into_owned();
        let b_name = b.dir.file_name().unwrap().to_string_lossy().into_owned();
        assert_ne!(a_name, b_name);
        // Both names are parseable stamps.
        assert!(parse_backup_stamp(&a_name).is_some());
        assert!(parse_backup_stamp(&b_name).is_some());
        // Both are listed, newest first.
        assert_eq!(list_backups(&dir, &inst.name).len(), 2);
        cleanup(&dir);
    }

    #[test]
    fn backup_all_covers_every_installation() {
        let dir = temp_data_dir();
        create_test_installation(&dir);
        crate::model::installation::create_installation(&dir, "Second", "1.20.1", false).unwrap();
        let infos = backup_all(&dir).unwrap();
        assert_eq!(infos.len(), 2);
        // Registry order is alphabetical: "Second" < "Test".
        assert_eq!(infos[0].installation, "Second");
        assert_eq!(infos[1].installation, "Test");
        cleanup(&dir);
    }

    #[test]
    fn backup_missing_installation_is_typed_error() {
        let dir = temp_data_dir();
        match backup_installation(&dir, "nope") {
            Err(BackupError::Installation(
                crate::model::installation::InstallationError::NotFound(name),
            )) => assert_eq!(name, "nope"),
            other => panic!("expected NotFound, got {other:?}"),
        }
        cleanup(&dir);
    }

    // ------------------------------------------------------------------
    // Listing, deletion, retention
    // ------------------------------------------------------------------

    #[test]
    fn list_backups_is_newest_first_and_ignores_strays() {
        let dir = temp_data_dir();
        let inst = create_test_installation(&dir);
        let now = SystemTime::now();
        let (old, old_secs) = backup_stamp_at(now - Duration::from_secs(3_600));
        let (new, new_secs) = backup_stamp_at(now - Duration::from_secs(60));
        seed_backup(&dir, &inst.name, &old);
        seed_backup(&dir, &inst.name, &new);
        // A stray directory without a parseable name is ignored.
        let base = backups_root(&dir).join(&inst.name);
        fs::create_dir_all(base.join("notes")).unwrap();
        fs::write(base.join("stray.txt"), b"x").unwrap();

        let list = list_backups(&dir, &inst.name);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].dir_name, new);
        assert_eq!(list[0].created_at, new_secs);
        assert_eq!(list[0].file_count, 1);
        assert_eq!(list[0].total_size, 2);
        assert_eq!(list[1].dir_name, old);
        assert_eq!(list[1].created_at, old_secs);
        assert_eq!(newest_backup(&dir, &inst.name).unwrap().dir_name, new);
        cleanup(&dir);
    }

    #[test]
    fn list_all_backups_merges_installations_newest_first() {
        let dir = temp_data_dir();
        create_test_installation(&dir);
        crate::model::installation::create_installation(&dir, "Second", "1.20.1", false).unwrap();
        let now = SystemTime::now();
        let (a, _) = backup_stamp_at(now - Duration::from_secs(3_600));
        let (b, _) = backup_stamp_at(now - Duration::from_secs(1_800));
        let (c, _) = backup_stamp_at(now - Duration::from_secs(600));
        seed_backup(&dir, "Test", &a);
        seed_backup(&dir, "Second", &b);
        seed_backup(&dir, "Test", &c);

        let list = list_all_backups(&dir);
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].dir_name, c);
        assert_eq!(list[0].installation, "Test");
        assert_eq!(list[1].dir_name, b);
        assert_eq!(list[1].installation, "Second");
        assert_eq!(list[2].dir_name, a);
        assert_eq!(list[2].installation, "Test");
        cleanup(&dir);
    }

    #[test]
    fn file_stats_fall_back_to_a_directory_walk_without_backup_json() {
        let dir = temp_data_dir();
        let inst = create_test_installation(&dir);
        let now = SystemTime::now();
        let (stamp, _) = backup_stamp_at(now - Duration::from_secs(120));
        seed_backup(&dir, &inst.name, &stamp);
        fs::remove_file(
            backups_root(&dir)
                .join(&inst.name)
                .join(&stamp)
                .join(BACKUP_META_FILE),
        )
        .unwrap();
        let list = list_backups(&dir, &inst.name);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].file_count, 1); // just the seeded manifest file
        assert_eq!(list[0].total_size, 2);
        cleanup(&dir);
    }

    #[test]
    fn delete_backup_removes_only_the_named_dir() {
        let dir = temp_data_dir();
        let inst = create_test_installation(&dir);
        let now = SystemTime::now();
        let (one, _) = backup_stamp_at(now - Duration::from_secs(1_200));
        let (two, _) = backup_stamp_at(now - Duration::from_secs(600));
        seed_backup(&dir, &inst.name, &one);
        seed_backup(&dir, &inst.name, &two);

        delete_backup(&dir, &inst.name, &one).unwrap();
        assert!(!backups_root(&dir).join(&inst.name).join(&one).exists());
        assert!(backups_root(&dir).join(&inst.name).join(&two).exists());

        match delete_backup(&dir, &inst.name, &one) {
            Err(BackupError::BackupNotFound(name)) => assert_eq!(name, one),
            other => panic!("expected BackupNotFound, got {other:?}"),
        }
        // Traversal attempts are rejected before touching anything.
        for bad in ["../Test", "a/b", "a\\b", ".", "..", ""] {
            assert!(
                matches!(
                    delete_backup(&dir, "Test", bad),
                    Err(BackupError::InvalidBackupName(_))
                ),
                "expected InvalidBackupName for {bad:?}"
            );
        }
        assert!(backups_root(&dir).join(&inst.name).join(&two).exists());
        cleanup(&dir);
    }

    #[test]
    fn retention_prunes_to_the_ten_newest() {
        let dir = temp_data_dir();
        let inst = create_test_installation(&dir);
        let now = SystemTime::now();
        // Twelve old backups: 12..1 minutes ago.
        for age in 1..=12u64 {
            let (stamp, _) = backup_stamp_at(now - Duration::from_secs(age * 60));
            seed_backup(&dir, &inst.name, &stamp);
        }
        // A stray directory survives pruning.
        let base = backups_root(&dir).join(&inst.name);
        fs::create_dir_all(base.join("keep-me")).unwrap();
        fs::write(base.join("keep-me").join("x"), b"y").unwrap();

        // A 13th (current) backup prunes the three oldest.
        backup_installation(&dir, &inst.name).unwrap();

        let names = dir_names(&dir, &inst.name);
        assert_eq!(names.len(), 11, "{names:?}"); // 10 kept + keep-me
        assert!(names.contains(&"keep-me".to_string()));
        for age in 1..=12u64 {
            let (stamp, _) = backup_stamp_at(now - Duration::from_secs(age * 60));
            let kept = age <= 9; // the 1-minute..9-minute ones + the new one = 10
            assert_eq!(names.contains(&stamp), kept, "age {age} min: {names:?}");
        }
        cleanup(&dir);
    }

    // ------------------------------------------------------------------
    // The automatic-backup throttle
    // ------------------------------------------------------------------

    #[test]
    fn parse_backup_stamp_shapes() {
        let (stamp, secs) = backup_stamp_at(SystemTime::now());
        assert_eq!(stamp.len(), 16);
        assert!(stamp.ends_with('Z'));
        assert_eq!(parse_backup_stamp(&stamp), Some(secs));
        // Same-second suffixes are tolerated.
        assert_eq!(parse_backup_stamp(&format!("{stamp}-2")), Some(secs));
        // Anything else is rejected.
        for bad in [
            "",
            "20250115T143022",
            "20250115T14302Z",
            "XXXXXXXXXXXXXXXX",
            "20250115T143022Zx",
            "notes",
            "2025-01-15T14:30:22Z",
        ] {
            assert_eq!(parse_backup_stamp(bad), None, "{bad:?}");
        }
        // Out-of-range components are rejected.
        assert_eq!(parse_backup_stamp("20251315T143022Z"), None); // month 13
        assert_eq!(parse_backup_stamp("20250115T253022Z"), None); // hour 25
    }

    #[test]
    fn auto_backup_due_boundaries() {
        let dir = temp_data_dir();
        let inst = create_test_installation(&dir);
        let now = SystemTime::now();
        // No backups yet: due.
        assert!(auto_backup_due(&dir, &inst.name, now));
        // A fresh backup makes it not due — right up to the window edge.
        backup_installation(&dir, &inst.name).unwrap();
        // Re-capture: the backup's stamp is (a hair) after `now`.
        let now = SystemTime::now();
        assert!(!auto_backup_due(&dir, &inst.name, now)); // created "now"
        assert!(!auto_backup_due(
            &dir,
            &inst.name,
            now + AUTO_BACKUP_THROTTLE - Duration::from_secs(1)
        ));
        assert!(auto_backup_due(
            &dir,
            &inst.name,
            now + AUTO_BACKUP_THROTTLE
        ));
        assert!(auto_backup_due(
            &dir,
            &inst.name,
            now + AUTO_BACKUP_THROTTLE + Duration::from_secs(3_600)
        ));
        cleanup(&dir);
    }

    #[test]
    fn create_then_modify_throttles_then_backs_up_after_the_window() {
        let dir = temp_data_dir();
        let inst = create_test_installation(&dir);
        let now = SystemTime::now();

        // (a) First creation: exactly one backup, with exactly the
        //     necessary files.
        let first = maybe_auto_backup(&dir, true, &inst.name).unwrap();
        assert!(first.is_some(), "the creation backup must run");
        let info = first.unwrap();
        assert_eq!(info.files, vec![MANIFEST_FILE.to_string()]);
        assert_eq!(list_backups(&dir, &inst.name).len(), 1);
        assert!(!info.dir.join("mods").exists());

        // (b) A manifest change (add a mod) inside the window: no new
        //     backup.
        let mut inst = crate::model::installation::load_installation(&dir, &inst.name).unwrap();
        inst.mods.push(crate::model::installation::ModEntry {
            source: crate::model::installation::ModSource::Modrinth {
                slug: "sodium".into(),
            },
            project_name: "Sodium".into(),
            version_number: "0.6.0".into(),
            file: "sodium-0.6.0.jar".into(),
            dependencies: vec![],
            added_at: crate::model::installation::now_secs(),
        });
        crate::model::installation::save_installation(&dir, &mut inst).unwrap();
        fs::write(
            installation_dir(&dir, &inst.name)
                .join("mods")
                .join("sodium-0.6.0.jar"),
            b"mod",
        )
        .unwrap();
        assert!(
            maybe_auto_backup(&dir, true, &inst.name).unwrap().is_none(),
            "within the throttle window: no second backup"
        );
        assert_eq!(list_backups(&dir, &inst.name).len(), 1);

        // (c) After the window (simulated by moving the backup's stamp
        //     11 minutes into the past): the change gets a new backup.
        let base = backups_root(&dir).join(&inst.name);
        let (old_stamp, _) =
            backup_stamp_at(now - (AUTO_BACKUP_THROTTLE + Duration::from_secs(60)));
        for entry in fs::read_dir(&base).unwrap() {
            let entry = entry.unwrap();
            if entry.path().is_dir() {
                fs::rename(entry.path(), base.join(&old_stamp)).unwrap();
            }
        }
        let second = maybe_auto_backup(&dir, true, &inst.name).unwrap();
        assert!(second.is_some(), "after the window: a new backup must run");
        let list = list_backups(&dir, &inst.name);
        assert_eq!(list.len(), 2);
        // The new backup captured the updated manifest (with the mod).
        let newest_dir = base.join(&list[0].dir_name);
        let manifest_text = fs::read_to_string(newest_dir.join(MANIFEST_FILE)).unwrap();
        assert!(manifest_text.contains("sodium"), "{manifest_text}");
        // ...and still excludes the mod file itself.
        assert!(!newest_dir.join("mods").exists());
        cleanup(&dir);
    }

    #[test]
    fn disabled_backups_skip_the_auto_backup() {
        let dir = temp_data_dir();
        let inst = create_test_installation(&dir);
        // No backups at all (nothing is due to be written).
        assert!(maybe_auto_backup(&dir, false, &inst.name)
            .unwrap()
            .is_none());
        assert!(!backups_root(&dir).join(&inst.name).exists());
        // ...and neither with a stale backup already present.
        let (old_stamp, _) =
            backup_stamp_at(SystemTime::now() - (AUTO_BACKUP_THROTTLE + Duration::from_secs(60)));
        seed_backup(&dir, &inst.name, &old_stamp);
        assert!(maybe_auto_backup(&dir, false, &inst.name)
            .unwrap()
            .is_none());
        assert_eq!(dir_names(&dir, &inst.name), vec![old_stamp.clone()]);
        cleanup(&dir);
    }

    #[test]
    fn a_manual_backup_resets_the_auto_window() {
        let dir = temp_data_dir();
        let inst = create_test_installation(&dir);
        let now = SystemTime::now();
        let (old_stamp, _) =
            backup_stamp_at(now - (AUTO_BACKUP_THROTTLE + Duration::from_secs(60)));
        seed_backup(&dir, &inst.name, &old_stamp);
        assert!(auto_backup_due(&dir, &inst.name, now));
        // A manual backup (no throttle of its own) ...
        backup_installation(&dir, &inst.name).unwrap();
        // ... resets the window.
        assert!(!auto_backup_due(&dir, &inst.name, now));
        cleanup(&dir);
    }
}
