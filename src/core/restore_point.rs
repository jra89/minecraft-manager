//! Restore points: copies of an installation's mods, settings and worlds,
//! saved before a change that may break it.
//!
//! ```text
//! restore-points/{installation}/{stamp}/restore-point.json
//! restore-points/{installation}/{stamp}/{mods,config,server/config}/
//! restore-points/{installation}/{stamp}/{saves,server}/{world}/
//! ```
//!
//! The layout mirrors the installation, so a folder can also be copied back
//! by hand. Restore points are only deleted by the user; [`super::backup`]
//! covers the small configuration files instead.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::import::tree_size;
use super::{backup, disk_space, server_files};
use crate::model::installation::{self, installation_dir, Installation, InstallationError};

const INFO_FILE: &str = "restore-point.json";
/// Folders that belong to the installed mods.
const MOD_DIRS: [&str; 3] = ["mods", "config", "server/config"];
/// Worlds sit directly in `saves/` or `server/`; a server's `level-name`
/// may add a folder or two.
const MAX_WORLD_DEPTH: usize = 3;

/// Installations whose files must not be used right now.
static LOCKED: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

fn locked() -> MutexGuard<'static, BTreeSet<PathBuf>> {
    LOCKED.lock().unwrap_or_else(|e| e.into_inner())
}

/// Keeps the game and the server of an installation from starting while its
/// files are copied or replaced. Released on drop.
#[derive(Debug)]
pub struct InstallationLock(PathBuf);

impl InstallationLock {
    /// `None` when the installation is locked already.
    pub fn acquire(data_dir: &Path, name: &str) -> Option<Self> {
        let dir = installation_dir(data_dir, name);
        // Not `then_some`: it would build, and so drop and release, the lock
        // of whoever holds it.
        let free = locked().insert(dir.clone());
        free.then(|| Self(dir))
    }
}

impl Drop for InstallationLock {
    fn drop(&mut self) {
        locked().remove(&self.0);
    }
}

/// Whether an [`InstallationLock`] is held for the installation.
pub fn is_locked(data_dir: &Path, name: &str) -> bool {
    locked().contains(&installation_dir(data_dir, name))
}

#[derive(Debug, Error)]
pub enum RestoreError {
    #[error(transparent)]
    Installation(#[from] InstallationError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("the restore point cannot be read: {0}")]
    Info(#[from] serde_json::Error),
    #[error("there is no restore point {0:?}")]
    NotFound(String),
    #[error("'{0}' is already being changed")]
    Busy(String),
    /// Files were moved away and could not be moved back.
    #[error("going back stopped halfway ({cause}); the earlier files are in {}", .files.display())]
    Interrupted { cause: String, files: PathBuf },
}

/// A saved state of an installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorePoint {
    /// Folder name, unique within the installation.
    pub id: String,
    pub dir: PathBuf,
    /// What it was saved for, e.g. `Before adding NeoForge`.
    pub reason: String,
    /// Unix timestamp in seconds.
    pub created_at: i64,
    pub size: u64,
    /// Number of worlds in it.
    pub worlds: usize,
}

/// Contents of [`INFO_FILE`].
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Info {
    reason: String,
    created_at: i64,
    size: u64,
    worlds: usize,
    installation: Installation,
}

/// The result of [`restore`].
#[derive(Debug, Clone)]
pub struct Restored {
    pub installation: Installation,
    /// The state before going back, so that this can be undone.
    pub previous: RestorePoint,
}

/// Save the mods, settings and worlds of installation `name`. A failed copy
/// leaves nothing behind. The caller holds the [`InstallationLock`].
pub fn create(data_dir: &Path, name: &str, reason: &str) -> Result<RestorePoint, RestoreError> {
    let installation = installation::load_installation(data_dir, name)?;
    let source = installation.dir(data_dir);
    let worlds = find_worlds(&source)?;
    let items = mod_dirs().chain(worlds.iter().cloned());
    disk_space::ensure(data_dir, next_size(data_dir, name)?)?;
    let target = Target::new(data_dir, name)?;
    let staging = target.staging("part");
    let copied = copy_items(&source, &staging, items)
        .and_then(|()| {
            let size = tree_size(&staging).0;
            target.write_info(&staging, reason, &installation, size, worlds.len())
        })
        .and_then(|info| Ok((fs::rename(&staging, &target.dir)?, info)));
    match copied {
        Ok(((), info)) => Ok(target.point(info)),
        Err(err) => {
            remove_leftover(&staging);
            Err(err)
        }
    }
}

/// How large a restore point of installation `name` would be now.
pub fn next_size(data_dir: &Path, name: &str) -> io::Result<u64> {
    let source = installation_dir(data_dir, name);
    let items: Vec<PathBuf> = mod_dirs().chain(find_worlds(&source)?).collect();
    Ok(size_of(&source, &items))
}

/// The part of [`next_size`] that is not worlds.
pub(super) fn mods_size(data_dir: &Path, name: &str) -> u64 {
    let items: Vec<PathBuf> = mod_dirs().collect();
    size_of(&installation_dir(data_dir, name), &items)
}

fn worlds_in(point: &RestorePoint, wanted: bool) -> io::Result<Vec<PathBuf>> {
    if wanted {
        find_worlds(&point.dir)
    } else {
        Ok(Vec::new())
    }
}

fn size_of(root: &Path, items: &[PathBuf]) -> u64 {
    items.iter().map(|item| tree_size(&root.join(item)).0).sum()
}

/// The restore points of installation `name`, newest first.
pub fn list(data_dir: &Path, name: &str) -> io::Result<Vec<RestorePoint>> {
    let entries = match fs::read_dir(points_dir(data_dir, name)) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut points = Vec::new();
    for entry in entries {
        let entry = entry?;
        let id = entry.file_name().to_string_lossy().into_owned();
        // Unfinished copies have an extension.
        if id.contains('.') || backup::parse_backup_stamp(&id).is_none() {
            continue;
        }
        let dir = entry.path();
        match read_info(&dir) {
            Ok(info) => points.push(Target { id, dir }.point(info)),
            Err(err) => {
                tracing::warn!(path = %dir.display(), error = %err, "skipping a restore point")
            }
        }
    }
    let age = |p: &RestorePoint| (p.created_at, p.id.len(), p.id.clone());
    points.sort_by_key(|p| std::cmp::Reverse(age(p)));
    Ok(points)
}

/// Delete one restore point.
pub fn delete(data_dir: &Path, name: &str, id: &str) -> Result<(), RestoreError> {
    Ok(fs::remove_dir_all(find(data_dir, name, id)?.dir)?)
}

/// Bring installation `name` back to restore point `id`: its mods, their
/// settings, the Minecraft version and the mod loader, and with
/// `with_worlds` also the worlds saved in it. The replaced files become a
/// new restore point. When this fails, the installation stays as it was.
pub fn restore(
    data_dir: &Path,
    name: &str,
    id: &str,
    with_worlds: bool,
) -> Result<Restored, RestoreError> {
    let _lock = InstallationLock::acquire(data_dir, name)
        .ok_or_else(|| RestoreError::Busy(name.to_string()))?;
    let point = find(data_dir, name, id)?;
    let worlds = worlds_in(&point, with_worlds)?;
    let items: Vec<PathBuf> = mod_dirs().chain(worlds).collect();
    disk_space::ensure(data_dir, size_of(&point.dir, &items))?;
    restore_locked(data_dir, name, id, with_worlds)
}

/// Undo a half-finished change with the restore point saved for it. Neither
/// that nor the half-finished state is of use afterwards, so both are deleted.
/// The caller holds the [`InstallationLock`].
pub(super) fn roll_back(
    data_dir: &Path,
    name: &str,
    point: &RestorePoint,
) -> Result<(), RestoreError> {
    let restored = restore_locked(data_dir, name, &point.id, false)?;
    remove_leftover(&restored.previous.dir);
    remove_leftover(&point.dir);
    Ok(())
}

/// [`restore`] for callers that hold the [`InstallationLock`].
/// Does not check the disk space: undoing a failed update must be tried even
/// when little is left.
pub(super) fn restore_locked(
    data_dir: &Path,
    name: &str,
    id: &str,
    with_worlds: bool,
) -> Result<Restored, RestoreError> {
    let point = find(data_dir, name, id)?;
    let saved = read_info(&point.dir)?.installation;
    let current = installation::load_installation(data_dir, name)?;
    let live = current.dir(data_dir);
    let worlds = worlds_in(&point, with_worlds)?;
    let items: Vec<PathBuf> = mod_dirs().chain(worlds.iter().cloned()).collect();

    // The restore point is copied, the current files are only moved: going
    // back needs no more free space than the restore point itself.
    let target = Target::new(data_dir, name)?;
    let (incoming, outgoing) = (target.staging("new"), target.staging("part"));
    let prepared = copy_items(&point.dir, &incoming, items.iter().cloned()).and_then(|()| {
        let reason = format!("Before going back to \"{}\"", point.reason);
        let replaced = worlds.iter().filter(|w| live.join(w).exists()).count();
        let size = size_of(&live, &items);
        target.write_info(&outgoing, &reason, &current, size, replaced)
    });
    let info = match prepared {
        Ok(info) => info,
        Err(err) => {
            remove_leftover(&incoming);
            remove_leftover(&outgoing);
            return Err(err);
        }
    };

    let mut moves = Vec::new();
    for item in &items {
        if live.join(item).exists() {
            moves.push((live.join(item), outgoing.join(item)));
        }
        if incoming.join(item).exists() {
            moves.push((incoming.join(item), live.join(item)));
        }
    }
    moves.push((outgoing.clone(), target.dir.clone()));

    let mut restored = current.clone();
    restored.mods = saved.mods;
    restored.mc_version = saved.mc_version;
    restored.loader = saved.loader;
    let swapped = move_all(&moves).and_then(|()| {
        installation::save_installation(data_dir, &mut restored)
            .map_err(|err| undo(&moves, err.into()))
    });
    remove_leftover(&incoming);
    if let Err(err) = swapped {
        if !matches!(err, RestoreError::Interrupted { .. }) {
            remove_leftover(&outgoing);
        }
        return Err(err);
    }
    if (&restored.mc_version, &restored.loader) != (&current.mc_version, &current.loader) {
        if let Err(err) = server_files::forget_server_jar(data_dir, &restored) {
            tracing::warn!(installation = name, error = %err, "could not remove the server files");
        }
    }
    Ok(Restored {
        installation: restored,
        previous: target.point(info),
    })
}

/// Rename every `(from, to)` in order, or none of them.
fn move_all(moves: &[(PathBuf, PathBuf)]) -> Result<(), RestoreError> {
    for (done, (from, to)) in moves.iter().enumerate() {
        let parent = to.parent().map_or(Ok(()), fs::create_dir_all);
        if let Err(err) = parent.and_then(|()| fs::rename(from, to)) {
            return Err(undo(&moves[..done], err.into()));
        }
    }
    Ok(())
}

/// Revert finished `moves`. Returns `cause`, or where the files are when
/// that fails.
fn undo(moves: &[(PathBuf, PathBuf)], cause: RestoreError) -> RestoreError {
    for (from, to) in moves.iter().rev() {
        if let Err(err) = fs::rename(to, from) {
            tracing::error!(from = %to.display(), to = %from.display(), error = %err, "could not move files back");
            return RestoreError::Interrupted {
                cause: cause.to_string(),
                files: to.clone(),
            };
        }
    }
    cause
}

/// Where a new restore point goes.
struct Target {
    id: String,
    dir: PathBuf,
}

impl Target {
    fn new(data_dir: &Path, name: &str) -> io::Result<Self> {
        let base = points_dir(data_dir, name);
        fs::create_dir_all(&base)?;
        let (stamp, _) = backup::backup_stamp_at(SystemTime::now());
        let dir = backup::free_dir(&base, &stamp);
        let id = dir.file_name().unwrap_or_default();
        Ok(Self {
            id: id.to_string_lossy().into_owned(),
            dir,
        })
    }

    /// A folder next to the final one, ignored by [`list`].
    fn staging(&self, extension: &str) -> PathBuf {
        self.dir.with_extension(extension)
    }

    /// Write the [`INFO_FILE`] into `dir`.
    fn write_info(
        &self,
        dir: &Path,
        reason: &str,
        installation: &Installation,
        size: u64,
        worlds: usize,
    ) -> Result<Info, RestoreError> {
        let (_, created_at) = backup::backup_stamp_at(SystemTime::now());
        let info = Info {
            reason: reason.to_string(),
            created_at,
            size,
            worlds,
            installation: installation.clone(),
        };
        fs::create_dir_all(dir)?;
        fs::write(dir.join(INFO_FILE), serde_json::to_string_pretty(&info)?)?;
        Ok(info)
    }

    fn point(self, info: Info) -> RestorePoint {
        RestorePoint {
            id: self.id,
            dir: self.dir,
            reason: info.reason,
            created_at: info.created_at,
            size: info.size,
            worlds: info.worlds,
        }
    }
}

fn points_dir(data_dir: &Path, name: &str) -> PathBuf {
    data_dir.join("restore-points").join(name)
}

fn find(data_dir: &Path, name: &str, id: &str) -> Result<RestorePoint, RestoreError> {
    let found = list(data_dir, name)?.into_iter().find(|p| p.id == id);
    found.ok_or_else(|| RestoreError::NotFound(id.to_string()))
}

fn read_info(dir: &Path) -> Result<Info, RestoreError> {
    Ok(serde_json::from_slice(&fs::read(dir.join(INFO_FILE))?)?)
}

fn mod_dirs() -> impl Iterator<Item = PathBuf> {
    MOD_DIRS.iter().map(PathBuf::from)
}

/// Remove an unfinished copy, if there is one.
pub(super) fn remove_leftover(dir: &Path) {
    match fs::remove_dir_all(dir) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => {
            tracing::warn!(path = %dir.display(), error = %err, "could not remove an unfinished copy");
        }
        _ => {}
    }
}

/// The folders with a `level.dat`, relative to `root`.
fn find_worlds(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for dir in ["saves", "server"] {
        find_worlds_below(root, Path::new(dir), MAX_WORLD_DEPTH, &mut found)?;
    }
    Ok(found)
}

fn find_worlds_below(
    root: &Path,
    rel: &Path,
    depth: usize,
    found: &mut Vec<PathBuf>,
) -> io::Result<()> {
    let dir = root.join(rel);
    if depth == 0 || !dir.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(&dir)? {
        let rel = rel.join(entry?.file_name());
        let path = root.join(&rel);
        if path.join("level.dat").is_file() {
            found.push(rel);
        } else if path.is_dir() {
            find_worlds_below(root, &rel, depth - 1, found)?;
        }
    }
    Ok(())
}

/// Copy those `items` that exist in `from`.
fn copy_items(
    from: &Path,
    to: &Path,
    items: impl Iterator<Item = PathBuf>,
) -> Result<(), RestoreError> {
    for item in items {
        if from.join(&item).exists() {
            copy_tree(&from.join(&item), &to.join(&item))?;
        }
    }
    Ok(())
}

/// Copy a folder tree. Links are refused: following one could copy
/// unrelated files or never end.
pub(super) fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let target = to.join(entry.file_name());
        if kind.is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is a link", entry.path().display()),
            ));
        } else if kind.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::installation::{create_installation, save_installation, ModLoader};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("mc-manager-restore-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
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

    /// Installation "Hub" with a mod, a setting and worlds; returns its
    /// folder.
    fn hub(data: &Path) -> PathBuf {
        let dir = create_installation(data, "Hub", "1.21.1", true)
            .unwrap()
            .dir(data);
        write(dir.join("mods/a.jar"), "old mod");
        write(dir.join("config/a.toml"), "old setting");
        write(dir.join("saves/Home/level.dat"), "old home");
        write(dir.join("saves/Home/region/r.0.0.mca"), "old blocks");
        write(dir.join("saves/notes.txt"), "not a world");
        write(dir.join("server/worlds/second/level.dat"), "old server");
        write(dir.join("server/libraries/a/b/c.jar"), "jar");
        dir
    }

    /// Change everything [`hub`] made.
    fn change(data: &Path, dir: &Path) {
        fs::remove_file(dir.join("mods/a.jar")).unwrap();
        write(dir.join("mods/b.jar"), "new mod");
        write(dir.join("config/a.toml"), "new setting");
        write(dir.join("saves/Home/level.dat"), "new home");
        write(dir.join("saves/Home/extra.dat"), "new");
        write(dir.join("saves/Later/level.dat"), "later");
        write(dir.join("server/server.jar"), "jar");
        let mut inst = installation::load_installation(data, "Hub").unwrap();
        inst.mc_version = "1.21.4".into();
        inst.loader = Some(ModLoader {
            kind: "neoforge".into(),
            version: None,
        });
        save_installation(data, &mut inst).unwrap();
    }

    #[test]
    fn going_back_restores_everything_and_can_be_undone() {
        let data = temp_dir("back");
        let dir = hub(&data);
        let point = create(&data, "Hub", "Before updating A").unwrap();
        assert_eq!(point.worlds, 2);
        assert!(!point.dir.join("server/libraries").exists());
        let bytes = "old mod".len() + "old setting".len() + "old homeold blocksold server".len();
        assert_eq!(point.size, bytes as u64);
        change(&data, &dir);

        let back = restore(&data, "Hub", &point.id, true).unwrap();
        assert_eq!(read(dir.join("mods/a.jar")), "old mod");
        assert!(!dir.join("mods/b.jar").exists());
        assert_eq!(read(dir.join("config/a.toml")), "old setting");
        assert_eq!(read(dir.join("saves/Home/level.dat")), "old home");
        assert!(!dir.join("saves/Home/extra.dat").exists());
        assert_eq!(read(dir.join("saves/Later/level.dat")), "later");
        assert_eq!(back.installation.mc_version, "1.21.1");
        assert_eq!(back.installation.loader, None);
        assert!(!dir.join("server/server.jar").exists(), "for 1.21.4");

        // Both are listed, the newest first, and nothing unfinished is left.
        let ids = |points: Vec<RestorePoint>| points.into_iter().map(|p| p.id).collect::<Vec<_>>();
        assert_eq!(
            ids(list(&data, "Hub").unwrap()),
            [back.previous.id.clone(), point.id.clone()]
        );
        let folders = fs::read_dir(points_dir(&data, "Hub")).unwrap();
        assert_eq!(folders.count(), 2);

        restore(&data, "Hub", &back.previous.id, true).unwrap();
        assert_eq!(read(dir.join("mods/b.jar")), "new mod");
        assert_eq!(read(dir.join("saves/Home/extra.dat")), "new");
        let inst = installation::load_installation(&data, "Hub").unwrap();
        assert_eq!(inst.mc_version, "1.21.4");

        delete(&data, "Hub", &point.id).unwrap();
        assert!(!point.dir.exists());
        let gone = restore(&data, "Hub", &point.id, true);
        assert!(matches!(gone, Err(RestoreError::NotFound(_))));
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn worlds_can_stay_as_they_are() {
        let data = temp_dir("worlds");
        let dir = hub(&data);
        let point = create(&data, "Hub", "x").unwrap();
        change(&data, &dir);
        let back = restore(&data, "Hub", &point.id, false).unwrap();
        assert_eq!(read(dir.join("mods/a.jar")), "old mod");
        assert_eq!(read(dir.join("saves/Home/level.dat")), "new home");
        assert_eq!(back.previous.worlds, 0);
        let _ = fs::remove_dir_all(&data);
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_copy_leaves_nothing_behind() {
        let data = temp_dir("fail");
        let world = hub(&data).join("saves/Home");
        std::os::unix::fs::symlink(&world, world.join("loop")).unwrap();
        let err = create(&data, "Hub", "x").unwrap_err();
        assert!(err.to_string().contains("is a link"), "{err}");
        assert_eq!(fs::read_dir(points_dir(&data, "Hub")).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&data);
    }

    /// A world with a huge sparse file, which takes no real space.
    #[cfg(target_os = "linux")]
    #[test]
    fn nothing_is_copied_when_it_would_fill_the_disk() {
        let data = temp_dir("space");
        let dir = hub(&data);
        let point = create(&data, "Hub", "x").unwrap();
        for world in [&dir, &point.dir] {
            let huge = fs::File::create(world.join("saves/Home/huge")).unwrap();
            huge.set_len(8 << 40).unwrap();
        }
        assert!(next_size(&data, "Hub").unwrap() > 8 << 40);
        for failed in [
            create(&data, "Hub", "y").map(|_| ()),
            restore(&data, "Hub", &point.id, true).map(|_| ()),
        ] {
            let err = failed.unwrap_err().to_string();
            assert!(
                err.contains("not enough disk space: this needs 8.0 TB"),
                "{err}"
            );
        }
        assert_eq!(list(&data, "Hub").unwrap(), std::slice::from_ref(&point));
        // Without the worlds it fits.
        restore(&data, "Hub", &point.id, false).unwrap();
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn a_failed_restore_changes_nothing() {
        let data = temp_dir("restore-fail");
        let dir = hub(&data);
        let point = create(&data, "Hub", "x").unwrap();
        change(&data, &dir);
        // The manifest cannot be replaced by a file any more.
        let manifest = dir.join(installation::MANIFEST_FILE);
        let text = read(manifest.clone());
        let part = fs::read_dir(&dir).unwrap().count();
        let block = |on: bool| {
            let pid = std::process::id();
            let tmp = dir.join(format!("{}.tmp.{pid}", installation::MANIFEST_FILE));
            if on {
                fs::create_dir_all(tmp.join("x")).unwrap();
            } else {
                fs::remove_dir_all(tmp).unwrap();
            }
        };
        block(true);
        restore(&data, "Hub", &point.id, true).unwrap_err();
        block(false);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), part);
        assert_eq!(read(manifest), text);
        assert_eq!(read(dir.join("mods/b.jar")), "new mod");
        assert_eq!(read(dir.join("saves/Home/level.dat")), "new home");
        assert_eq!(list(&data, "Hub").unwrap(), [point]);
        assert_eq!(fs::read_dir(points_dir(&data, "Hub")).unwrap().count(), 1);
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn the_lock_is_exclusive_and_released_on_drop() {
        let data = Path::new("/lock-test");
        let lock = InstallationLock::acquire(data, "A").unwrap();
        assert!(is_locked(data, "A"));
        assert!(!is_locked(data, "B"));
        assert!(InstallationLock::acquire(data, "A").is_none());
        assert!(is_locked(data, "A"), "a refused attempt releases nothing");
        let busy = restore(data, "A", "x", true);
        assert!(matches!(busy, Err(RestoreError::Busy(_))));
        drop(lock);
        assert!(!is_locked(data, "A"));
    }
}
