//! Live test: find MineColonies on LDTTeam's server and download it with
//! everything it needs.
//!
//! ```sh
//! cargo test --test ldtteam_live -- --ignored --nocapture
//! ```
//!
//! `LDTTEAM_LIVE_DIR` keeps the installation (about 80 MB).

use std::sync::Arc;

use mc_manager::core::server_process::ServerManager;
use mc_manager::llm::tools::{execute, ActionState, AppAction, ModSpec};
use mc_manager::model::installation;
use mc_manager::model::settings::Settings;
use mc_manager::mods::catalog::{Catalog, CatalogKind};

const GAME_VERSION: &str = "1.21.1";

#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads MineColonies from LDTTeam's server"]
async fn minecolonies_installs_with_everything_it_needs() {
    let dir = std::env::var_os("LDTTEAM_LIVE_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::env::temp_dir().join(format!("mc-manager-ldtteam-live-{}", std::process::id()))
        });
    let catalog = Catalog::from_settings(&Settings::default()).with_loader(Some("neoforge"));
    for query in [
        "minecolonies",
        "https://www.curseforge.com/minecraft/mc-mods/minecolonies",
    ] {
        let found = catalog
            .search(query, Some(GAME_VERSION), CatalogKind::Mod)
            .await;
        assert!(found.failures.is_empty(), "{:?}", found.failures);
        assert_eq!(found.hits[0].title, "MineColonies", "{query}");
        assert_eq!(found.hits[0].source, "LDTTeam", "{query}");
    }

    // Through the chat action, which adds the required mods itself.
    let server = Arc::new(tokio::sync::Mutex::new(ServerManager::new(&dir)));
    let runtime = tokio::runtime::Handle::current();
    let mut state = ActionState::new(dir.clone(), Settings::default(), runtime, server);
    let create = AppAction::CreateInstallation {
        name: "Colony".to_string(),
        mc_version: Some(GAME_VERSION.to_string()),
        loader: None,
        server_enabled: false,
        mods: vec![ModSpec {
            query: "minecolonies".to_string(),
            version: None,
        }],
    };
    let result = execute(&mut state, create).await.unwrap();
    println!("{}", result.summary);
    let installed = installation::load_installation(&dir, "Colony").unwrap();
    assert_eq!(installed.mods.len(), 5);
    assert_eq!(installed.active_loader(), Some("neoforge"));
    if std::env::var_os("LDTTEAM_LIVE_DIR").is_none() {
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Update from an older release, then go back.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads MineColonies twice from LDTTeam's server"]
async fn an_update_brings_the_needed_mods_along_and_can_be_undone() {
    let dir = std::env::temp_dir().join(format!("mc-manager-ldtteam-up-{}", std::process::id()));
    let catalog = Catalog::from_settings(&Settings::default()).with_loader(Some("neoforge"));
    let found = catalog
        .search("minecolonies", Some(GAME_VERSION), CatalogKind::Mod)
        .await;
    let versions = catalog.get_versions(&found.hits[0]).await;
    let old = versions.last().unwrap().version_number.clone();
    assert_ne!(old, versions[0].version_number);

    let server = Arc::new(tokio::sync::Mutex::new(ServerManager::new(&dir)));
    let runtime = tokio::runtime::Handle::current();
    let mut state = ActionState::new(dir.clone(), Settings::default(), runtime, server);
    let act = |name: &str, arguments: serde_json::Value| {
        AppAction::from_tool_call(name, &arguments.to_string()).unwrap()
    };
    let create = serde_json::json!({
        "name": "Colony", "mc_version": GAME_VERSION,
        "mods": [{ "query": "minecolonies", "version": old }],
    });
    execute(&mut state, act("create_installation", create))
        .await
        .unwrap();
    let mods = || {
        let inst = installation::load_installation(&dir, "Colony").unwrap();
        let folder = inst.dir(&dir).join("mods");
        let files = std::fs::read_dir(folder).unwrap().count();
        assert_eq!(files, inst.mods.len());
        let name = |m: &installation::ModEntry| format!("{} {}", m.project_name, m.version_number);
        inst.mods.iter().map(name).collect::<Vec<_>>()
    };
    let before = mods();

    let update = serde_json::json!({ "installation": "Colony", "mod_name": "MineColonies" });
    let updated = execute(&mut state, act("update_mod", update))
        .await
        .unwrap();
    println!("{}", updated.summary);
    let after = mods();
    let changed = before.iter().filter(|m| !after.contains(m)).count();
    assert!(changed > 1, "only MineColonies changed: {after:?}");
    assert_eq!(after.len(), 5);

    let back = serde_json::json!({ "installation": "Colony" });
    let back = execute(&mut state, act("go_back", back)).await.unwrap();
    println!("{}", back.summary);
    assert_eq!(mods(), before);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Without a Minecraft version, the installation gets one MineColonies
/// runs on instead of the latest release.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads MineColonies from LDTTeam's server"]
async fn minecolonies_picks_a_minecraft_version_it_runs_on() {
    let dir = std::env::temp_dir().join(format!(
        "mc-manager-ldtteam-live-version-{}",
        std::process::id()
    ));
    let server = Arc::new(tokio::sync::Mutex::new(ServerManager::new(&dir)));
    let runtime = tokio::runtime::Handle::current();
    let mut state = ActionState::new(dir.clone(), Settings::default(), runtime, server);
    let create = AppAction::CreateInstallation {
        name: "MineColonies Pack".to_string(),
        mc_version: None,
        loader: None,
        server_enabled: false,
        mods: vec![ModSpec {
            query: "MineColonies".to_string(),
            version: None,
        }],
    };
    let result = execute(&mut state, create).await.unwrap();
    println!("{}", result.summary);
    let installed = installation::load_installation(&dir, "MineColonies Pack").unwrap();
    let colonies = installed
        .mods
        .iter()
        .find(|m| m.project_name == "MineColonies")
        .expect("MineColonies is installed");
    println!("Minecraft {}, {}", installed.mc_version, colonies.file);
    assert!(installed.mods.len() > 1, "its required mods come along");
    let _ = std::fs::remove_dir_all(&dir);
}
