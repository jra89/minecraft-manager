//! Finds and repairs problems in an installation's `mods/` folder: the same
//! mod twice, damaged files, and files the manifest does not match.
//!
//! [`scan`] only looks, so the user can decide first. [`apply`] saves a
//! restore point and then repairs; a failure brings the installation back.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io;
use std::path::Path;
use std::time::SystemTime;

use regex::Regex;
use thiserror::Error;

use super::disk_space;
use super::import::{scan_mods, DetectedMod, LoaderKind};
use super::loader::Loader;
use super::restore_point::{self, InstallationLock, RestoreError, RestorePoint};
use crate::model::installation::{self, Installation, InstallationError, ModEntry, ModSource};

/// What the restore point is saved for.
const REASON: &str = "Before repairing";

#[derive(Debug, Error)]
pub enum RepairError {
    #[error(transparent)]
    Installation(#[from] InstallationError),
    #[error("the mods folder cannot be read: {0}")]
    Read(#[source] io::Error),
    #[error("'{0}' is already being changed")]
    Busy(String),
    #[error("the mods changed in the meantime; scan again")]
    Changed,
    #[error(transparent)]
    Space(io::Error),
    #[error("the restore point could not be saved: {0}")]
    RestorePoint(#[source] RestoreError),
    #[error("{file} could not be removed: {source}")]
    Remove { file: String, source: io::Error },
    /// The only failure that leaves changed files.
    #[error("{cause}, and undoing the repair failed too ({undo}). Go back to the restore point \"{REASON}\"")]
    Unfinished {
        cause: Box<RepairError>,
        undo: RestoreError,
    },
}

impl RepairError {
    /// The error together with what it means for the installation.
    pub fn explain(&self) -> String {
        match self {
            Self::Unfinished { .. } => self.to_string(),
            _ => format!("nothing was repaired: {self}"),
        }
    }
}

/// One thing that is wrong, and with it how it is repaired.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// Several files hold the same mod; all but `keep` are removed.
    Duplicate {
        name: String,
        keep: String,
        remove: Vec<String>,
    },
    /// The file is no readable jar and would stop the game; it is removed.
    Damaged { file: String },
    /// A listed mod without its file; it is taken off the list.
    Missing { name: String, file: String },
    /// A file the list does not have; it is added.
    Unlisted(ModEntry),
}

impl Problem {
    /// The problem and its repair in plain words.
    pub fn describe(&self) -> String {
        match self {
            Self::Duplicate { name, keep, remove } => format!(
                "{name} is installed more than once: keep {keep}, remove {}",
                remove.join(", ")
            ),
            Self::Damaged { file } => {
                format!("{file} is damaged: remove it (add the mod again afterwards)")
            }
            Self::Missing { name, file } => format!(
                "{name} is listed, but {file} is gone: take it off the list (add the mod again \
                 if you want it)"
            ),
            Self::Unlisted(entry) => format!("{} is not listed: add it to the list", entry.file),
        }
    }

    fn removed_files(&self) -> &[String] {
        match self {
            Self::Duplicate { remove, .. } => remove,
            Self::Damaged { file } => std::slice::from_ref(file),
            Self::Missing { .. } | Self::Unlisted(_) => &[],
        }
    }
}

/// What [`apply`] did.
#[derive(Debug, Clone)]
pub struct Repaired {
    pub problems: Vec<Problem>,
    /// The state before, to go back to.
    pub restore_point: RestorePoint,
}

impl Repaired {
    /// The result in plain words, for the UI and the chat.
    pub fn summary(&self, name: &str) -> String {
        let done: Vec<String> = self.problems.iter().map(Problem::describe).collect();
        format!(
            "Repaired '{name}'. {}. If something stops working, go back to the restore point \
             \"{}\".",
            done.join(". "),
            self.restore_point.reason
        )
    }
}

/// Look for problems in installation `name`. Changes nothing.
pub fn scan(data_dir: &Path, name: &str) -> Result<Vec<Problem>, RepairError> {
    let installation = installation::load_installation(data_dir, name)?;
    find_problems(data_dir, &installation)
}

fn find_problems(data_dir: &Path, inst: &Installation) -> Result<Vec<Problem>, RepairError> {
    let mods_dir = inst.dir(data_dir).join("mods");
    // `scan_mods` shows an unreadable folder as empty, and then every mod
    // would look missing.
    match fs::read_dir(&mods_dir) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(RepairError::Read(err)),
        _ => {}
    }
    let loader = inst.active_loader();
    let prefer = loader.and_then(LoaderKind::from_name);
    let files = scan_mods(&mods_dir, &HashMap::new(), prefer, &mut Vec::new());
    let (damaged, files): (Vec<_>, Vec<_>) = files
        .into_iter()
        .partition(|m| is_damaged(&mods_dir.join(&m.file)));

    let mut problems = Vec::new();
    let mut by_id: BTreeMap<&str, Vec<&DetectedMod>> = BTreeMap::new();
    for file in &files {
        if let Some(id) = &file.mod_id {
            by_id.entry(id).or_default().push(file);
        }
    }
    for mut copies in by_id.into_values().filter(|copies| copies.len() > 1) {
        let runs = |m: &DetectedMod| {
            let loader = loader.and_then(Loader::from_id)?;
            loader.runs_jar(&mods_dir.join(&m.file), &inst.mc_version)
        };
        let all_declared = copies.iter().all(|m| m.version.is_some());
        // The best one first.
        copies.sort_by(|a, b| {
            runs(b)
                .cmp(&runs(a))
                .then_with(|| newer(b, a, all_declared, &inst.mc_version))
                .then_with(|| downloaded(inst, b).cmp(&downloaded(inst, a)))
                .then_with(|| modified(&mods_dir, b).cmp(&modified(&mods_dir, a)))
        });
        problems.push(Problem::Duplicate {
            name: copies[0].name.clone(),
            keep: copies[0].file.clone(),
            remove: copies[1..].iter().map(|m| m.file.clone()).collect(),
        });
    }
    problems.extend(
        damaged
            .into_iter()
            .map(|m| Problem::Damaged { file: m.file }),
    );

    let removed: BTreeSet<String> = problems
        .iter()
        .flat_map(|problem| problem.removed_files().iter().cloned())
        .collect();
    for entry in &inst.mods {
        // Players switch a mod off by adding `.disabled` to its name.
        let disabled = mods_dir.join(format!("{}.disabled", entry.file));
        if !mods_dir.join(&entry.file).is_file() && !disabled.is_file() {
            problems.push(Problem::Missing {
                name: entry.project_name.clone(),
                file: entry.file.clone(),
            });
        }
    }
    for file in &files {
        let listed = inst.mods.iter().any(|entry| entry.file == file.file);
        if !listed && !removed.contains(&file.file) {
            problems.push(Problem::Unlisted(file.entry(0)));
        }
    }
    Ok(problems)
}

/// Whether the file itself is broken, rather than unreadable right now.
fn is_damaged(path: &Path) -> bool {
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    matches!(
        zip::ZipArchive::new(file),
        Err(zip::result::ZipError::InvalidArchive(_))
    )
}

fn downloaded(inst: &Installation, file: &DetectedMod) -> bool {
    inst.mods
        .iter()
        .any(|entry| entry.file == file.file && !matches!(entry.source, ModSource::Local { .. }))
}

fn modified(mods_dir: &Path, file: &DetectedMod) -> Option<SystemTime> {
    fs::metadata(mods_dir.join(&file.file))
        .ok()?
        .modified()
        .ok()
}

/// Compare the versions of two copies of one mod: by the version
/// they declare, then by their names, because authors forget to raise the
/// former. Declared versions only count when every copy has one; otherwise
/// three copies could not be put in order.
fn newer(a: &DetectedMod, b: &DetectedMod, all_declared: bool, mc_version: &str) -> Ordering {
    let declared = |m: &DetectedMod| {
        let version = m.version.as_deref().filter(|_| all_declared);
        version.map(|version| version_key(version, mc_version))
    };
    let named = |m: &DetectedMod| version_key(version_in_name(&m.file), mc_version);
    declared(a)
        .cmp(&declared(b))
        .then_with(|| named(a).cmp(&named(b)))
}

/// `2.0.1.jar` of `some-mod-2.0.1.jar`.
fn version_in_name(file: &str) -> &str {
    static RE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"[-_ +](?:v|mc)?(\d.*)").expect("the pattern is valid")
    });
    let found = RE.captures(file).and_then(|c| c.get(1));
    found.map_or(file, |version| version.as_str())
}

/// A sortable form of a mod version: its numbers, whether it is a finished
/// release, and the numbers after `beta` and the like. The Minecraft version
/// many authors put in is left out.
fn version_key(version: &str, mc_version: &str) -> (Vec<u64>, bool, Vec<u64>) {
    static PRE_RELEASE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?i)(alpha|beta|snapshot|pre|rc)([^a-z]|$)").expect("the pattern is valid")
    });
    let mc_line = mc_version.rsplit_once('.').map_or(mc_version, |(l, _)| l);
    let is_mc = |part: &str| {
        let number = part.trim_start_matches(|c: char| c.is_ascii_alphabetic());
        number == mc_version || number == mc_line
    };
    let has_digit = |part: &&str| part.contains(|c: char| c.is_ascii_digit());
    // Behind `+` are only build details, unless nothing else is left.
    let own = version.split('+').find_map(|section| {
        let parts = section.split(['-', '_', ' ']).filter(has_digit);
        let parts: Vec<&str> = parts.filter(|part| !is_mc(part)).collect();
        (!parts.is_empty()).then(|| (parts.join("-"), PRE_RELEASE.is_match(section)))
    });
    let (own, pre_release) = own.unwrap_or_else(|| (version.to_string(), false));
    let (main, rest) = match PRE_RELEASE.find(&own) {
        Some(marker) => own.split_at(marker.start()),
        None => (own.as_str(), ""),
    };
    (numbers(main), !pre_release, numbers(rest))
}

/// The numbers in `text` without zeros at the end: `1.0` equals `1`.
fn numbers(text: &str) -> Vec<u64> {
    let mut numbers: Vec<u64> = text
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|digits| digits.parse().ok())
        .collect();
    while numbers.last() == Some(&0) {
        numbers.pop();
    }
    numbers
}

/// Disk space [`apply`] needs: the restore point, and room to put the mods
/// back if it fails.
pub fn space_needed(data_dir: &Path, name: &str) -> io::Result<u64> {
    Ok(restore_point::next_size(data_dir, name)? + restore_point::mods_size(data_dir, name))
}

/// Repair `problems`, as [`scan`] found them (blocking).
pub fn apply(data_dir: &Path, name: &str, problems: Vec<Problem>) -> Result<Repaired, RepairError> {
    let _lock = InstallationLock::acquire(data_dir, name)
        .ok_or_else(|| RepairError::Busy(name.to_string()))?;
    let mut inst = installation::load_installation(data_dir, name)?;
    if find_problems(data_dir, &inst)? != problems {
        return Err(RepairError::Changed);
    }
    space_needed(data_dir, name)
        .and_then(|needed| disk_space::ensure(data_dir, needed))
        .map_err(RepairError::Space)?;
    let restore_point =
        restore_point::create(data_dir, name, REASON).map_err(RepairError::RestorePoint)?;
    repair_or_undo(data_dir, &mut inst, &problems, &restore_point)?;
    Ok(Repaired {
        problems,
        restore_point,
    })
}

fn repair_or_undo(
    data_dir: &Path,
    inst: &mut Installation,
    problems: &[Problem],
    point: &RestorePoint,
) -> Result<(), RepairError> {
    let Err(cause) = repair(data_dir, inst, problems) else {
        return Ok(());
    };
    Err(
        match restore_point::roll_back(data_dir, &inst.name, point) {
            Ok(()) => cause,
            Err(undo) => RepairError::Unfinished {
                cause: Box::new(cause),
                undo,
            },
        },
    )
}

fn repair(
    data_dir: &Path,
    inst: &mut Installation,
    problems: &[Problem],
) -> Result<(), RepairError> {
    let mods_dir = inst.dir(data_dir).join("mods");
    let now = installation::now_secs();
    for problem in problems {
        for file in problem.removed_files() {
            fs::remove_file(mods_dir.join(file)).map_err(|source| RepairError::Remove {
                file: file.clone(),
                source,
            })?;
            inst.mods.retain(|entry| entry.file != *file);
        }
        match problem {
            Problem::Missing { file, .. } => inst.mods.retain(|entry| entry.file != *file),
            Problem::Unlisted(entry) => inst.mods.push(ModEntry {
                added_at: now,
                ..entry.clone()
            }),
            Problem::Duplicate { .. } | Problem::Damaged { .. } => {}
        }
    }
    Ok(installation::save_installation(data_dir, inst)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::import::tests::write_jar;
    use crate::model::installation::{create_installation, load_installation, save_installation};
    use std::path::PathBuf;

    fn neoforge_jar(path: &Path, id: &str, version: &str) {
        let toml = format!(
            "[[mods]]\nmodId=\"{id}\"\nversion=\"{version}\"\ndisplayName=\"{}\"\n",
            id.to_uppercase()
        );
        write_jar(path, &[("META-INF/neoforge.mods.toml", &toml)]);
    }

    /// A NeoForge installation; returns the data folder and `mods/`.
    fn setup(tag: &str) -> (PathBuf, PathBuf) {
        let data = std::env::temp_dir().join(format!("mcm-repair-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&data);
        let mut inst = create_installation(&data, "Colony", "1.21.1", false).unwrap();
        inst.loader = Some(Loader::NeoForge.into());
        save_installation(&data, &mut inst).unwrap();
        let mods = inst.dir(&data).join("mods");
        (data, mods)
    }

    fn list(data: &Path, files: &[(&str, ModSource)]) {
        let mut inst = load_installation(data, "Colony").unwrap();
        inst.mods = files
            .iter()
            .map(|(file, source)| ModEntry {
                source: source.clone(),
                project_name: file.trim_end_matches(".jar").into(),
                version_number: "1".into(),
                file: file.to_string(),
                dependencies: Vec::new(),
                added_at: 1,
            })
            .collect();
        save_installation(data, &mut inst).unwrap();
    }

    fn local() -> ModSource {
        ModSource::Local {
            original_path: String::new(),
        }
    }

    fn listed(data: &Path) -> Vec<String> {
        let inst = load_installation(data, "Colony").unwrap();
        inst.mods.into_iter().map(|m| m.file).collect()
    }

    #[test]
    fn versions_are_compared_like_a_person_would() {
        let order = |a: &str, b: &str| version_key(a, "1.21.1").cmp(&version_key(b, "1.21.1"));
        for (newer, older) in [
            ("1.1", "1.0"),
            ("1.10", "1.9"),
            ("2.0.2+1.21.x-neoforge", "2.0.1"),
            ("1.0.1+mc1.21.1", "1.0+mc1.21"),
            ("1.21.1-2.0", "1.9"),
            ("1.0", "1.0-beta.2"),
            ("1.0-beta.3", "1.0-beta.2"),
            ("1.1-beta", "1.0"),
        ] {
            assert_eq!(order(newer, older), Ordering::Greater, "{newer} {older}");
        }
        assert_eq!(order("1.0", "1.0.0"), Ordering::Equal);
        assert_eq!(version_in_name("deep-dungeon_v1.1.jar"), "1.1.jar");
    }

    /// The MineColonies pack that made this necessary.
    #[test]
    fn the_newer_duplicate_is_kept_and_the_repair_can_be_undone() {
        let (data, mods) = setup("newer");
        // The author did not raise the declared version.
        neoforge_jar(&mods.join("deepdungeon-1.0.jar"), "deepdungeon", "1.0");
        neoforge_jar(&mods.join("deepdungeon-1.1.jar"), "deepdungeon", "1.0");
        let new = "experimentalist-2.0.2+1.21.x-neoforge.jar";
        neoforge_jar(&mods.join("experimentalist-2.0.1.jar"), "exp", "2.0.1");
        neoforge_jar(&mods.join(new), "exp", "2.0.2");
        neoforge_jar(&mods.join("other-1.0.jar"), "other", "1.0");
        let files = [
            "deepdungeon-1.0.jar",
            "deepdungeon-1.1.jar",
            "experimentalist-2.0.1.jar",
            new,
            "other-1.0.jar",
        ];
        list(&data, &files.map(|file| (file, local())));

        let problems = scan(&data, "Colony").unwrap();
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert_eq!(
            problems[0].describe(),
            "DEEPDUNGEON is installed more than once: keep deepdungeon-1.1.jar, remove \
             deepdungeon-1.0.jar"
        );
        assert!(mods.join("deepdungeon-1.0.jar").is_file(), "only looked");

        let repaired = apply(&data, "Colony", problems).unwrap();
        assert!(repaired.summary("Colony").contains("Before repairing"));
        assert_eq!(listed(&data), ["deepdungeon-1.1.jar", new, "other-1.0.jar"]);
        assert!(!mods.join("experimentalist-2.0.1.jar").exists());
        assert!(scan(&data, "Colony").unwrap().is_empty());

        let id = &repaired.restore_point.id;
        restore_point::restore(&data, "Colony", id, false).unwrap();
        assert_eq!(listed(&data), files);
        assert!(mods.join("experimentalist-2.0.1.jar").is_file());
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn the_file_for_the_mod_loader_beats_a_newer_one() {
        let (data, mods) = setup("loader");
        // A jar for both loaders, which calls itself something else on Fabric.
        write_jar(
            &mods.join("jei-1.0.jar"),
            &[
                ("fabric.mod.json", r#"{"id":"jei_fabric","version":"1.0"}"#),
                (
                    "META-INF/neoforge.mods.toml",
                    "[[mods]]\nmodId=\"jei\"\nversion=\"1.0\"\n",
                ),
            ],
        );
        let fabric = r#"{"id":"jei","name":"JEI","version":"2.0"}"#;
        write_jar(&mods.join("jei-2.0.jar"), &[("fabric.mod.json", fabric)]);
        // The same version twice: the downloaded file can be updated.
        neoforge_jar(&mods.join("a.jar"), "same", "1.0");
        neoforge_jar(&mods.join("b.jar"), "same", "1.0");
        let sodium = ModSource::Modrinth {
            slug: "same".into(),
        };
        list(
            &data,
            &[
                ("a.jar", sodium),
                ("b.jar", local()),
                ("jei-1.0.jar", local()),
                ("jei-2.0.jar", local()),
            ],
        );
        let kept: Vec<String> = scan(&data, "Colony")
            .unwrap()
            .into_iter()
            .map(|problem| match problem {
                Problem::Duplicate { keep, .. } => keep,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(kept, ["jei-1.0.jar", "a.jar"]);
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn damaged_missing_and_unlisted_files_are_repaired() {
        let (data, mods) = setup("files");
        fs::write(mods.join("cut-off.jar"), "PK").unwrap();
        fs::write(mods.join("off.jar.disabled"), "").unwrap();
        neoforge_jar(&mods.join("extra-1.0.jar"), "extra", "1.0");
        let files = ["cut-off.jar", "gone.jar", "off.jar"];
        list(&data, &files.map(|file| (file, local())));

        let problems = scan(&data, "Colony").unwrap();
        assert!(matches!(&problems[0], Problem::Damaged { file } if file == "cut-off.jar"));
        assert!(matches!(&problems[1], Problem::Missing { file, .. } if file == "gone.jar"));
        assert!(matches!(&problems[2], Problem::Unlisted(e) if e.project_name == "EXTRA"));
        assert_eq!(problems.len(), 3);
        apply(&data, "Colony", problems).unwrap();
        assert_eq!(listed(&data), ["off.jar", "extra-1.0.jar"]);
        assert!(!mods.join("cut-off.jar").exists());
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn names_decide_when_a_copy_declares_no_version() {
        let (data, mods) = setup("undeclared");
        neoforge_jar(&mods.join("a-1.0.jar"), "a", "9.0");
        neoforge_jar(&mods.join("a-3.0.jar"), "a", "${version}");
        neoforge_jar(&mods.join("a-2.0.jar"), "a", "1.0");
        let problems = scan(&data, "Colony").unwrap();
        let Problem::Duplicate { keep, remove, .. } = &problems[0] else {
            panic!("{problems:?}");
        };
        assert_eq!(keep, "a-3.0.jar");
        assert_eq!(remove, &["a-2.0.jar", "a-1.0.jar"]);
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn a_repair_that_fails_halfway_is_undone() {
        let (data, mods) = setup("undo");
        neoforge_jar(&mods.join("a-1.0.jar"), "a", "1.0");
        list(&data, &[("a-1.0.jar", local())]);
        let point = restore_point::create(&data, "Colony", REASON).unwrap();
        let problems = ["a-1.0.jar", "vanished.jar"].map(|file| Problem::Damaged {
            file: file.to_string(),
        });
        let mut inst = load_installation(&data, "Colony").unwrap();
        let err = repair_or_undo(&data, &mut inst, &problems, &point).unwrap_err();
        assert!(matches!(&err, RepairError::Remove { file, .. } if file == "vanished.jar"));
        assert!(mods.join("a-1.0.jar").is_file());
        assert_eq!(listed(&data), ["a-1.0.jar"]);
        assert!(restore_point::list(&data, "Colony").unwrap().is_empty());
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn nothing_changes_when_the_scan_is_out_of_date_or_the_installation_is_busy() {
        let (data, mods) = setup("stale");
        neoforge_jar(&mods.join("a-1.0.jar"), "a", "1.0");
        let problems = scan(&data, "Colony").unwrap();
        neoforge_jar(&mods.join("a-2.0.jar"), "a", "2.0");
        let err = apply(&data, "Colony", problems).unwrap_err();
        assert!(matches!(err, RepairError::Changed), "{err}");
        assert!(err.explain().starts_with("nothing was repaired"));

        let problems = scan(&data, "Colony").unwrap();
        let lock = InstallationLock::acquire(&data, "Colony").unwrap();
        let err = apply(&data, "Colony", problems).unwrap_err();
        assert!(matches!(err, RepairError::Busy(_)), "{err}");
        drop(lock);
        assert!(restore_point::list(&data, "Colony").unwrap().is_empty());
        assert!(mods.join("a-1.0.jar").is_file());
        let _ = fs::remove_dir_all(&data);
    }
}
