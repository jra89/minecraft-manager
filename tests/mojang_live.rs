//! Live end-to-end tests against Mojang's public APIs.
//!
//! These require network access and are marked `#[ignore]` so the regular
//! `cargo test` run stays offline. Run with:
//!
//! ```sh
//! cargo test --test mojang_live -- --ignored --nocapture
//! ```

use std::time::Duration;

use mc_manager::core::mojang::{MojangClient, MojangError, CACHE_DIR, LIBRARIES_DIR};

fn temp_data_dir(test: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir()
        .join(format!("mc-manager-mojang-live-{}", std::process::id()))
        .join(test);
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn fast_client(data_dir: std::path::PathBuf) -> MojangClient {
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(120))
        .build()
        .unwrap();
    MojangClient::with_client(data_dir, http)
}

#[tokio::test]
#[ignore = "requires network"]
async fn version_manifest_fetch_and_cache() {
    let data_dir = temp_data_dir("manifest");
    let client = fast_client(data_dir.clone());

    let manifest = client.version_manifest(false).await.unwrap();
    assert!(!manifest.versions.is_empty());
    assert!(!manifest.latest.release.is_empty());
    assert!(manifest.versions[0].url.starts_with("https://"));

    // Cache file must now exist under data/mojang-cache/.
    let cache = data_dir.join(CACHE_DIR).join("version_manifest_v2.json");
    assert!(
        cache.exists(),
        "manifest cache missing at {}",
        cache.display()
    );
    let cached: mc_manager::core::mojang::Manifest =
        serde_json::from_str(&std::fs::read_to_string(cache).unwrap()).unwrap();
    assert_eq!(cached.latest.release, manifest.latest.release);

    // Second fetch (cache hit) agrees with the first.
    let again = client.version_manifest(false).await.unwrap();
    assert_eq!(again.latest.snapshot, manifest.latest.snapshot);

    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
#[ignore = "requires network"]
async fn version_json_fetch_cache_and_download_urls() {
    let data_dir = temp_data_dir("version");
    let client = fast_client(data_dir.clone());

    let version = client.version("1.21.11", false).await.unwrap();
    assert_eq!(version.id, "1.21.11");
    assert_eq!(version.main_class, "net.minecraft.client.main.Main");
    assert_eq!(version.java_version.major, 21);
    assert!(version.downloads.client.is_some());
    assert!(version.downloads.server.is_some());
    assert!(version.arguments["game"].as_array().is_some());
    assert!(!version.libraries.is_empty());

    // Cached under data/mojang-cache/versions/ and verifies against the
    // manifest entry's sha1.
    let cache = data_dir
        .join(CACHE_DIR)
        .join("versions")
        .join("1.21.11.json");
    assert!(
        cache.exists(),
        "version cache missing at {}",
        cache.display()
    );
    let entry = client.version_entry("1.21.11").await.unwrap();
    let text = std::fs::read_to_string(&cache).unwrap();
    assert_eq!(
        mc_manager::core::mojang::sha1_hex(text.as_bytes()),
        entry.sha1.to_lowercase()
    );

    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
#[ignore = "requires network"]
async fn asset_index_asset_object_and_library_download() {
    let data_dir = temp_data_dir("assets");
    let client = fast_client(data_dir.clone());

    let version = client.version("1.21.11", false).await.unwrap();

    // Asset index: fetch, cache, look up an icon.
    let index = client
        .asset_index(&version.asset_index, false)
        .await
        .unwrap();
    assert!(!index.objects.is_empty());
    let icon_name = index
        .objects
        .keys()
        .find(|k| k.starts_with("icons/"))
        .expect("icons in asset index")
        .clone();
    let icon = &index.objects[&icon_name];

    // Download the object; verifies sha1 (the object hash is its sha1).
    let path = client.download_asset(&index, &icon_name).await.unwrap();
    assert!(path.exists());
    assert_eq!(std::fs::metadata(&path).unwrap().len(), icon.size as u64);
    let rel = path
        .strip_prefix(&data_dir)
        .unwrap()
        .to_string_lossy()
        .to_string();
    assert!(rel.starts_with("assets/objects/"), "unexpected path {rel}");

    let url = mc_manager::core::mojang::asset_object_url(&icon.hash).unwrap();

    // Verified file: skip (no download).
    let skipped = client
        .download_with_sha1(&url, &path, Some(&icon.hash))
        .await
        .unwrap();
    assert!(!skipped, "verified asset object should be skipped");

    // Corrupt the file: next download must refetch and repair it.
    std::fs::write(&path, b"corrupted").unwrap();
    let redownloaded = client
        .download_with_sha1(&url, &path, Some(&icon.hash))
        .await
        .unwrap();
    assert!(redownloaded);
    assert_eq!(std::fs::metadata(&path).unwrap().len(), icon.size as u64);

    // A wrong expected sha1 must produce a typed Sha1Mismatch error.
    let bad_dest = data_dir.join("bad.bin");
    let err = client
        .download_with_sha1(
            &url,
            &bad_dest,
            Some("0000000000000000000000000000000000000000"),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, MojangError::Sha1Mismatch { .. }));
    let _ = std::fs::remove_file(bad_dest);

    // Unknown asset name -> AssetNotFound.
    let err = client
        .download_asset(&index, "does/not/exist.png")
        .await
        .unwrap_err();
    assert!(matches!(err, MojangError::AssetNotFound { .. }));

    // Library: downloaded at its maven path under data/libraries/.
    let lib = &version.libraries[0];
    let path = client.download_library(lib).await.unwrap();
    assert!(path.exists(), "library missing at {}", path.display());
    let rel = path
        .strip_prefix(&data_dir)
        .unwrap()
        .to_string_lossy()
        .to_string();
    assert!(
        rel.starts_with(&format!("{LIBRARIES_DIR}/")),
        "library not under {LIBRARIES_DIR}: {rel}"
    );
    let expected_rel = mc_manager::core::mojang::library_artifact_rel_path(lib).unwrap();
    assert_eq!(rel, format!("{LIBRARIES_DIR}/{expected_rel}"));
    // Live consistency: Mojang's artifact path agrees with the maven path
    // derived from the library coordinates.
    assert_eq!(
        expected_rel,
        mc_manager::core::mojang::maven_path_from_name(&lib.name).unwrap()
    );

    let _ = std::fs::remove_dir_all(&data_dir);
}
