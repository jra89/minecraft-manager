//! LDTTeam's own download server: MineColonies and the mods it needs.
//!
//! The authors publish every build in a public Maven repository. Modrinth
//! only has an old MineColonies, and CurseForge needs an API key.
//!
//! The version names of the other mods do not reliably tell which Minecraft
//! version they are for. Each MineColonies release does, and its pom pins
//! the exact builds it was made with, so every version list here is derived
//! from the newest MineColonies releases.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::{join_all, try_join_all};
use thiserror::Error;
use tokio::sync::OnceCell;

use crate::core::loader::Loader;
use crate::core::maven;
use crate::model::installation::ModSource;
use crate::mods::catalog::{
    hex_to_sha512, normalized_title, release_version_key, title_matches_query, CatalogHit,
    CatalogKind, CatalogSource, CatalogVersionFile, LinkedProject,
};
use crate::mods::http::get_with_retry;
use crate::mods::link::{LinkKind, ProjectLink};

/// The source badge.
pub const SOURCE_NAME: &str = "LDTTeam";

const BASE_URL: &str = "https://ldtteam.jfrog.io/ldtteam/modding/com/ldtteam";
const GROUP: &str = "com.ldtteam";
const MINECOLONIES: &str = "minecolonies";
/// How many MineColonies releases are offered per Minecraft version.
const RELEASES_PER_GAME_VERSION: usize = 5;

struct Project {
    artifact: &'static str,
    title: &'static str,
    description: &'static str,
}

const PROJECTS: [Project; 5] = [
    Project {
        artifact: MINECOLONIES,
        title: "MineColonies",
        description: "Build and run your own colony with workers, guards and citizens.",
    },
    Project {
        artifact: "structurize",
        title: "Structurize",
        description: "Scan, place and share buildings. Needed by MineColonies.",
    },
    Project {
        artifact: "domum-ornamentum",
        title: "Domum Ornamentum",
        description: "Decorative building blocks. Needed by MineColonies.",
    },
    Project {
        artifact: "multipiston",
        title: "Multi-Piston",
        description: "A piston that moves many blocks at once. Used by MineColonies.",
    },
    Project {
        artifact: "blockui",
        title: "BlockUI",
        description: "User interface library. Needed by MineColonies.",
    },
];

fn project(artifact: &str) -> Option<&'static Project> {
    PROJECTS.iter().find(|p| p.artifact == artifact)
}

#[derive(Debug, Error)]
pub enum LdtteamError {
    #[error("request to {url} failed: {source}")]
    Request {
        url: String,
        #[source]
        source: reqwest::Error,
    },
    #[error("LDTTeam returned HTTP {status} for {url}")]
    HttpStatus { status: u16, url: String },
    #[error("no usable file for {0}")]
    MissingFile(String),
}

type Result<T> = std::result::Result<T, LdtteamError>;

/// A stable MineColonies release.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Release {
    version: String,
    game_version: String,
}

/// The build number at the start of a version: `1.0.837-1.21.1-snapshot` →
/// `[1, 0, 837]`.
fn build_number(version: &str) -> Option<Vec<u32>> {
    release_version_key(version.split('-').next()?)
}

/// Versions become URLs and file names.
fn is_safe_version(version: &str) -> bool {
    version.starts_with(|c: char| c.is_ascii_digit())
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

/// The newest stable releases (`1.1.1448-1.21.1`) for each Minecraft
/// version the app can start them on, newest first. Snapshots and the
/// older `1.20.1-1.1.1332` naming (Forge builds) are left out.
fn newest_releases(versions: &[String]) -> Vec<Release> {
    let mut releases: Vec<Release> = versions
        .iter()
        .filter_map(|version| {
            let (build, game_version) = version.split_once('-')?;
            release_version_key(build)?;
            Loader::NeoForge.runs_on(game_version).then(|| Release {
                version: version.clone(),
                game_version: game_version.to_string(),
            })
        })
        .collect();
    releases.sort_by_key(|release| Reverse(build_number(&release.version)));
    let mut kept: BTreeMap<String, usize> = BTreeMap::new();
    releases.retain(|release| {
        let count = kept.entry(release.game_version.clone()).or_default();
        *count += 1;
        *count <= RELEASES_PER_GAME_VERSION
    });
    releases
}

/// Client for the repository. The release list is fetched once.
#[derive(Clone)]
pub struct LdtteamClient {
    http: reqwest::Client,
    base: String,
    releases: Arc<OnceCell<Vec<Release>>>,
}

impl Default for LdtteamClient {
    fn default() -> Self {
        Self::new()
    }
}

impl LdtteamClient {
    pub fn new() -> Self {
        Self::with_base(BASE_URL)
    }

    /// Use another repository (tests serving local files).
    pub fn with_base(base: impl Into<String>) -> Self {
        Self {
            http: reqwest::Client::builder()
                .user_agent(concat!("mc-manager/", env!("CARGO_PKG_VERSION")))
                .timeout(Duration::from_secs(20))
                .build()
                .expect("static HTTP client configuration is valid"),
            base: base.into(),
            releases: Arc::default(),
        }
    }

    /// The body of `url`, or `None` when it does not exist.
    async fn get(&self, url: &str) -> Result<Option<String>> {
        let response = get_with_retry(&self.http, url, &[])
            .await
            .map_err(|source| LdtteamError::Request {
                url: url.to_string(),
                source,
            })?;
        match response.status.as_u16() {
            404 => Ok(None),
            _ if response.status.is_success() => Ok(Some(response.body)),
            status => Err(LdtteamError::HttpStatus {
                status,
                url: url.to_string(),
            }),
        }
    }

    async fn releases(&self) -> Result<&[Release]> {
        let releases = self.releases.get_or_try_init(|| async {
            let url = format!("{}/{MINECOLONIES}/maven-metadata.xml", self.base);
            let metadata = self.get(&url).await?;
            let metadata = metadata.ok_or(LdtteamError::MissingFile(url))?;
            Ok(newest_releases(&maven::versions(&metadata)))
        });
        releases.await.map(Vec::as_slice)
    }

    /// The team's other mods that `artifact` `version` was built with.
    async fn pins(&self, artifact: &str, version: &str) -> Result<Vec<(String, String)>> {
        let url = format!(
            "{}/{artifact}/{version}/{artifact}-{version}.pom",
            self.base
        );
        let pom = self.get(&url).await?;
        let pom = pom.ok_or(LdtteamError::MissingFile(url))?;
        let mut pins = maven::dependencies(&pom, GROUP);
        pins.retain(|(name, version)| project(name).is_some() && is_safe_version(version));
        Ok(pins)
    }

    /// One downloadable build.
    async fn file(
        &self,
        project: &Project,
        version: &str,
        game_versions: &[String],
    ) -> Result<CatalogVersionFile> {
        let artifact = project.artifact;
        let dependencies = self.pins(artifact, version).await?;
        // Some builds publish the mod under a `main` classifier.
        for name in [
            format!("{artifact}-{version}.jar"),
            format!("{artifact}-{version}-main.jar"),
        ] {
            let url = format!("{}/{artifact}/{version}/{name}", self.base);
            let Some(digest) = self.get(&format!("{url}.sha512")).await? else {
                continue;
            };
            let sha512 = hex_to_sha512(&digest)
                .ok_or_else(|| LdtteamError::MissingFile(format!("{name} (bad checksum)")))?;
            return Ok(CatalogVersionFile {
                file_name: name,
                download_url: url,
                version_number: version.to_string(),
                display_name: None,
                game_versions: game_versions.to_vec(),
                loaders: vec![Loader::NeoForge.id().to_string()],
                size_bytes: None,
                sha512: Some(sha512),
                source: ModSource::Ldtteam {
                    artifact: artifact.to_string(),
                },
                project_name: project.title.to_string(),
                dependencies: dependencies.into_iter().map(|(name, _)| name).collect(),
            });
        }
        Err(LdtteamError::MissingFile(format!("{artifact} {version}")))
    }

    /// The builds of `artifact` in the newest MineColonies releases, newest
    /// first.
    async fn files(&self, artifact: &str) -> Result<Vec<CatalogVersionFile>> {
        let Some(project) = project(artifact) else {
            return Ok(Vec::new());
        };
        let builds = self.releases().await?.iter().map(|release| async move {
            let version = if artifact == MINECOLONIES {
                Some(release.version.clone())
            } else {
                let pins = self.pins(MINECOLONIES, &release.version).await?;
                pins.into_iter()
                    .find(|(name, _)| name == artifact)
                    .map(|(_, version)| version)
            };
            Ok((version, release.game_version.clone()))
        });
        let mut game_versions: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (version, game_version) in try_join_all(builds).await? {
            let supported = game_versions
                .entry(version.unwrap_or_default())
                .or_default();
            if !supported.contains(&game_version) {
                supported.push(game_version);
            }
        }
        game_versions.remove("");

        let files = game_versions
            .iter()
            .map(|(version, supported)| self.file(project, version, supported));
        let mut found = Vec::new();
        let mut failure = None;
        for file in join_all(files).await {
            match file {
                Ok(file) => found.push(file),
                Err(err) => {
                    tracing::warn!(artifact, error = %err, "LDTTeam: build skipped");
                    failure = Some(err);
                }
            }
        }
        if let (true, Some(err)) = (found.is_empty(), failure) {
            return Err(err);
        }
        found.sort_by_key(|file| Reverse(build_number(&file.version_number)));
        Ok(found)
    }

    /// The builds an installed `artifact` can be updated to, newest first.
    /// A build newer than all of them (a snapshot the user installed) is
    /// its own newest version: updating must never go back.
    pub async fn updates(
        &self,
        artifact: &str,
        installed: &str,
        game_version: &str,
    ) -> Result<Vec<CatalogVersionFile>> {
        let mut files = self.files(artifact).await?;
        files.retain(|file| file.supports_game(game_version));
        let newest = files.first().map(|f| build_number(&f.version_number));
        if newest.is_some_and(|newest| newest < build_number(installed)) {
            let project = project(artifact).filter(|_| is_safe_version(installed));
            let project = project.ok_or_else(|| LdtteamError::MissingFile(installed.into()))?;
            let supported = [game_version.to_string()];
            return Ok(vec![self.file(project, installed, &supported).await?]);
        }
        Ok(files)
    }
}

/// [`LdtteamClient`] as a catalog source.
#[derive(Clone, Default)]
pub struct LdtteamSource {
    client: LdtteamClient,
}

impl LdtteamSource {
    pub fn with_client(client: LdtteamClient) -> Self {
        Self { client }
    }

    async fn hit(&self, project: &Project) -> std::result::Result<CatalogHit, String> {
        let releases = self.client.releases().await.map_err(|err| {
            tracing::warn!(error = %err, "catalog: LDTTeam release list failed");
            err.to_string()
        })?;
        let mut game_versions: Vec<String> =
            releases.iter().map(|r| r.game_version.clone()).collect();
        game_versions.sort_by_key(|version| Reverse(release_version_key(version)));
        game_versions.dedup();
        Ok(CatalogHit {
            key: normalized_title(project.title),
            title: project.title.to_string(),
            description: project.description.to_string(),
            source: SOURCE_NAME.to_string(),
            version_key: project.artifact.to_string(),
            game_versions,
            loaders: vec![Loader::NeoForge.id().to_string()],
            ..CatalogHit::default()
        })
    }
}

#[async_trait]
impl CatalogSource for LdtteamSource {
    fn name(&self) -> &'static str {
        SOURCE_NAME
    }

    async fn search(
        &self,
        query: &str,
        game_version: Option<&str>,
        kind: CatalogKind,
    ) -> Vec<CatalogHit> {
        self.try_search(query, game_version, None, kind)
            .await
            .unwrap_or_default()
    }

    /// Only asks the server when the query names one of its mods.
    async fn try_search(
        &self,
        query: &str,
        game_version: Option<&str>,
        _loader: Option<&str>,
        kind: CatalogKind,
    ) -> std::result::Result<Vec<CatalogHit>, String> {
        let mut hits = Vec::new();
        if kind == CatalogKind::Mod {
            for project in &PROJECTS {
                if title_matches_query(project.title, query) {
                    hits.push(self.hit(project).await?);
                }
            }
        }
        hits.retain(|hit| game_version.is_none_or(|version| hit.supports_game(version)));
        Ok(hits)
    }

    async fn get_versions(&self, hit: &CatalogHit) -> Vec<CatalogVersionFile> {
        self.client
            .files(&hit.version_key)
            .await
            .unwrap_or_else(|err| {
                tracing::warn!(artifact = %hit.version_key, error = %err, "catalog: LDTTeam version fetch failed");
                Vec::new()
            })
    }

    async fn lookup(
        &self,
        link: &ProjectLink,
        _wanted: CatalogKind,
    ) -> std::result::Result<Option<LinkedProject>, String> {
        let Some(project) = project(&link.project.to_lowercase()) else {
            return Ok(None);
        };
        Ok(Some(LinkedProject {
            hit: self.hit(project).await?,
            kind: LinkKind::Mod,
        }))
    }

    async fn pinned_dependency(
        &self,
        parent: &CatalogVersionFile,
        slug: &str,
    ) -> Option<CatalogVersionFile> {
        let ModSource::Ldtteam { artifact } = &parent.source else {
            return None;
        };
        let found = async {
            let pins = self.client.pins(artifact, &parent.version_number).await?;
            let missing = || LdtteamError::MissingFile(slug.to_string());
            let (_, version) = pins
                .iter()
                .find(|(name, _)| name == slug)
                .ok_or_else(missing)?;
            let project = project(slug).ok_or_else(missing)?;
            self.client
                .file(project, version, &parent.game_versions)
                .await
        };
        found
            .await
            .inspect_err(|err| tracing::warn!(slug, error = %err, "LDTTeam: dependency not found"))
            .ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mods::catalog::Catalog;
    use crate::mods::http::test_server::serve_paths;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn pom(pins: &[(&str, &str)]) -> Vec<u8> {
        let dependency = |(artifact, version): &(&str, &str)| {
            format!(
                "<dependency><groupId>{GROUP}</groupId><artifactId>{artifact}</artifactId>\
                 <version>{version}</version></dependency>"
            )
        };
        pins.iter().map(dependency).collect::<String>().into_bytes()
    }

    /// Two MineColonies releases; the newer one needs a newer Structurize.
    fn client() -> (LdtteamClient, Arc<AtomicUsize>) {
        let digest = "ab".repeat(64).into_bytes();
        let versions = ["1.1.9-1.21.1", "1.1.10-1.21.1", "1.1.11-1.21.1-snapshot"];
        let metadata: String = versions
            .iter()
            .map(|v| format!("<version>{v}</version>"))
            .collect();
        let mut docs = HashMap::from([(
            "/minecolonies/maven-metadata.xml".to_string(),
            metadata.into_bytes(),
        )]);
        let mut build = |artifact: &str, version: &str, suffix: &str, pins: &[(&str, &str)]| {
            let path = format!("/{artifact}/{version}/{artifact}-{version}");
            docs.insert(format!("{path}.pom"), pom(pins));
            docs.insert(format!("{path}{suffix}.jar.sha512"), digest.clone());
        };
        let domum = ("domum-ornamentum", "1.0.223-snapshot");
        let tools = ("datagenerators", "0.1");
        build(
            "minecolonies",
            versions[0],
            "",
            &[("structurize", "1.0.8-1.21.1"), domum],
        );
        build(
            "minecolonies",
            versions[1],
            "",
            &[("structurize", "1.0.12-1.21.1"), domum, tools],
        );
        build("structurize", "1.0.8-1.21.1", "", &[]);
        build("structurize", "1.0.12-1.21.1", "", &[domum]);
        build("structurize", "1.0.20-1.21.1-snapshot", "", &[]);
        build("domum-ornamentum", domum.1, "-main", &[]);
        let (base, requests) = serve_paths(docs);
        (LdtteamClient::with_base(base), requests)
    }

    fn catalog() -> Catalog {
        Catalog::new(vec![Arc::new(LdtteamSource::with_client(client().0))])
            .with_loader(Some("neoforge"))
    }

    #[test]
    fn releases_are_stable_startable_and_sorted_by_number() {
        let versions = strings(&[
            "1.1.9-1.21.1",
            "1.1.10-1.21.1",
            "1.1.11-1.21.1-snapshot",
            "1.20.1-1.1.1332",
            "1.21.1-1.1.700-BETA",
            "1.1.5-26.4",
            "junk",
            "../1-1.21.1",
        ]);
        let found: Vec<String> = newest_releases(&versions)
            .into_iter()
            .map(|r| r.version)
            .collect();
        assert_eq!(found, ["1.1.10-1.21.1", "1.1.9-1.21.1", "1.1.5-26.4"]);

        let many: Vec<String> = (0..20).map(|n| format!("1.1.{n}-1.21.1")).collect();
        let newest = newest_releases(&many);
        assert_eq!(newest.len(), RELEASES_PER_GAME_VERSION);
        assert_eq!(newest[0].version, "1.1.19-1.21.1");
    }

    #[test]
    fn unsafe_versions_are_rejected() {
        assert!(is_safe_version("1.0.223-snapshot"));
        for bad in ["", "../1", "1/../../x", "${version}", "1.+"] {
            assert!(!is_safe_version(bad), "{bad}");
        }
    }

    #[tokio::test]
    async fn search_finds_minecolonies_and_skips_unrelated_queries() {
        let (client, requests) = client();
        let source = LdtteamSource::with_client(client);
        let search = |query: &'static str, game, kind| source.try_search(query, game, None, kind);
        assert!(search("sodium", None, CatalogKind::Mod)
            .await
            .unwrap()
            .is_empty());
        let packs = search("minecolonies", None, CatalogKind::ResourcePack).await;
        assert!(packs.unwrap().is_empty());
        assert_eq!(requests.load(Ordering::SeqCst), 0);

        let hits = search("colonies", Some("1.21.1"), CatalogKind::Mod)
            .await
            .unwrap();
        assert_eq!(hits[0].title, "MineColonies");
        assert_eq!(hits[0].game_versions, ["1.21.1"]);
        assert!(search("colonies", Some("1.20.1"), CatalogKind::Mod)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(requests.load(Ordering::SeqCst), 1, "the list is cached");
    }

    #[tokio::test]
    async fn an_unreachable_server_is_reported() {
        let (base, _) = serve_paths(HashMap::new());
        let source = LdtteamSource::with_client(LdtteamClient::with_base(base));
        let result = source.try_search("minecolonies", None, None, CatalogKind::Mod);
        assert!(result.await.is_err());
    }

    #[tokio::test]
    async fn dependencies_are_the_builds_the_release_was_made_with() {
        let catalog = catalog();
        let search = catalog
            .search("minecolonies", Some("1.21.1"), CatalogKind::Mod)
            .await;
        let files = catalog.get_versions(&search.hits[0]).await;
        let numbers: Vec<&str> = files.iter().map(|f| f.version_number.as_str()).collect();
        assert_eq!(numbers, ["1.1.10-1.21.1", "1.1.9-1.21.1"]);
        assert_eq!(files[0].dependencies, ["structurize", "domum-ornamentum"]);
        assert!(files[0].sha512.is_some());

        let dependency = |index: usize, slug: &'static str| {
            catalog.dependency_file(&files[index], slug, Some("1.21.1"))
        };
        let newer = dependency(0, "structurize").await.unwrap();
        let older = dependency(1, "structurize").await.unwrap();
        assert_eq!(newer.version_number, "1.0.12-1.21.1");
        assert_eq!(older.version_number, "1.0.8-1.21.1");
        let domum = dependency(0, "domum-ornamentum").await.unwrap();
        assert_eq!(
            domum.file_name,
            "domum-ornamentum-1.0.223-snapshot-main.jar"
        );
        assert_eq!(domum.game_versions, ["1.21.1"]);
        assert!(dependency(0, "unknown").await.is_err());
    }

    #[tokio::test]
    async fn updates_follow_the_releases_and_never_go_back() {
        let (client, _) = client();
        let newest = |installed: &'static str| {
            let client = client.clone();
            async move {
                let files = client
                    .updates("structurize", installed, "1.21.1")
                    .await
                    .unwrap();
                files[0].version_number.clone()
            }
        };
        assert_eq!(newest("1.0.8-1.21.1").await, "1.0.12-1.21.1");
        let snapshot = "1.0.20-1.21.1-snapshot";
        assert_eq!(newest(snapshot).await, snapshot);
        let other_game = client.updates("structurize", "1.0.8-1.21.1", "26.4").await;
        assert!(other_game.unwrap().is_empty());
    }

    #[tokio::test]
    async fn curseforge_and_github_links_find_the_project_without_a_key() {
        for link in [
            "https://www.curseforge.com/minecraft/mc-mods/minecolonies",
            "https://github.com/ldtteam/minecolonies",
        ] {
            let found = catalog()
                .search(link, Some("1.21.1"), CatalogKind::Mod)
                .await;
            assert!(found.from_link, "{link}");
            assert_eq!(found.hits.len(), 1, "{link}");
            assert!(found.notice.unwrap().contains(SOURCE_NAME), "{link}");
        }
    }
}
