//! Live tests against the real CurseForge API.
//!
//! These are `#[ignore]`d: they need network access **and** an API key.
//! Export `CURSEFORGE_API_KEY` and run with:
//!
//! ```sh
//! CURSEFORGE_API_KEY=... cargo test --test curseforge_live -- --ignored
//! ```

use mc_manager::mods::curseforge::{CfProjectType, CurseForgeClient};

fn key() -> Option<String> {
    std::env::var("CURSEFORGE_API_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty())
}

#[tokio::test]
#[ignore = "requires network and the CURSEFORGE_API_KEY env var"]
async fn search_and_versions_flow() {
    let Some(api_key) = key() else {
        eprintln!("skipping: CURSEFORGE_API_KEY is not set");
        return;
    };

    let client = CurseForgeClient::with_api_key(Some(api_key));
    assert!(client.is_available());

    let mods = client
        .search("sodium", CfProjectType::Mod, Some("1.21.1"), None)
        .await
        .expect("search should succeed");
    assert!(!mods.is_empty(), "expected at least one search hit");
    for mod_ in &mods {
        assert!(!mod_.name.is_empty());
        eprintln!(
            "hit: {} (id={}, downloads={})",
            mod_.name, mod_.id, mod_.downloads
        );
    }

    // Pick the best-matching project and list its version files.
    let pick = mods
        .iter()
        .find(|m| m.name.eq_ignore_ascii_case("sodium"))
        .unwrap_or_else(|| mods.first().unwrap());
    let versions = client
        .project_versions(pick.id, Some("1.21.1"))
        .await
        .expect("project_versions should succeed");
    for v in &versions {
        if let Some(url) = v.download_url() {
            assert!(
                url.starts_with("https://"),
                "download URL should be absolute: {url}"
            );
        }
        assert!(v.file_name().is_some(), "file name should resolve");
        eprintln!(
            "version: {} ({})",
            v.display_name(),
            v.file_name().unwrap_or("?")
        );
    }

    // Resource-pack search must also work (classId=12).
    let packs = client
        .search("faithful", CfProjectType::ResourcePack, None, None)
        .await
        .expect("resource pack search should succeed");
    eprintln!("pack hits: {}", packs.len());

    // MineColonies (a Forge/NeoForge mod) must be findable by a partial
    // name, sorted by popularity, and expose its file list.
    let hits = client
        .search("colonies", CfProjectType::Mod, None, None)
        .await
        .expect("search should succeed");
    let mc = hits
        .iter()
        .find(|m| m.slug.as_deref() == Some("minecolonies"))
        .expect("MineColonies should be among the hits");
    assert!(!mc.game_versions().is_empty());
    let files = client
        .project_versions(mc.id, None)
        .await
        .expect("files endpoint should succeed");
    assert!(!files.is_empty(), "MineColonies should have files");
}

#[tokio::test]
#[ignore = "requires network and the CURSEFORGE_API_KEY env var"]
async fn unavailable_without_key() {
    let client = CurseForgeClient::with_api_key(None);
    assert!(!client.is_available());
    let err = client
        .search("sodium", CfProjectType::Mod, None, None)
        .await
        .expect_err("no key → unavailable");
    assert_eq!(
        err.to_string(),
        "CurseForge source unavailable (no API key)"
    );
}
