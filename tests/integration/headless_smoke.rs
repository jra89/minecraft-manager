//! Headless end-to-end smoke test (task #82) — the full product flow
//! against a temp data dir, with **no network access and no display**:
//!
//! 1. create an installation (registry + manifest),
//! 2. add a mod **with a required dependency** (mock catalog + fake
//!    downloader),
//! 3. add a resource pack (fake downloader),
//! 4. create a backup and verify the exact backed-up file set,
//! 5. build the launch plan (hermetic Mojang cache + fake Java runtime)
//!    and assert the key arguments,
//! 6. enable the dedicated server and provision its files (pre-seeded
//!    shared jar — no download),
//! 7. verify `eula.txt` and `server.properties`,
//! 8. run one LLM dispatcher action (`list_installations`) against the
//!    temp dir,
//! 9. delete the installation.
//!
//! Every network dependency is mocked: the mod/pack "downloads" are
//! written by a fake downloader closure, the mod database is an
//! in-process fake [`CatalogSource`], and the client files are pre-seeded
//! in the shared store (Mojang cache + fake classpath + fake Java).
//!
//! Run: `cargo test --test headless_smoke`

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mc_manager::core::backup::backup_installation;
use mc_manager::core::client_install::RuleContext;
use mc_manager::core::launcher::{self, build_classpath};
use mc_manager::core::mod_install::{add_mod, add_pack, resolve_dependencies, ModInstallError};
use mc_manager::core::mojang::{self, VersionManifest};
use mc_manager::core::server_files::{self, ServerStatus};
use mc_manager::core::server_process::{self, ServerManager};
use mc_manager::llm::tools::{self, ActionState, AppAction};
use mc_manager::model::installation::{
    self, create_installation, delete_installation, list_installations, load_installation,
    save_installation, ModSource,
};
use mc_manager::model::settings::Settings;
use mc_manager::mods::catalog::{
    normalized_title, Catalog, CatalogHit, CatalogKind, CatalogSource, CatalogVersionFile,
};

const VERSION_ID: &str = "1.21.11";
const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/mojang/1.21.11.json"
);
const FAKE_SERVER_JAR: &[u8] = b"fake shared server jar bytes";

fn temp_data_dir() -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("mc-manager-headless-smoke-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

// ---------------------------------------------------------------------------
// Mock catalog: one mod with a dependency, one resource pack
// ---------------------------------------------------------------------------

struct SmokeCatalog;

#[async_trait::async_trait]
impl CatalogSource for SmokeCatalog {
    fn name(&self) -> &'static str {
        "FakeDB"
    }

    async fn search(
        &self,
        query: &str,
        _game_version: Option<&str>,
        kind: CatalogKind,
    ) -> Vec<CatalogHit> {
        let hit = |key: &str, title: &str, version_key: &str| CatalogHit {
            key: key.to_string(),
            title: title.to_string(),
            description: format!("fake {title} for tests"),
            downloads: 42,
            icon_url: None,
            source: "FakeDB".to_string(),
            version_key: version_key.to_string(),
            ..Default::default()
        };
        match (kind, normalized_title(query).as_str()) {
            (CatalogKind::Mod, "sodium") => vec![hit("sodium", "Sodium", "sodium")],
            (CatalogKind::Mod, "fabric api") => vec![hit("fabric api", "Fabric API", "fabric-api")],
            (CatalogKind::ResourcePack, "conquest") => {
                vec![hit("conquest", "Conquest Pack", "conquest-pack")]
            }
            _ => Vec::new(),
        }
    }

    async fn get_versions(&self, hit: &CatalogHit) -> Vec<CatalogVersionFile> {
        let vf = |file_name: &str,
                  url: &str,
                  version: &str,
                  source: ModSource,
                  project: &str,
                  deps: &[&str]| CatalogVersionFile {
            file_name: file_name.to_string(),
            download_url: url.to_string(),
            version_number: version.to_string(),
            display_name: None,
            game_versions: vec![VERSION_ID.to_string()],
            loaders: Vec::new(),
            size_bytes: Some(64),
            sha512: None,
            source,
            project_name: project.to_string(),
            dependencies: deps.iter().map(|s| s.to_string()).collect(),
        };
        match hit.version_key.as_str() {
            "sodium" => vec![vf(
                "sodium-0.6.0+1.21.11.jar",
                "http://fake.test/sodium.jar",
                "0.6.0+1.21.11",
                ModSource::Modrinth {
                    slug: "sodium".into(),
                },
                "Sodium",
                &["fabric-api"],
            )],
            "fabric-api" => vec![vf(
                "fabric-api-0.12.0.jar",
                "http://fake.test/fabric-api.jar",
                "0.12.0",
                ModSource::Modrinth {
                    slug: "fabric-api".into(),
                },
                "Fabric API",
                &[],
            )],
            "conquest-pack" => vec![vf(
                "conquest-pack-2.0.3.zip",
                "http://fake.test/conquest.zip",
                "2.0.3",
                ModSource::Modrinth {
                    slug: "conquest-pack".into(),
                },
                "Conquest Pack",
                &[],
            )],
            _ => Vec::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// Hermetic data dir: Mojang cache + fake Java + pre-seeded server jar
// ---------------------------------------------------------------------------

fn seed_mojang_cache(dir: &Path) {
    let cache = dir.join(mojang::CACHE_DIR);
    std::fs::create_dir_all(cache.join("versions")).unwrap();
    std::fs::create_dir_all(cache.join("assets")).unwrap();
    let manifest = serde_json::json!({
        "latest": {"release": VERSION_ID, "snapshot": "26.3-snapshot"},
        "versions": [{
            "id": VERSION_ID,
            "type": "release",
            "url": "https://piston-meta.mojang.com/v1/packages/deadbeef/1.21.11.json",
            "sha1": "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
            "releaseTime": "2025-12-09T12:23:30+00:00",
            "time": "2025-12-09T12:23:30+00:00"
        }]
    });
    std::fs::write(cache.join("version_manifest_v2.json"), manifest.to_string()).unwrap();
    std::fs::copy(FIXTURE, cache.join("versions").join("1.21.11.json")).unwrap();
    std::fs::write(
        cache.join("assets").join("29.json"),
        r#"{"objects":{"textures/block/dirt.png":{"hash":"012345648abcdef012345648abcdef01234564","size":123}}}"#,
    )
    .unwrap();
}

/// Fake Temurin-style runtime: `data/java/21/jdk/bin/java` answering
/// `java -version` with a 21 banner.
fn install_fake_java(dir: &Path) -> PathBuf {
    let bin = dir.join("java").join("21").join("jdk").join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let java = bin.join("java");
    let script = "#!/bin/sh\necho \"openjdk version \\\"21.0.2\\\" 2024-01-16\" >&2\n";
    std::fs::write(&java, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&java, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    java
}

/// Touch every classpath file of the fixture version so
/// `build_launch_command` takes the no-download fast path (offline).
fn touch_classpath(dir: &Path, version: &VersionManifest) {
    for path in build_classpath(version, dir, &RuleContext::current()) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, b"dummy").unwrap();
    }
}

/// A fake downloader: writes deterministic bytes, records the URL, never
/// touches the network.
fn fake_downloader(
    downloads: &mut Vec<String>,
) -> impl FnMut(&str, &Path) -> Result<(), ModInstallError> + '_ {
    move |url, dest| {
        downloads.push(url.to_string());
        std::fs::write(dest, format!("fake bytes for {url}")).map_err(Into::into)
    }
}

// ---------------------------------------------------------------------------
// The smoke test
// ---------------------------------------------------------------------------

#[tokio::test]
async fn headless_smoke_full_installation_lifecycle() {
    let dir = temp_data_dir();
    let java = install_fake_java(&dir);
    seed_mojang_cache(&dir);
    // The shared server jar is pre-seeded: provisioning must not download.
    let shared = dir.join(server_files::SERVERS_DIR).join(VERSION_ID);
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(shared.join(server_files::SERVER_JAR), FAKE_SERVER_JAR).unwrap();

    let fixture = std::fs::read_to_string(FIXTURE).unwrap();
    let version: VersionManifest = serde_json::from_str(&fixture).unwrap();
    touch_classpath(&dir, &version);

    let catalog = Catalog::new(vec![Arc::new(SmokeCatalog)]);
    let install_name = "Smoke";

    // -- 1. Create the installation --------------------------------------
    let created = create_installation(&dir, install_name, VERSION_ID, false)
        .unwrap_or_else(|e| panic!("create_installation: {e}"));
    let name = created.name.clone();
    assert_eq!(name, install_name, "no collision expected");
    let install_dir = installation::installation_dir(&dir, &name);
    assert!(
        install_dir.join("mc-manager.json").is_file(),
        "manifest exists"
    );

    // -- 2. Add a mod with a required dependency (mock catalog) -----------
    let hits = catalog
        .search_all("sodium", Some(VERSION_ID), CatalogKind::Mod)
        .await;
    assert_eq!(hits.len(), 1, "the mock catalog has one sodium hit");
    let main_vfs = catalog.get_versions(&hits[0]).await;
    assert_eq!(main_vfs.len(), 1);
    let main_vf = main_vfs[0].clone();
    assert_eq!(
        main_vf.dependencies,
        vec!["fabric-api".to_string()],
        "the mod declares a required dependency"
    );

    let dep_hits = catalog
        .search_all("fabric api", Some(VERSION_ID), CatalogKind::Mod)
        .await;
    assert_eq!(dep_hits.len(), 1, "the dependency resolves to a hit");
    let dep_vfs = catalog.get_versions(&dep_hits[0]).await;
    assert_eq!(dep_vfs.len(), 1);
    let dep_vf = dep_vfs[0].clone();
    assert!(dep_vf.dependencies.is_empty(), "the dependency is a leaf");

    // Dependency resolution: root + its dependency, both to install.
    // (mod_entry() drops the file's dependency list — the resolver reads
    // ModEntry.dependencies, as the browser add-flow does.)
    let mut main_entry = main_vf.mod_entry();
    main_entry.dependencies = main_vf.dependencies.clone();
    let mut dep_entry = dep_vf.mod_entry();
    dep_entry.dependencies = dep_vf.dependencies.clone();
    let roots = vec![main_entry];
    let mut candidates: BTreeMap<String, _> = BTreeMap::new();
    candidates.insert("sodium".to_string(), roots[0].clone());
    candidates.insert("fabric-api".to_string(), dep_entry);
    let resolution = resolve_dependencies(&roots, &candidates, &BTreeSet::new(), 3);
    assert_eq!(resolution.to_install, vec!["sodium", "fabric-api"]);
    assert!(resolution.unresolvable.is_empty(), "{resolution:?}");

    // Install both through the real add_mod path (fake downloader).
    let mut downloads = Vec::new();
    for vf in [&main_vf, &dep_vf] {
        add_mod(
            &dir,
            &name,
            vf.mod_entry(),
            &vf.download_url,
            None,
            fake_downloader(&mut downloads),
        )
        .unwrap_or_else(|e| panic!("add_mod {}: {e}", vf.file_name));
    }
    assert_eq!(
        downloads,
        vec![
            "http://fake.test/sodium.jar",
            "http://fake.test/fabric-api.jar"
        ]
    );

    let inst = load_installation(&dir, &name).unwrap();
    assert_eq!(inst.mods.len(), 2, "mod + dependency in the manifest");
    assert!(inst
        .mods
        .iter()
        .any(|m| m.project_name == "Sodium" && m.version_number == "0.6.0+1.21.11"));
    assert!(inst
        .mods
        .iter()
        .any(|m| m.project_name == "Fabric API" && m.version_number == "0.12.0"));
    assert!(install_dir
        .join("mods")
        .join("sodium-0.6.0+1.21.11.jar")
        .is_file());
    assert!(install_dir
        .join("mods")
        .join("fabric-api-0.12.0.jar")
        .is_file());

    // -- 3. Add a resource pack -------------------------------------------
    let pack_hits = catalog
        .search_all("conquest", Some(VERSION_ID), CatalogKind::ResourcePack)
        .await;
    assert_eq!(pack_hits.len(), 1, "the mock catalog has one pack hit");
    let pack_vfs = catalog.get_versions(&pack_hits[0]).await;
    let pack_vf = pack_vfs[0].clone();
    add_pack(
        &dir,
        &name,
        pack_vf.pack_entry(),
        &pack_vf.download_url,
        None,
        fake_downloader(&mut downloads),
    )
    .unwrap();
    assert!(downloads.last() == Some(&"http://fake.test/conquest.zip".to_string()));
    let inst = load_installation(&dir, &name).unwrap();
    assert_eq!(inst.resourcepacks.len(), 1);
    assert!(inst.resourcepacks[0].enabled, "a selected pack is enabled");
    assert!(install_dir
        .join("resourcepacks")
        .join("conquest-pack-2.0.3.zip")
        .is_file());

    // -- 4. Backup: exactly the necessary files ---------------------------
    // Give the backup a config file and an options.txt so the "if present"
    // entries are exercised too.
    std::fs::create_dir_all(install_dir.join("config")).unwrap();
    std::fs::write(install_dir.join("config").join("smoke.cfg"), "key=value\n").unwrap();
    launcher::ensure_options_txt(&install_dir).unwrap();

    let backup =
        backup_installation(&dir, &name).unwrap_or_else(|e| panic!("backup_installation: {e}"));
    assert_eq!(
        backup.files,
        vec![
            "config/smoke.cfg".to_string(),
            "mc-manager.json".to_string(),
            "options.txt".to_string()
        ],
        "the backup contains exactly the necessary files"
    );
    for rel in &backup.files {
        assert!(
            backup.dir.join(rel).is_file(),
            "backed-up file missing on disk: {rel}"
        );
    }
    // The manifest metadata records the same set.
    let meta: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(backup.dir.join("backup.json")).unwrap())
            .unwrap();
    let meta_files: Vec<String> = meta["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(meta_files, backup.files, "backup.json lists the same files");
    // Never backed up: mods, packs, jars, worlds.
    let listed = backup.files.join("\n");
    for forbidden in ["mods/", "resourcepacks/", "server.jar", "world"] {
        assert!(
            !listed.contains(forbidden),
            "{forbidden:?} must not be backed up"
        );
    }

    // -- 5. Launch plan: key arguments, all substituted -------------------
    let inst = load_installation(&dir, &name).unwrap();
    let plan = launcher::build_launch_command(&dir, &inst)
        .await
        .unwrap_or_else(|e| panic!("build_launch_command: {e}"));
    assert_eq!(plan.java_path, java, "the fake 21 runtime is used");
    assert_eq!(plan.java_required, 21, "requirement from the version JSON");
    assert_eq!(
        plan.cwd, install_dir,
        "the installation dir is the game dir"
    );
    assert!(
        plan.warnings.is_empty(),
        "nothing missing: {:?}",
        plan.warnings
    );

    let joined = plan.args.join(" ");
    assert!(
        plan.args
            .contains(&"net.minecraft.client.main.Main".to_string()),
        "main class present: {joined}"
    );
    assert!(plan.args.contains(&"-Xmx2G".to_string()), "{joined}");
    assert!(
        plan.args.windows(2).any(|w| w == ["--assetIndex", "29"]),
        "asset index arg: {joined}"
    );
    assert!(
        plan.args.contains(&install_dir.display().to_string()),
        "game dir arg: {joined}"
    );
    assert!(
        plan.args.windows(2).any(|w| w == ["--username", "Smoke"]),
        "offline identity derived from the install name: {joined}"
    );
    for arg in &plan.args {
        assert!(!arg.contains('{'), "unsubstituted variable in: {arg}");
    }
    // The asset index document landed where the client reads it.
    assert!(dir.join("assets").join("indexes").join("29.json").is_file());

    // -- 6. Enable the server + provision (no download) -------------------
    let mut inst = load_installation(&dir, &name).unwrap();
    inst.server.enabled = true;
    save_installation(&dir, &mut inst).unwrap();
    let status = server_files::provision_server(&dir, &inst)
        .await
        .unwrap_or_else(|e| panic!("provision_server: {e}"));
    match status {
        ServerStatus::Ready { jar_path } => {
            assert_eq!(
                jar_path,
                install_dir.join("server").join(server_files::SERVER_JAR)
            );
            assert_eq!(
                std::fs::read(&jar_path).unwrap(),
                FAKE_SERVER_JAR,
                "the local jar is a copy of the shared store jar"
            );
        }
        ServerStatus::NotProvisioned => panic!("an enabled server must provision"),
    }

    // -- 7. eula.txt + server.properties ----------------------------------
    let server_dir = install_dir.join("server");
    let created = server_process::ensure_eula(&server_dir).unwrap();
    assert!(created, "the EULA was absent and got written");
    assert_eq!(
        std::fs::read_to_string(server_dir.join("eula.txt")).unwrap(),
        "eula=true\n"
    );
    let props = std::fs::read_to_string(server_dir.join(server_files::SERVER_PROPERTIES)).unwrap();
    for line in [
        "server-port=25565",
        "level-name=world",
        "max-players=10",
        "motd=Minecraft Manager Server",
    ] {
        assert!(props.contains(line), "missing {line:?} in: {props}");
    }

    // -- 8. One dispatcher action (list_installations) --------------------
    let mut state = ActionState::new(
        dir.clone(),
        Settings::default(),
        tokio::runtime::Handle::current(),
        Arc::new(tokio::sync::Mutex::new(ServerManager::new(dir.clone()))),
    )
    .with_catalog(Catalog::new(vec![Arc::new(SmokeCatalog)]))
    .with_latest_version_source(Arc::new(NoLatest));
    let result = tools::execute(&mut state, AppAction::ListInstallations)
        .await
        .unwrap_or_else(|e| panic!("list_installations: {e}"));
    let data = result
        .data
        .as_ref()
        .and_then(|d| d.as_array())
        .expect("list_installations returns the installation list");
    assert_eq!(data.len(), 1, "exactly one installation: {data:?}");
    assert_eq!(data[0]["name"], install_name);
    assert_eq!(data[0]["mcVersion"], VERSION_ID);
    assert_eq!(data[0]["serverEnabled"], true, "the server was enabled");
    assert_eq!(data[0]["mods"], 2, "mod + dependency");
    assert_eq!(data[0]["resourcepacks"], 1);
    assert!(result.summary.contains(install_name), "{}", result.summary);

    // -- 9. Delete the installation ---------------------------------------
    delete_installation(&dir, &name).unwrap();
    assert!(!install_dir.exists(), "the installation directory is gone");
    assert!(
        list_installations(&dir).unwrap().is_empty(),
        "no installations left"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// No update data (irrelevant for this flow).
struct NoLatest;

#[async_trait::async_trait]
impl mc_manager::core::mod_install::LatestVersionSource for NoLatest {
    fn source_available(&self, _entry: &mc_manager::model::installation::ModEntry) -> bool {
        false
    }
    async fn latest_versions(
        &self,
        _entry: &mc_manager::model::installation::ModEntry,
        _game_version: &str,
    ) -> Vec<CatalogVersionFile> {
        Vec::new()
    }
}
