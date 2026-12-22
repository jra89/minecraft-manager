//! Updates installed mods together with the mods they need.
//!
//! [`plan_updates`] only looks things up, so the user can decide first.
//! [`apply_updates`] downloads every file, saves a restore point and only
//! then replaces files; a failure brings the installation back.

use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::path::Path;

use thiserror::Error;

use super::disk_space;
use super::mod_install::{
    self, check_one_outdated, entry_slug, fetch_verified, missing_required_note,
    LatestVersionSource, ModInstallError, OutdatedMod, UpdateStatus,
};
use super::restore_point::{self, InstallationLock, RestoreError, RestorePoint};
use crate::model::installation::{self, Installation, InstallationError, ModEntry};
use crate::mods::catalog::{Catalog, CatalogVersionFile};

/// Downloads are kept here, inside the installation, until all are complete.
const STAGING_DIR: &str = ".update";

#[derive(Debug, Error)]
pub enum UpdateError {
    #[error(transparent)]
    Installation(#[from] InstallationError),
    #[error("'{0}' is already being changed")]
    Busy(String),
    #[error("{0} was changed in the meantime; check for updates again")]
    Outdated(String),
    #[error("{name} could not be downloaded: {source}")]
    Download {
        name: String,
        #[source]
        source: ModInstallError,
    },
    #[error(transparent)]
    Space(std::io::Error),
    #[error("the restore point could not be saved: {0}")]
    RestorePoint(#[source] RestoreError),
    #[error("{name} could not be installed: {source}")]
    Install {
        name: String,
        #[source]
        source: ModInstallError,
    },
    /// The only failure that leaves changed files.
    #[error("{cause}, and undoing the update failed too ({undo}). Go back to the restore point \"{reason}\"")]
    Unfinished {
        cause: Box<UpdateError>,
        undo: RestoreError,
        reason: String,
    },
}

impl UpdateError {
    /// The error together with what it means for the installation.
    pub fn explain(&self) -> String {
        match self {
            Self::Unfinished { .. } => self.to_string(),
            _ => format!("nothing was updated: {self}"),
        }
    }
}

/// One installed mod and the file that replaces it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModUpdate {
    pub installed: ModEntry,
    pub file: CatalogVersionFile,
}

impl ModUpdate {
    /// The update `report` found, if any.
    pub fn from_report(report: &OutdatedMod) -> Option<Self> {
        let file = report.latest_file.clone().filter(|_| report.is_outdated());
        Some(Self {
            installed: report.entry.clone(),
            file: file?,
        })
    }

    /// The manifest entry after the update. Source and file name stay, so
    /// that the file is replaced instead of added.
    fn entry(&self) -> ModEntry {
        ModEntry {
            version_number: self.file.version_number.clone(),
            ..self.installed.clone()
        }
    }
}

/// Everything an update changes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdatePlan {
    /// The mods the user asked to update.
    pub requested: Vec<ModUpdate>,
    /// Installed mods those need, with a newer version.
    pub required: Vec<ModUpdate>,
    /// Mods those need that are not installed yet.
    pub added: Vec<CatalogVersionFile>,
    /// Needed mods that could not be found.
    pub missing: Vec<String>,
    /// Installed mods those need whose newest version is unknown.
    pub unchecked: Vec<String>,
}

impl UpdatePlan {
    /// What the restore point is saved for.
    fn reason(&self) -> String {
        match self.requested.as_slice() {
            [only] => format!("Before updating {}", only.installed.project_name),
            many => format!("Before updating {} mods", many.len()),
        }
    }

    /// The changes in plain words, one line each.
    pub fn lines(&self) -> Vec<String> {
        let change = |update: &ModUpdate, note: &str| {
            format!(
                "{} {} to {}{note}",
                update.installed.project_name,
                update.installed.version_number,
                update.file.version_number
            )
        };
        let requested = self.requested.iter().map(|update| change(update, ""));
        let required = self.required.iter();
        let required = required.map(|update| change(update, " (needed)"));
        let added = self.added.iter().map(|file| {
            format!(
                "{} {} (needed, new)",
                file.project_name, file.version_number
            )
        });
        requested.chain(required).chain(added).collect()
    }

    /// What the user should know about mods this plan cannot handle.
    pub fn warnings(&self) -> String {
        let mut text = missing_required_note(&self.missing);
        if !self.unchecked.is_empty() {
            text.push_str(&format!(
                " Needed mods that could not be checked for updates: {}.",
                self.unchecked.join(", ")
            ));
        }
        text.trim_start().to_string()
    }
}

/// Find out what updating `requested` takes: the mods they need, directly or
/// through others, are updated too, or added when they are not installed.
/// `catalog` offers files for the installation's mod loader.
pub async fn plan_updates(
    installation: &Installation,
    requested: Vec<ModUpdate>,
    catalog: &Catalog,
    source: &dyn LatestVersionSource,
) -> UpdatePlan {
    let find = |slug: &str| {
        let mut mods = installation.mods.iter();
        mods.find(|entry| entry_slug(entry).as_deref() == Some(slug))
    };
    // The same mod can be installed from another source.
    let find_title = |title: &str| {
        let mut mods = installation.mods.iter();
        mods.find(|entry| entry.project_name.eq_ignore_ascii_case(title))
    };
    let slug_of = |file: &CatalogVersionFile| entry_slug(&file.mod_entry());
    // Slugs and ids that are dealt with, and the installed files.
    let mut seen: BTreeSet<String> = requested
        .iter()
        .flat_map(|update| [entry_slug(&update.installed), slug_of(&update.file)])
        .flatten()
        .collect();
    let mut seen_files: BTreeSet<String> = requested
        .iter()
        .map(|update| update.installed.file.clone())
        .collect();
    let mut queue: VecDeque<CatalogVersionFile> =
        requested.iter().map(|update| update.file.clone()).collect();
    let mut plan = UpdatePlan {
        requested,
        ..Default::default()
    };

    while let Some(parent) = queue.pop_front() {
        for slug in &parent.dependencies {
            if !seen.insert(slug.clone()) {
                continue;
            }
            let mut installed = find(slug);
            if installed.is_none() {
                let version = Some(installation.mc_version.as_str());
                let file = match catalog.dependency_file(&parent, slug, version).await {
                    Ok(file) => file,
                    Err(name) => {
                        plan.missing.push(name);
                        continue;
                    }
                };
                let known = slug_of(&file);
                installed = known
                    .as_deref()
                    .and_then(find)
                    .or_else(|| find_title(&file.project_name));
                if installed.is_none() {
                    if known.is_none_or(|known| known == *slug || seen.insert(known)) {
                        plan.added.push(file.clone());
                        queue.push_back(file);
                    }
                    continue;
                }
            }
            let Some(entry) = installed.filter(|e| seen_files.insert(e.file.clone())) else {
                continue;
            };
            let report = check_one_outdated(entry, installation, source).await;
            if report.status == UpdateStatus::Unknown {
                plan.unchecked.push(entry.project_name.clone());
            }
            plan.required.extend(ModUpdate::from_report(&report));
            queue.extend(report.latest_file);
        }
    }
    plan
}

/// Disk space [`apply_updates`] needs: the restore point, every file as a
/// download and as a copy, and room to put the old mods back if it fails.
pub fn space_needed(data_dir: &Path, name: &str, plan: &UpdatePlan) -> std::io::Result<u64> {
    let updates = plan.requested.iter().chain(&plan.required);
    let files = updates.map(|update| &update.file).chain(&plan.added);
    let downloads = files.fold(0u64, |sum, file| {
        sum.saturating_add(file.size_bytes.unwrap_or(0))
    });
    let backup = restore_point::next_size(data_dir, name)?;
    let undo = restore_point::mods_size(data_dir, name);
    Ok(downloads.saturating_mul(2).saturating_add(backup + undo))
}

/// What [`apply_updates`] did.
#[derive(Debug, Clone)]
pub struct AppliedUpdate {
    pub installation: Installation,
    /// The state before, to go back to.
    pub restore_point: RestorePoint,
    plan: UpdatePlan,
}

impl AppliedUpdate {
    /// The result in plain words, for the UI and the chat.
    pub fn summary(&self) -> String {
        let mut text = format!(
            "Updated in '{}': {}.",
            self.installation.name,
            self.plan.lines().join(", ")
        );
        for note in [
            self.plan.warnings(),
            format!(
                "If something stops working, go back to the restore point \"{}\".",
                self.restore_point.reason
            ),
        ] {
            if !note.is_empty() {
                text.push(' ');
                text.push_str(&note);
            }
        }
        text
    }
}

/// Carry out `plan` (blocking). `download` fetches a URL to a path.
pub fn apply_updates(
    data_dir: &Path,
    name: &str,
    plan: UpdatePlan,
    download: impl FnMut(&str, &Path) -> Result<(), ModInstallError>,
) -> Result<AppliedUpdate, UpdateError> {
    let _lock = InstallationLock::acquire(data_dir, name)
        .ok_or_else(|| UpdateError::Busy(name.to_string()))?;
    let current = installation::load_installation(data_dir, name)?;
    let mut updates = plan.requested.iter().chain(&plan.required);
    if let Some(stale) = updates.find(|update| !current.mods.contains(&update.installed)) {
        return Err(UpdateError::Outdated(stale.installed.project_name.clone()));
    }
    space_needed(data_dir, name, &plan)
        .and_then(|needed| disk_space::ensure(data_dir, needed))
        .map_err(UpdateError::Space)?;
    let staging = current.dir(data_dir).join(STAGING_DIR);
    restore_point::remove_leftover(&staging);
    let applied = apply_staged(data_dir, name, plan, &staging, download);
    restore_point::remove_leftover(&staging);
    applied
}

fn apply_staged(
    data_dir: &Path,
    name: &str,
    plan: UpdatePlan,
    staging: &Path,
    mut download: impl FnMut(&str, &Path) -> Result<(), ModInstallError>,
) -> Result<AppliedUpdate, UpdateError> {
    let added = plan.added.iter().map(|file| (file.mod_entry(), file));
    let updated = plan.requested.iter().chain(&plan.required);
    let files: Vec<(ModEntry, &CatalogVersionFile)> = added
        .chain(updated.map(|update| (update.entry(), &update.file)))
        .collect();

    for (index, (entry, file)) in files.iter().enumerate() {
        fs::create_dir_all(staging)
            .map_err(ModInstallError::from)
            .and_then(|()| {
                let path = staging.join(index.to_string());
                fetch_verified(&file.download_url, file.sha512, &path, &mut download)
            })
            .map_err(|source| UpdateError::Download {
                name: entry.project_name.clone(),
                source,
            })?;
    }

    let restore_point =
        restore_point::create(data_dir, name, &plan.reason()).map_err(UpdateError::RestorePoint)?;
    let installed = files
        .iter()
        .enumerate()
        .try_for_each(|(index, (entry, file))| {
            let copy = |_: &str, to: &Path| {
                fs::copy(staging.join(index.to_string()), to)?;
                Ok(())
            };
            mod_install::add_mod(
                data_dir,
                name,
                entry.clone(),
                &file.download_url,
                None,
                copy,
            )
            .map(|_| ())
            .map_err(|source| UpdateError::Install {
                name: entry.project_name.clone(),
                source,
            })
        });
    if let Err(cause) = installed {
        return Err(roll_back(data_dir, name, &restore_point, cause));
    }
    Ok(AppliedUpdate {
        installation: installation::load_installation(data_dir, name)?,
        restore_point,
        plan,
    })
}

/// Undo a half-finished update. Both restore points are then of no use.
fn roll_back(data_dir: &Path, name: &str, point: &RestorePoint, cause: UpdateError) -> UpdateError {
    match restore_point::restore_locked(data_dir, name, &point.id, false) {
        Ok(restored) => {
            restore_point::remove_leftover(&restored.previous.dir);
            restore_point::remove_leftover(&point.dir);
            cause
        }
        Err(undo) => UpdateError::Unfinished {
            cause: Box::new(cause),
            undo,
            reason: point.reason.clone(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::installation::{create_installation, save_installation, ModSource};
    use crate::mods::catalog::{CatalogHit, CatalogKind, CatalogSource};
    use async_trait::async_trait;
    use std::path::PathBuf;
    use std::sync::Arc;

    /// Version "2" of `name` (slug: lower case), needing `dependencies`.
    fn file(name: &str, dependencies: &[&str]) -> CatalogVersionFile {
        CatalogVersionFile {
            file_name: format!("{name}-2.jar"),
            download_url: format!("http://fake/{name}"),
            version_number: "2".into(),
            display_name: None,
            game_versions: vec!["1.21.1".into()],
            loaders: Vec::new(),
            size_bytes: None,
            sha512: None,
            source: ModSource::Modrinth {
                slug: name.to_lowercase(),
            },
            project_name: name.into(),
            dependencies: dependencies.iter().map(|d| d.to_string()).collect(),
        }
    }

    fn entry(name: &str, version: &str) -> ModEntry {
        ModEntry {
            file: format!("{name}-{version}.jar"),
            version_number: version.into(),
            ..file(name, &[]).mod_entry()
        }
    }

    /// Both the catalog and the update check, over the same files.
    #[derive(Clone)]
    struct Fake(Vec<CatalogVersionFile>);

    impl Fake {
        fn get(&self, slug: &str) -> Vec<CatalogVersionFile> {
            let mine = |f: &&CatalogVersionFile| f.project_name.eq_ignore_ascii_case(slug);
            self.0.iter().filter(mine).cloned().collect()
        }
    }

    #[async_trait]
    impl CatalogSource for Fake {
        fn name(&self) -> &'static str {
            "Modrinth"
        }
        async fn search(&self, _: &str, _: Option<&str>, _: CatalogKind) -> Vec<CatalogHit> {
            Vec::new()
        }
        async fn get_versions(&self, hit: &CatalogHit) -> Vec<CatalogVersionFile> {
            self.get(&hit.version_key)
        }
    }

    #[async_trait]
    impl LatestVersionSource for Fake {
        fn source_available(&self, entry: &ModEntry) -> bool {
            entry.project_name != "Hidden"
        }
        async fn latest_versions(&self, entry: &ModEntry, _: &str) -> Vec<CatalogVersionFile> {
            self.get(&entry.project_name)
        }
    }

    async fn plan(files: &[CatalogVersionFile], mods: &[ModEntry]) -> UpdatePlan {
        let fake = Fake(files.to_vec());
        let mut inst = Installation::new("Hub", "1.21.1", false);
        inst.mods = mods.to_vec();
        let requested = vec![ModUpdate {
            installed: mods[0].clone(),
            file: files[0].clone(),
        }];
        let catalog = Catalog::new(vec![Arc::new(fake.clone())]);
        plan_updates(&inst, requested, &catalog, &fake).await
    }

    #[tokio::test]
    async fn the_plan_follows_what_the_new_version_needs() {
        let files = [
            file("Colony", &["structure", "library", "ghost", "hidden"]),
            file("Structure", &["core", "colony"]),
            file("Library", &["deep"]),
            file("Core", &["structure"]),
            file("Deep", &[]),
            file("Unrelated", &[]),
        ];
        let mods = [
            entry("Colony", "1"),
            entry("Structure", "2"),
            entry("Core", "1"),
            entry("Hidden", "1"),
            entry("Unrelated", "1"),
        ];
        let plan = plan(&files, &mods).await;
        assert_eq!(
            plan.lines(),
            [
                "Colony 1 to 2",
                "Core 1 to 2 (needed)", // through Structure, which is current
                "Library 2 (needed, new)",
                "Deep 2 (needed, new)",
            ]
        );
        assert_eq!(plan.missing, ["ghost"]);
        assert_eq!(plan.unchecked, ["Hidden"]);
        assert!(plan.warnings().contains("ghost") && plan.warnings().contains("Hidden"));
    }

    #[tokio::test]
    async fn a_needed_mod_from_another_source_is_not_added_twice() {
        let files = [file("Colony", &["structure"]), file("Structure", &[])];
        let mut structure = entry("Structure", "1");
        structure.source = ModSource::CurseForge { id: 7 };
        let plan = plan(&files, &[entry("Colony", "1"), structure]).await;
        assert!(plan.added.is_empty());
        assert_eq!(plan.required.len(), 1);
        assert_eq!(
            plan.required[0].entry().source,
            ModSource::CurseForge { id: 7 }
        );
    }

    /// "Hub" with Colony 1 and Core 1 and a world, and the plan to update
    /// both and add Library.
    fn hub(tag: &str) -> (PathBuf, PathBuf, UpdatePlan) {
        let data =
            std::env::temp_dir().join(format!("mc-manager-update-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&data);
        let mut inst = create_installation(&data, "Hub", "1.21.1", false).unwrap();
        let dir = inst.dir(&data);
        inst.mods = vec![entry("Colony", "1"), entry("Core", "1")];
        for entry in &inst.mods {
            fs::write(dir.join("mods").join(&entry.file), "old").unwrap();
        }
        fs::create_dir_all(dir.join("saves/Home")).unwrap();
        fs::write(dir.join("saves/Home/level.dat"), "home").unwrap();
        save_installation(&data, &mut inst).unwrap();
        let update = |name: &str| ModUpdate {
            installed: entry(name, "1"),
            file: file(name, &[]),
        };
        let plan = UpdatePlan {
            requested: vec![update("Colony")],
            required: vec![update("Core")],
            added: vec![file("Library", &[])],
            ..Default::default()
        };
        (data, dir, plan)
    }

    fn fetch(url: &str, to: &Path) -> Result<(), ModInstallError> {
        Ok(fs::write(to, url)?)
    }

    /// Names, versions and file contents of the installed mods.
    fn mods(data: &Path) -> Vec<String> {
        let inst = installation::load_installation(data, "Hub").unwrap();
        let dir = inst.dir(data).join("mods");
        let count = fs::read_dir(&dir).unwrap().count();
        assert_eq!(count, inst.mods.len(), "no stray files");
        let show = |m: &ModEntry| {
            let content = fs::read_to_string(dir.join(&m.file)).unwrap();
            format!("{} {} {content}", m.project_name, m.version_number)
        };
        inst.mods.iter().map(show).collect()
    }

    const OLD: [&str; 2] = ["Colony 1 old", "Core 1 old"];

    #[test]
    fn updates_everything_and_can_go_back() {
        let (data, dir, plan) = hub("ok");
        let applied = apply_updates(&data, "Hub", plan.clone(), fetch).unwrap();
        assert_eq!(
            mods(&data),
            [
                "Colony 2 http://fake/Colony",
                "Core 2 http://fake/Core",
                "Library 2 http://fake/Library"
            ]
        );
        assert!(!dir.join(STAGING_DIR).exists());
        let point = &applied.restore_point;
        assert_eq!(
            (point.reason.as_str(), point.worlds),
            ("Before updating Colony", 1)
        );
        assert!(applied.summary().contains("Core 1 to 2 (needed)"));

        // The same plan again is stale.
        let stale = apply_updates(&data, "Hub", plan, fetch);
        assert!(matches!(stale, Err(UpdateError::Outdated(name)) if name == "Colony"));

        restore_point::restore(&data, "Hub", &point.id, true).unwrap();
        assert_eq!(mods(&data), OLD);
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn a_failed_download_changes_nothing() {
        let (data, dir, mut plan) = hub("download");
        let fails = |url: &str, to: &Path| match url.ends_with("Core") {
            true => Err(std::io::Error::other("offline").into()),
            false => fetch(url, to),
        };
        let err = apply_updates(&data, "Hub", plan.clone(), fails).unwrap_err();
        assert!(
            err.explain().starts_with("nothing was updated: Core"),
            "{err}"
        );

        plan.required[0].file.sha512 = Some([0; 64]);
        let err = apply_updates(&data, "Hub", plan, fetch).unwrap_err();
        assert!(matches!(
            err,
            UpdateError::Download {
                source: ModInstallError::Sha512Mismatch { .. },
                ..
            }
        ));
        assert_eq!(mods(&data), OLD);
        assert!(!dir.join(STAGING_DIR).exists());
        assert!(restore_point::list(&data, "Hub").unwrap().is_empty());
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn nothing_is_downloaded_when_it_would_fill_the_disk() {
        let (data, _, mut plan) = hub("space");
        plan.added[0].size_bytes = Some(1 << 60);
        let never = |_: &str, _: &Path| panic!("downloaded");
        let err = apply_updates(&data, "Hub", plan, never).unwrap_err();
        assert!(matches!(err, UpdateError::Space(_)), "{err}");
        assert_eq!(mods(&data), OLD);
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn a_failed_install_is_undone() {
        let (data, _, mut plan) = hub("install");
        // Rejected only when it is installed, after Library.
        plan.added.push(CatalogVersionFile {
            file_name: "../escape.jar".into(),
            ..file("Evil", &[])
        });
        let err = apply_updates(&data, "Hub", plan, fetch).unwrap_err();
        assert!(
            matches!(&err, UpdateError::Install { name, .. } if name == "Evil"),
            "{err}"
        );
        assert_eq!(mods(&data), OLD);
        assert!(restore_point::list(&data, "Hub").unwrap().is_empty());
        let _ = fs::remove_dir_all(&data);
    }

    #[cfg(unix)]
    #[test]
    fn without_a_restore_point_nothing_is_updated() {
        let (data, dir, plan) = hub("point");
        std::os::unix::fs::symlink(&dir, dir.join("saves/Home/link")).unwrap();
        let err = apply_updates(&data, "Hub", plan, fetch).unwrap_err();
        assert!(matches!(err, UpdateError::RestorePoint(_)), "{err}");
        assert_eq!(mods(&data), OLD);
        let _ = fs::remove_dir_all(&data);
    }
}
