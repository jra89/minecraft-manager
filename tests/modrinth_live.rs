//! Live end-to-end tests against Modrinth's public API
//! (<https://api.modrinth.com/v2>).
//!
//! These require network access and are marked `#[ignore]` so the regular
//! `cargo test` run stays offline. Run with:
//!
//! ```sh
//! cargo test --test modrinth_live -- --ignored --nocapture
//! ```

use std::time::Duration;

use mc_manager::mods::modrinth::{
    sha512_hex, version_supports_game, ModrinthClient, ModrinthError, MrProjectType,
};

fn fast_client() -> ModrinthClient {
    let http = reqwest::Client::builder()
        .user_agent(concat!("mc-manager/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(120))
        .build()
        .unwrap();
    ModrinthClient::with_client(http)
}

#[tokio::test]
#[ignore = "requires network"]
async fn search_sodium_returns_hits() {
    let client = fast_client();

    let hits = client
        .search("sodium", MrProjectType::Mod, None, None)
        .await
        .unwrap();
    assert!(!hits.is_empty(), "search for 'sodium' returned no hits");
    let sodium = hits
        .iter()
        .find(|hit| hit.slug == "sodium")
        .expect("sodium itself in hits");
    assert!(!sodium.title.is_empty());
    assert!(!sodium.description.is_empty());
    assert!(sodium.downloads > 0);
    assert!(sodium
        .icon_url
        .as_deref()
        .unwrap_or("")
        .starts_with("https://"));

    // The same search restricted to a specific game version must still
    // succeed (it may return fewer hits, even none).
    let filtered = client
        .search("sodium", MrProjectType::Mod, Some("1.21.1"), None)
        .await
        .unwrap();
    for hit in &filtered {
        assert!(!hit.slug.is_empty());
    }
    println!(
        "search 'sodium': {} hits ({} filtered to 1.21.1)",
        hits.len(),
        filtered.len()
    );
}

#[tokio::test]
#[ignore = "requires network"]
async fn project_and_versions_flow() {
    let client = fast_client();

    let project = client.project("sodium").await.unwrap();
    assert_eq!(project.slug, "sodium");
    assert_eq!(project.project_type, "mod");
    assert!(!project.game_versions.is_empty());
    assert!(!project.versions.is_empty());
    // Use the newest *stable* game version: rc/pre-release builds are
    // served against their final version, so an exact game-version match
    // assertion requires a stable one.
    let newest = project
        .game_versions
        .iter()
        .rev()
        .find(|v| !v.contains('-'))
        .expect("a stable game version")
        .clone();

    // Versions for the newest supported game version.
    let versions = client
        .project_versions("sodium", Some(&newest))
        .await
        .unwrap();
    assert!(
        !versions.is_empty(),
        "no versions for game version {newest}"
    );
    for version in &versions {
        assert_eq!(
            version.project_id.as_deref(),
            Some(project.id.as_str()),
            "version {} belongs to another project",
            version.version_number
        );
        // The version supports the requested game version (the client
        // filters with base equivalence, so an rc-only build may match a
        // stable request).
        assert!(version_supports_game(version, &newest));
        // Each version must expose a downloadable primary file with hashes.
        let url = version
            .download_url()
            .unwrap_or_else(|| panic!("no download url for {}", version.version_number));
        assert!(url.starts_with("https://cdn.modrinth.com/"));
        assert!(version.sha512().is_some());
        assert!(version.file_size().is_some());
    }
    println!(
        "project sodium: {} versions for {newest} (newest first: {})",
        versions.len(),
        versions[0].display_name()
    );
}

#[tokio::test]
#[ignore = "requires network"]
async fn download_verifies_hashes_and_skips() {
    let client = fast_client();
    let dir = std::env::temp_dir().join(format!("mc-manager-modrinth-live-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Pick a smallish version so the test stays fast.
    let versions = client.project_versions("sodium", None).await.unwrap();
    let version = versions
        .iter()
        .find(|v| v.file_size().is_some_and(|s| s < 2_000_000))
        .unwrap_or(&versions[0]);
    let file_name = version
        .file_name()
        .unwrap_or_else(|| panic!("no file name for {}", version.version_number))
        .to_string();
    let dest = dir.join(&file_name);
    let expected_sha512 = version
        .sha512()
        .unwrap_or_else(|| panic!("no sha512 for {}", version.version_number))
        .to_string();
    let expected_size = version
        .file_size()
        .unwrap_or_else(|| panic!("no file size for {}", version.version_number));

    // First download: happens, verifies size and sha512 of the on-disk file.
    assert!(
        client.download_version(version, &dest).await.unwrap(),
        "first download must happen"
    );
    let data = std::fs::read(&dest).unwrap();
    assert_eq!(data.len() as u64, expected_size);
    assert_eq!(sha512_hex(&data), expected_sha512);
    assert!(
        !dest.with_extension("part").exists(),
        "temp file must be renamed"
    );

    // Second download: the file already verifies, so it is skipped.
    assert!(
        !client.download_version(version, &dest).await.unwrap(),
        "verified file must be skipped"
    );

    // Corrupt the file: the next download must refetch and repair it.
    std::fs::write(&dest, b"corrupted").unwrap();
    assert!(client.download_version(version, &dest).await.unwrap());
    assert_eq!(std::fs::read(&dest).unwrap(), data);

    // A wrong expected hash must produce a typed Sha512Mismatch error and
    // leave no file behind.
    let bad = dir.join("bad.jar");
    let err = client
        .download_with_hashes(
            version.download_url().unwrap(),
            &bad,
            Some("0".repeat(128).as_str()),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, ModrinthError::Sha512Mismatch { .. }),
        "{err:?}"
    );
    assert!(
        !bad.exists(),
        "failed download must not leave a file behind"
    );

    println!(
        "downloaded {file_name} ({} bytes) and verified sha512",
        data.len()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
#[ignore = "requires network"]
async fn unknown_project_is_http_404() {
    let client = fast_client();
    let err = client
        .project("definitely-not-a-real-project-xyz-123")
        .await
        .unwrap_err();
    match err {
        ModrinthError::HttpStatus { status, .. } => assert_eq!(status, 404),
        other => panic!("expected HttpStatus(404), got: {other:?}"),
    }
}

/// Modrinth names required mods by project id; an installed one is recorded
/// by its slug and must still be recognized.
#[tokio::test]
#[ignore = "live network access to api.modrinth.com"]
async fn required_mods_are_matched_with_installed_ones() {
    use mc_manager::core::mod_install::find_required_mods;
    use mc_manager::mods::catalog::{Catalog, CatalogHit};

    let settings = mc_manager::model::settings::Settings::default();
    let catalog = Catalog::from_settings(&settings).with_loader(Some("neoforge"));
    let hit = CatalogHit {
        title: "Reese's Sodium Options".to_string(),
        source: "Modrinth".to_string(),
        version_key: "reeses-sodium-options".to_string(),
        ..Default::default()
    };
    let files = catalog.get_versions(&hit).await;
    let file = files.iter().find(|f| f.supports_game("1.21.1")).unwrap();
    let root = std::slice::from_ref(file);

    let needed = find_required_mods(&catalog, Some("1.21.1"), root, &[]).await;
    assert_eq!(needed.files[0].project_name, "Sodium");

    let installed = [needed.files[0].mod_entry()];
    let needed = find_required_mods(&catalog, Some("1.21.1"), root, &installed).await;
    assert!(needed.files.is_empty(), "{:?}", needed.files);
    assert_eq!(needed.skipped, ["Sodium"]);
}
