//! Short-lived backups: whole copies of an installation, saved
//! automatically before the chat assistant changes or deletes it, and
//! deleted [`LIFETIME`] (one week) later.
//!
//! ```text
//! short-lived-backups/{installation}/{stamp}/short-lived.json
//! short-lived-backups/{installation}/{stamp}/files/   (the installation folder)
//! ```
//!
//! Unlike the configuration [`super::backup`]s and the
//! [`super::restore_point`]s, a short-lived backup holds the entire folder,
//! so going back to it undoes anything, including a deleted installation.
//! A deleted installation's folder is moved into its backup rather than
//! copied, which costs no disk space.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::import::tree_size;
use super::restore_point::{copy_tree, remove_leftover, InstallationLock};
use super::{backup, disk_space};
use crate::model::installation::{installation_dir, validate_name, InstallationError};

/// How long a short-lived backup is kept.
pub const LIFETIME: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// The folder (inside the data directory) holding them.
pub const ROOT_DIR: &str = "short-lived-backups";
const INFO_FILE: &str = "short-lived.json";
const FILES_DIR: &str = "files";
/// Folders not worth a copy: the game rewrites them on every start.
const SKIPPED: [&str; 2] = ["logs", "crash-reports"];

#[derive(Debug, Error)]
pub enum ShortLivedError {
    #[error(transparent)]
    Installation(#[from] InstallationError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("the backup cannot be read: {0}")]
    Info(#[from] serde_json::Error),
    #[error("there is no short-lived backup {0:?}")]
    NotFound(String),
    #[error("'{0}' is already being changed")]
    Busy(String),
}

/// One stored short-lived backup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortLivedBackup {
    pub installation: String,
    /// Folder name, unique within the installation.
    pub id: String,
    pub dir: PathBuf,
    /// What it was saved for, e.g. `Before the assistant removed Sodium`.
    pub reason: String,
    /// Unix seconds.
    pub created_at: i64,
    /// Unix seconds; the backup is deleted after this.
    pub expires_at: i64,
    pub size: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Info {
    installation: String,
    reason: String,
    created_at: i64,
    expires_at: i64,
    size: u64,
}

/// The result of [`restore`].
#[derive(Debug, Clone)]
pub struct Restored {
    /// The installation's state just before it was restored, so that going
    /// back can be undone too. `None` when the installation had been deleted.
    pub previous: Option<ShortLivedBackup>,
}

fn root(data_dir: &Path) -> PathBuf {
    data_dir.join(ROOT_DIR)
}

/// Copy installation `name` into a new short-lived backup.
pub fn save(
    data_dir: &Path,
    name: &str,
    reason: &str,
) -> Result<ShortLivedBackup, ShortLivedError> {
    let _lock = lock(data_dir, name)?;
    let source = existing_installation(data_dir, name)?;
    disk_space::ensure(data_dir, tree_size(&source).0)?;
    store(data_dir, name, reason, |files| copy_folder(&source, files))
}

/// Move installation `name` into a new short-lived backup: the
/// installation is gone afterwards, but [`restore`] brings it back.
pub fn save_by_moving(
    data_dir: &Path,
    name: &str,
    reason: &str,
) -> Result<ShortLivedBackup, ShortLivedError> {
    let _lock = lock(data_dir, name)?;
    move_locked(data_dir, name, reason)
}

/// Every short-lived backup, newest first. Unfinished and unreadable ones
/// are skipped.
pub fn list_all(data_dir: &Path) -> Vec<ShortLivedBackup> {
    let mut out = Vec::new();
    let Ok(installations) = fs::read_dir(root(data_dir)) else {
        return out;
    };
    for installation in installations.flatten() {
        let name = installation.file_name().to_string_lossy().into_owned();
        if validate_name(&name).is_ok() {
            out.extend(list(data_dir, &name));
        }
    }
    out.sort_by(|a, b| {
        (b.created_at, &b.id, &b.installation).cmp(&(a.created_at, &a.id, &a.installation))
    });
    out
}

/// The short-lived backups of installation `name`, newest first.
pub fn list(data_dir: &Path, name: &str) -> Vec<ShortLivedBackup> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(root(data_dir).join(name)) else {
        return out;
    };
    for entry in entries.flatten() {
        let id = entry.file_name().to_string_lossy().into_owned();
        // Unfinished copies have an extension.
        if id.contains('.') || backup::parse_backup_stamp(&id).is_none() {
            continue;
        }
        let dir = entry.path();
        match read_info(&dir) {
            Ok(info) => out.push(backup_of(id, dir, info)),
            Err(err) => {
                tracing::warn!(path = %dir.display(), error = %err, "skipping a short-lived backup")
            }
        }
    }
    out.sort_by(|a, b| (b.created_at, &b.id).cmp(&(a.created_at, &a.id)));
    out
}

/// Delete one short-lived backup.
pub fn delete(data_dir: &Path, name: &str, id: &str) -> Result<(), ShortLivedError> {
    Ok(fs::remove_dir_all(find(data_dir, name, id)?.dir)?)
}

/// Put installation `name` back the way backup `id` saved it. The current
/// folder, if there is one, becomes a new short-lived backup first. The
/// backup is used up: its files become the installation.
pub fn restore(data_dir: &Path, name: &str, id: &str) -> Result<Restored, ShortLivedError> {
    let _lock = lock(data_dir, name)?;
    let backup = find(data_dir, name, id)?;
    let live = installation_dir(data_dir, name);
    let previous = if live.exists() {
        let reason = format!("Before going back to \"{}\"", backup.reason);
        Some(move_locked(data_dir, name, &reason)?)
    } else {
        None
    };
    if let Some(parent) = live.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Err(err) = fs::rename(backup.dir.join(FILES_DIR), &live) {
        if let Some(previous) = &previous {
            if let Err(undo) = fs::rename(previous.dir.join(FILES_DIR), &live) {
                tracing::error!(error = %undo, path = %previous.dir.display(), "could not move the installation back");
            } else {
                remove_leftover(&previous.dir);
            }
        }
        return Err(err.into());
    }
    remove_leftover(&backup.dir);
    Ok(Restored { previous })
}

/// Delete the backups whose lifetime ended before `now` (unix seconds).
/// Returns how many were deleted.
pub fn prune_expired(data_dir: &Path, now: i64) -> usize {
    let mut removed = 0;
    for backup in list_all(data_dir) {
        if backup.expires_at > now {
            continue;
        }
        match fs::remove_dir_all(&backup.dir) {
            Ok(()) => {
                removed += 1;
                tracing::info!(dir = %backup.dir.display(), "deleted an expired short-lived backup");
            }
            Err(err) => {
                tracing::warn!(dir = %backup.dir.display(), error = %err, "could not delete an expired short-lived backup")
            }
        }
    }
    removed
}

fn lock(data_dir: &Path, name: &str) -> Result<InstallationLock, ShortLivedError> {
    validate_name(name)?;
    InstallationLock::acquire(data_dir, name).ok_or_else(|| ShortLivedError::Busy(name.to_string()))
}

fn existing_installation(data_dir: &Path, name: &str) -> Result<PathBuf, ShortLivedError> {
    let dir = installation_dir(data_dir, name);
    if dir.is_dir() {
        Ok(dir)
    } else {
        Err(InstallationError::NotFound(name.to_string()).into())
    }
}

/// [`save_by_moving`] for callers that hold the lock.
fn move_locked(
    data_dir: &Path,
    name: &str,
    reason: &str,
) -> Result<ShortLivedBackup, ShortLivedError> {
    let source = existing_installation(data_dir, name)?;
    store(data_dir, name, reason, |files| fs::rename(&source, files))
}

/// Fill a new backup's `files/` with `fill`, then write its info. Nothing is
/// left behind when either fails.
fn store(
    data_dir: &Path,
    name: &str,
    reason: &str,
    fill: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<ShortLivedBackup, ShortLivedError> {
    let base = root(data_dir).join(name);
    fs::create_dir_all(&base)?;
    let (stamp, created_at) = backup::backup_stamp_at(SystemTime::now());
    let dir = backup::free_dir(&base, &stamp);
    let id = dir
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let staging = dir.with_extension("part");
    fs::create_dir_all(&staging)?;
    let files = staging.join(FILES_DIR);
    if let Err(err) = fill(&files) {
        remove_leftover(&staging);
        return Err(err.into());
    }
    let info = Info {
        installation: name.to_string(),
        reason: reason.to_string(),
        created_at,
        expires_at: created_at + LIFETIME.as_secs() as i64,
        size: tree_size(&files).0,
    };
    let finished = serde_json::to_string_pretty(&info)
        .map_err(ShortLivedError::from)
        .and_then(|json| Ok(fs::write(staging.join(INFO_FILE), json)?))
        .and_then(|()| Ok(fs::rename(&staging, &dir)?));
    if let Err(err) = finished {
        // A moved installation goes back where it was.
        let original = installation_dir(data_dir, name);
        if !original.exists() && files.exists() {
            if let Err(undo) = fs::rename(&files, &original) {
                tracing::error!(error = %undo, path = %files.display(), "could not move the installation back");
                return Err(err);
            }
        }
        remove_leftover(&staging);
        return Err(err);
    }
    Ok(backup_of(id, dir, info))
}

fn copy_folder(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        if SKIPPED.iter().any(|skip| name == *skip) {
            continue;
        }
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &to.join(&name))?;
        } else {
            fs::copy(entry.path(), to.join(&name))?;
        }
    }
    Ok(())
}

fn find(data_dir: &Path, name: &str, id: &str) -> Result<ShortLivedBackup, ShortLivedError> {
    validate_name(name)?;
    let found = list(data_dir, name).into_iter().find(|b| b.id == id);
    found.ok_or_else(|| ShortLivedError::NotFound(id.to_string()))
}

fn read_info(dir: &Path) -> Result<Info, ShortLivedError> {
    Ok(serde_json::from_slice(&fs::read(dir.join(INFO_FILE))?)?)
}

fn backup_of(id: String, dir: PathBuf, info: Info) -> ShortLivedBackup {
    ShortLivedBackup {
        installation: info.installation,
        id,
        dir,
        reason: info.reason,
        created_at: info.created_at,
        expires_at: info.expires_at,
        size: info.size,
    }
}

/// The time left until `expires_at`, in words (`6 days`, `5 hours`,
/// `less than an hour`).
pub fn time_left(expires_at: i64, now: i64) -> String {
    let left = (expires_at - now).max(0);
    let (days, hours) = (left / 86_400, left / 3_600);
    match (days, hours) {
        (0, 0) => "less than an hour".to_string(),
        (0, 1) => "1 hour".to_string(),
        (0, h) => format!("{h} hours"),
        (1, _) => "1 day".to_string(),
        (d, _) => format!("{d} days"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::installation::{create_installation, list_installations};

    fn temp_dir(tag: &str) -> PathBuf {
        let n = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mc-manager-short-lived-{tag}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: PathBuf, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn read(path: PathBuf) -> String {
        fs::read_to_string(path).unwrap()
    }

    /// Installation "Hub" with a mod, a world, a resource pack and a log.
    fn hub(data: &Path) -> PathBuf {
        let dir = create_installation(data, "Hub", "1.21.1", false)
            .unwrap()
            .dir(data);
        write(dir.join("mods/a.jar"), "mod a");
        write(dir.join("saves/Home/level.dat"), "home");
        write(dir.join("resourcepacks/p.zip"), "pack");
        write(dir.join("options.txt"), "fov:1");
        write(dir.join("logs/latest.log"), "log");
        dir
    }

    #[test]
    fn save_copies_the_whole_folder_but_logs_and_expires_in_a_week() {
        let data = temp_dir("save");
        let dir = hub(&data);
        let backup = save(&data, "Hub", "Before the assistant added B").unwrap();
        let files = backup.dir.join(FILES_DIR);
        assert_eq!(read(files.join("mods/a.jar")), "mod a");
        assert_eq!(read(files.join("saves/Home/level.dat")), "home");
        assert_eq!(read(files.join("resourcepacks/p.zip")), "pack");
        assert_eq!(read(files.join("options.txt")), "fov:1");
        assert!(!files.join("logs").exists());
        assert_eq!(backup.expires_at - backup.created_at, 7 * 24 * 3600);
        assert_eq!(backup.reason, "Before the assistant added B");
        assert!(dir.join("mods/a.jar").exists(), "the installation stays");
        assert_eq!(list_all(&data), vec![backup]);
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn restore_undoes_changes_and_keeps_the_replaced_state() {
        let data = temp_dir("restore");
        let dir = hub(&data);
        let backup = save(&data, "Hub", "Before the assistant changed things").unwrap();
        fs::remove_file(dir.join("mods/a.jar")).unwrap();
        write(dir.join("mods/b.jar"), "mod b");
        write(dir.join("saves/Home/level.dat"), "changed");

        let restored = restore(&data, "Hub", &backup.id).unwrap();
        assert_eq!(read(dir.join("mods/a.jar")), "mod a");
        assert!(!dir.join("mods/b.jar").exists());
        assert_eq!(read(dir.join("saves/Home/level.dat")), "home");
        let previous = restored.previous.expect("the replaced state is kept");
        assert_eq!(read(previous.dir.join("files/mods/b.jar")), "mod b");
        let ids: Vec<String> = list(&data, "Hub").into_iter().map(|b| b.id).collect();
        assert_eq!(ids, vec![previous.id], "the used backup is gone");
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn a_deleted_installation_comes_back() {
        let data = temp_dir("deleted");
        hub(&data);
        let backup = save_by_moving(&data, "Hub", "Before the assistant deleted it").unwrap();
        assert!(list_installations(&data).unwrap().is_empty());
        assert_eq!(read(backup.dir.join("files/mods/a.jar")), "mod a");

        let restored = restore(&data, "Hub", &backup.id).unwrap();
        assert!(restored.previous.is_none());
        let names: Vec<String> = list_installations(&data)
            .unwrap()
            .into_iter()
            .map(|i| i.name)
            .collect();
        assert_eq!(names, ["Hub"]);
        assert_eq!(
            read(installation_dir(&data, "Hub").join("logs/latest.log")),
            "log"
        );
        assert!(list_all(&data).is_empty());
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn expired_backups_are_pruned_and_fresh_ones_kept() {
        let data = temp_dir("prune");
        hub(&data);
        let backup = save(&data, "Hub", "x").unwrap();
        assert_eq!(prune_expired(&data, backup.expires_at - 1), 0);
        assert_eq!(list_all(&data).len(), 1);
        assert_eq!(prune_expired(&data, backup.expires_at), 1);
        assert!(list_all(&data).is_empty());
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn unfinished_and_stray_folders_are_ignored() {
        let data = temp_dir("stray");
        let base = root(&data).join("Hub");
        fs::create_dir_all(base.join("20250101T000000Z.part")).unwrap();
        fs::create_dir_all(base.join("notes")).unwrap();
        fs::create_dir_all(base.join("20250101T000000Z")).unwrap();
        assert!(list_all(&data).is_empty());
        assert_eq!(prune_expired(&data, i64::MAX), 0);
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn failures_are_typed_errors() {
        let data = temp_dir("errors");
        assert!(matches!(
            save(&data, "Missing", "x"),
            Err(ShortLivedError::Installation(InstallationError::NotFound(
                _
            )))
        ));
        assert!(matches!(
            save(&data, "../escape", "x"),
            Err(ShortLivedError::Installation(
                InstallationError::InvalidName { .. }
            ))
        ));
        hub(&data);
        assert!(matches!(
            restore(&data, "Hub", "20250101T000000Z"),
            Err(ShortLivedError::NotFound(_))
        ));
        let _lock = InstallationLock::acquire(&data, "Hub").unwrap();
        assert!(matches!(
            save(&data, "Hub", "x"),
            Err(ShortLivedError::Busy(_))
        ));
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn delete_removes_one_backup() {
        let data = temp_dir("delete");
        hub(&data);
        let backup = save(&data, "Hub", "x").unwrap();
        delete(&data, "Hub", &backup.id).unwrap();
        assert!(list_all(&data).is_empty());
        assert!(matches!(
            delete(&data, "Hub", &backup.id),
            Err(ShortLivedError::NotFound(_))
        ));
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn time_left_reads_naturally() {
        assert_eq!(time_left(100, 200), "less than an hour");
        assert_eq!(time_left(3_600, 0), "1 hour");
        assert_eq!(time_left(5 * 3_600, 0), "5 hours");
        assert_eq!(time_left(86_400 + 5, 0), "1 day");
        assert_eq!(time_left(7 * 86_400, 0), "7 days");
    }
}
