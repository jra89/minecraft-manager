//! Finds who played an installation's single-player worlds before.
//!
//! Minecraft and mods recognize a player by UUID. The app has no accounts and
//! makes up a UUID per installation, so in a world played elsewhere the user
//! would be a stranger: a mod such as MineColonies no longer sees the owner.
//! Worlds keep a file per player, named after the UUID, and the game folder
//! has caches with the matching names. Nothing is asked online.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::launcher;
use crate::model::installation::{Installation, Player};

/// Where a world keeps its players, before and since Minecraft 26.1.
const PLAYER_DIRS: [&str; 2] = ["playerdata", "players/data"];
/// Where launchers keep the game inside the folder an import starts from.
const GAME_DIRS: [&str; 4] = ["", ".minecraft", "minecraft", "instance"];

/// Someone who played in an installation's worlds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownPlayer {
    pub uuid: String,
    /// `None` when no file tells.
    pub name: Option<String>,
    /// Folder names of the worlds they played in.
    pub worlds: Vec<String>,
}

/// Everyone who played `inst`'s single-player worlds, except the player the
/// app made up for it. Named players and those in the most worlds come first.
pub fn previous_players(data_dir: &Path, inst: &Installation) -> Vec<KnownPlayer> {
    let dir = inst.dir(data_dir);
    let mut worlds_of: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for world in entries(&dir.join("saves")) {
        let world_name = file_name(&world);
        for file in PLAYER_DIRS.iter().flat_map(|sub| entries(&world.join(sub))) {
            let Some(uuid) = player_file_uuid(&file) else {
                continue;
            };
            let worlds = worlds_of.entry(uuid).or_default();
            if !worlds.contains(&world_name) {
                worlds.push(world_name.clone());
            }
        }
    }
    worlds_of.remove(&launcher::offline_uuid(&inst.name));
    if worlds_of.is_empty() {
        return Vec::new();
    }

    // The import does not copy the name caches, so look in its source too.
    let source = inst.imported_from.as_deref().map(Path::new);
    let sources = source
        .into_iter()
        .flat_map(|from| GAME_DIRS.iter().map(|sub| from.join(sub)));
    let names = names_in(std::iter::once(dir).chain(sources));
    let mut players: Vec<KnownPlayer> = worlds_of
        .into_iter()
        .map(|(uuid, worlds)| KnownPlayer {
            name: names.get(&uuid).cloned(),
            uuid,
            worlds,
        })
        .collect();
    players.sort_by_key(|p| (p.name.is_none(), std::cmp::Reverse(p.worlds.len())));
    players
}

/// The earlier player, when there is no doubt who that was.
pub fn only_previous_player(data_dir: &Path, inst: &Installation) -> Option<Player> {
    match previous_players(data_dir, inst).as_slice() {
        [only] => Some(Player {
            name: only.name.clone()?,
            uuid: only.uuid.clone(),
        }),
        _ => None,
    }
}

/// The UUID in a player file's name, e.g. `<uuid>.dat`.
fn player_file_uuid(file: &Path) -> Option<String> {
    let uuid = file_name(file).strip_suffix(".dat")?.to_ascii_lowercase();
    Player::is_valid_uuid(&uuid).then_some(uuid)
}

/// UUID to name from the caches in `dirs`; the first folder wins.
fn names_in(dirs: impl Iterator<Item = PathBuf>) -> BTreeMap<String, String> {
    let mut names = BTreeMap::new();
    let mut add = |uuid: &str, name: &str| {
        if Player::is_valid_name(name) {
            names
                .entry(uuid.to_ascii_lowercase())
                .or_insert_with(|| name.to_string());
        }
    };
    for dir in dirs {
        // Forge and NeoForge: {"<uuid>": "<name>"}
        if let Some(Value::Object(cache)) = read_json(&dir.join("usernamecache.json")) {
            for (uuid, name) in &cache {
                add(uuid, name.as_str().unwrap_or_default());
            }
        }
        // Minecraft: [{"uuid": "<uuid>", "name": "<name>", ...}]
        if let Some(Value::Array(cache)) = read_json(&dir.join("usercache.json")) {
            for entry in &cache {
                if let (Some(uuid), Some(name)) = (entry["uuid"].as_str(), entry["name"].as_str()) {
                    add(uuid, name);
                }
            }
        }
    }
    names
}

fn read_json(path: &Path) -> Option<Value> {
    let text = ignore_missing(path, fs::read_to_string(path))?;
    serde_json::from_str(&text)
        .inspect_err(
            |err| tracing::warn!(path = %path.display(), error = %err, "unreadable player names"),
        )
        .ok()
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    let Some(read) = ignore_missing(dir, fs::read_dir(dir)) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = read.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    paths
}

/// Most of the looked-up files need not exist; other errors are logged.
fn ignore_missing<T>(path: &Path, result: io::Result<T>) -> Option<T> {
    use io::ErrorKind::{NotADirectory, NotFound};
    result
        .inspect_err(|err| {
            if !matches!(err.kind(), NotFound | NotADirectory) {
                tracing::warn!(path = %path.display(), error = %err, "could not look for players");
            }
        })
        .ok()
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::installation::create_installation;

    const KARIN: &str = "11111111-2222-4333-8444-555555555555";
    const GUEST: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";

    fn setup(tag: &str) -> (PathBuf, Installation) {
        let data = std::env::temp_dir().join(format!("mcm-players-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&data);
        let mut inst = create_installation(&data, "Colony", "1.21.1", false).unwrap();
        let source = data.join("source");
        fs::create_dir_all(source.join("minecraft")).unwrap();
        inst.imported_from = Some(source.display().to_string());
        (data, inst)
    }

    fn write(path: PathBuf, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn the_only_earlier_player_is_found_with_the_name_from_the_import_source() {
        let (data, inst) = setup("only");
        assert!(previous_players(&data, &inst).is_empty(), "no worlds");
        let saves = inst.dir(&data).join("saves");
        write(saves.join(format!("Home/playerdata/{KARIN}.dat")), "");
        write(saves.join(format!("Home/playerdata/{KARIN}.dat_old")), "");
        write(saves.join("Home/playerdata/notes.dat"), "");
        write(saves.join("readme.txt"), "");
        // Played since the import, as the made-up player.
        let own = launcher::offline_uuid("Colony");
        write(saves.join(format!("Home/playerdata/{own}.dat")), "");
        assert_eq!(only_previous_player(&data, &inst), None, "name unknown");

        let caches = data.join("source/minecraft");
        write(caches.join("usernamecache.json"), "not json");
        write(
            caches.join("usercache.json"),
            &format!(r#"[{{"uuid":"{KARIN}","name":"Karin","expiresOn":"x"}},{{}}]"#),
        );
        let found = previous_players(&data, &inst);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].worlds, ["Home"]);
        let player = only_previous_player(&data, &inst).unwrap();
        assert_eq!((&*player.name, &*player.uuid), ("Karin", KARIN));
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn several_players_are_listed_but_none_is_assumed() {
        let (data, inst) = setup("several");
        let dir = inst.dir(&data);
        write(dir.join(format!("saves/A/playerdata/{GUEST}.dat")), "");
        write(dir.join(format!("saves/A/playerdata/{KARIN}.dat")), "");
        write(dir.join(format!("saves/B/players/data/{KARIN}.dat")), "");
        write(
            dir.join("usernamecache.json"),
            &format!(r#"{{"{KARIN}":"Karin","{GUEST}":"not a name!"}}"#),
        );
        let found = previous_players(&data, &inst);
        assert_eq!(found[0].name.as_deref(), Some("Karin"));
        assert_eq!(found[0].worlds, ["A", "B"]);
        assert_eq!((&*found[1].uuid, &found[1].name), (GUEST, &None));
        assert_eq!(only_previous_player(&data, &inst), None);
        let _ = fs::remove_dir_all(&data);
    }
}
