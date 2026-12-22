//! Finds the mod loader that runs a set of mods together.

use super::catalog::{loader_label, release_version_key, CatalogHit, CatalogVersionFile};
use crate::core::loader::Loader;

/// A chosen mod with its files for every Minecraft version and loader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pick {
    pub hit: CatalogHit,
    pub files: Vec<CatalogVersionFile>,
}

impl Pick {
    /// The newest file for `game_version` and `loader` (`None` = any).
    pub fn file_for(
        &self,
        game_version: &str,
        loader: Option<Loader>,
    ) -> Option<&CatalogVersionFile> {
        self.files.iter().find(|file| {
            file.supports_game(game_version) && file.supports_loader(loader.map(Loader::id))
        })
    }

    /// The loaders its files for `game_version` are made for.
    pub fn loaders(&self, game_version: &str) -> Vec<&str> {
        let mut loaders: Vec<&str> = Vec::new();
        for file in self.files.iter().filter(|f| f.supports_game(game_version)) {
            for loader in &file.loaders {
                if !loaders.contains(&loader.as_str()) {
                    loaders.push(loader);
                }
            }
        }
        loaders.into_iter().map(loader_label).collect()
    }
}

/// Whether a set of mods runs together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fit {
    Runs(Loader),
    /// They do with another loader than the current one.
    Switch {
        to: Loader,
        message: String,
    },
    /// They do not on this Minecraft version.
    Conflict {
        message: String,
        /// The newest Minecraft version, and its loader, they all run on.
        other: Option<(String, Loader)>,
    },
}

/// How `picks` run on `game_version`, keeping the `current` loader when it
/// runs them all.
pub fn fit(picks: &[Pick], game_version: &str, current: Option<Loader>) -> Fit {
    let Some(best) = common_loader(picks, game_version, current) else {
        return Fit::Conflict {
            message: conflict(picks, game_version),
            other: other_version(picks, game_version),
        };
    };
    match current.filter(|current| *current != best) {
        None => Fit::Runs(best),
        Some(current) => {
            let without = picks
                .iter()
                .filter(|pick| pick.file_for(game_version, Some(current)).is_none());
            let names: Vec<&str> = without.map(|pick| pick.hit.title.as_str()).collect();
            Fit::Switch {
                to: best,
                message: format!(
                    "{} {} no {} version, but all your mods have one for {}.",
                    names.join(", "),
                    if names.len() == 1 { "has" } else { "have" },
                    current.label(),
                    best.label()
                ),
            }
        }
    }
}

/// The loader that has a file of every pick: `current` when it does.
fn common_loader(picks: &[Pick], game_version: &str, current: Option<Loader>) -> Option<Loader> {
    current.into_iter().chain(Loader::ALL).find(|loader| {
        loader.runs_on(game_version)
            && picks
                .iter()
                .all(|pick| pick.file_for(game_version, Some(*loader)).is_some())
    })
}

/// Names the picks without a file for `loader` (`None` = any loader).
pub fn lacking(picks: &[Pick], game_version: &str, loader: Option<Loader>) -> Option<String> {
    let lacking: Vec<String> = picks
        .iter()
        .filter(|pick| pick.file_for(game_version, loader).is_none())
        .map(|pick| {
            let (title, loaders) = (&pick.hit.title, pick.loaders(game_version));
            match loader.filter(|_| !loaders.is_empty()) {
                Some(loader) => format!(
                    "{title} has no {} version for Minecraft {game_version}, only {}.",
                    loader.label(),
                    loaders.join(", ")
                ),
                None => no_file(pick, game_version),
            }
        })
        .collect();
    (!lacking.is_empty()).then(|| lacking.join(" "))
}

fn no_file(pick: &Pick, game_version: &str) -> String {
    let title = &pick.hit.title;
    if !pick.files.is_empty() {
        format!("{title} has no version for Minecraft {game_version}.")
    } else if pick.hit.source == "CurseForge" {
        format!(
            "{title} has no files the app may download (its author may only allow downloads on \
             curseforge.com)."
        )
    } else {
        format!("{title} has no files the app can download.")
    }
}

/// Why no loader runs all `picks`.
fn conflict(picks: &[Pick], game_version: &str) -> String {
    let alone = |pick: &&Pick| common_loader(std::slice::from_ref(*pick), game_version, None);
    let unusable: Vec<String> = picks
        .iter()
        .filter(|pick| alone(pick).is_none())
        .map(|pick| {
            let (title, loaders) = (&pick.hit.title, pick.loaders(game_version));
            if loaders.is_empty() {
                no_file(pick, game_version)
            } else {
                format!(
                    "{title} needs {} on Minecraft {game_version}, which MC Manager can't start.",
                    loaders.join(" or ")
                )
            }
        })
        .collect();
    if !unusable.is_empty() {
        return unusable.join(" ");
    }
    let needs: Vec<String> = picks
        .iter()
        .map(|pick| {
            let loaders = pick.loaders(game_version);
            format!("{} ({})", pick.hit.title, loaders.join(", "))
        })
        .collect();
    format!(
        "These mods can't be used together on Minecraft {game_version}, because no mod loader \
         runs them all: {}.",
        needs.join(", ")
    )
}

/// The newest release other than `game_version` that all `picks` run on.
fn other_version(picks: &[Pick], game_version: &str) -> Option<(String, Loader)> {
    let mut releases: Vec<(Vec<u32>, &str)> = picks
        .first()?
        .files
        .iter()
        .flat_map(|file| &file.game_versions)
        .filter(|version| *version != game_version)
        .filter_map(|version| Some((release_version_key(version)?, version.as_str())))
        .collect();
    releases.sort();
    releases.dedup();
    releases.into_iter().rev().find_map(|(_, version)| {
        common_loader(picks, version, None).map(|loader| (version.to_string(), loader))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::installation::ModSource;

    /// A mod with one file per `(game version, loader)`.
    fn pick(title: &str, files: &[(&str, &str)]) -> Pick {
        let file = |(game, loader): &(&str, &str)| CatalogVersionFile {
            file_name: format!("{title}-{game}-{loader}.jar"),
            download_url: String::new(),
            version_number: "1".into(),
            display_name: None,
            game_versions: vec![game.to_string()],
            loaders: vec![loader.to_string()],
            size_bytes: None,
            sha512: None,
            source: ModSource::Modrinth { slug: title.into() },
            project_name: title.into(),
            dependencies: Vec::new(),
        };
        Pick {
            hit: CatalogHit {
                title: title.into(),
                ..Default::default()
            },
            files: files.iter().map(file).collect(),
        }
    }

    const MC: &str = "1.21.1";

    #[test]
    fn the_loader_follows_the_mods() {
        let both = pick("Both", &[(MC, "fabric"), (MC, "neoforge")]);
        let fabric = pick("Fab", &[(MC, "fabric")]);
        let old = pick("Old", &[("1.20.1", "forge")]);
        assert_eq!(
            fit(std::slice::from_ref(&both), MC, None),
            Fit::Runs(Loader::NeoForge)
        );
        assert_eq!(
            fit(std::slice::from_ref(&fabric), MC, None),
            Fit::Runs(Loader::Fabric)
        );
        assert_eq!(
            fit(&[both.clone(), fabric], MC, None),
            Fit::Runs(Loader::Fabric)
        );
        assert_eq!(fit(&[old], "1.20.1", None), Fit::Runs(Loader::Forge));
        // A working choice is kept.
        let kept = fit(&[both], MC, Some(Loader::Fabric));
        assert_eq!(kept, Fit::Runs(Loader::Fabric));
    }

    #[test]
    fn a_switch_is_suggested_when_every_mod_has_the_other_version() {
        let both = pick("Both", &[(MC, "fabric"), (MC, "neoforge")]);
        let fabric = pick("Fab", &[(MC, "fabric")]);
        let Fit::Switch { to, message } = fit(&[both, fabric], MC, Some(Loader::NeoForge)) else {
            panic!("no switch");
        };
        assert_eq!(to, Loader::Fabric);
        assert_eq!(
            message,
            "Fab has no NeoForge version, but all your mods have one for Fabric."
        );
    }

    #[test]
    fn conflicts_are_explained_and_another_minecraft_version_is_offered() {
        let neo = pick("Neo", &[(MC, "neoforge"), ("1.20.1", "forge")]);
        let fabric = pick(
            "Fab",
            &[(MC, "fabric"), ("1.20.1", "forge"), ("1.19", "forge")],
        );
        let Fit::Conflict { message, other } = fit(&[neo.clone(), fabric], MC, None) else {
            panic!("no conflict");
        };
        assert!(
            message.contains("Neo (NeoForge), Fab (Fabric)"),
            "{message}"
        );
        assert_eq!(other, Some(("1.20.1".into(), Loader::Forge)));

        let quilt = pick("Quilted", &[(MC, "quilt")]);
        let missing = pick("Elsewhere", &[("1.12.2", "forge")]);
        let Fit::Conflict { message, other } = fit(&[neo, quilt, missing], MC, None) else {
            panic!("no conflict");
        };
        assert_eq!(
            message,
            "Quilted needs Quilt on Minecraft 1.21.1, which MC Manager can't start. \
             Elsewhere has no version for Minecraft 1.21.1."
        );
        assert_eq!(other, None);
    }

    #[test]
    fn a_mod_without_files_fits_nothing() {
        let Fit::Conflict { message, other } = fit(&[pick("Closed", &[])], MC, None) else {
            panic!("no conflict");
        };
        assert!(message.contains("can download"), "{message}");
        assert_eq!(other, None);
    }

    #[test]
    fn mods_for_another_loader_are_named() {
        let neo = pick("Neo", &[(MC, "neoforge")]);
        let fabric = pick("Fab", &[(MC, "fabric"), ("1.20.1", "forge")]);
        let picks = [neo, fabric];
        let message = lacking(&picks, MC, Some(Loader::NeoForge)).unwrap();
        assert_eq!(
            message,
            "Fab has no NeoForge version for Minecraft 1.21.1, only Fabric."
        );
        assert_eq!(lacking(&picks, MC, None), None);
        let message = lacking(&picks[..1], "1.20.1", None).unwrap();
        assert_eq!(message, "Neo has no version for Minecraft 1.20.1.");
    }
}
