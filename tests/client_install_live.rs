//! Live end-to-end test: install the full client file set for a release
//! version into the shared MCManager data store and verify the result.
//!
//! Requires network. The first run downloads the complete file set
//! (~550 MB for 1.21.11: client jar, ~60 libraries incl. native archives,
//! and every asset object); later runs are idempotent and only re-verify.
//!
//! Run with:
//!
//! ```sh
//! cargo test --test client_install_live -- --ignored --nocapture
//! ```

use mc_manager::core::client_install::{ClientInstaller, InstallOptions, InstallProgress};
use mc_manager::core::mojang::{sha1_hex, MojangClient};

fn data_dir() -> std::path::PathBuf {
    dirs::data_local_dir()
        .expect("local data dir available")
        .join("MCManager")
}

fn sha1_file(path: &std::path::Path) -> String {
    sha1_hex(&std::fs::read(path).expect("read file for sha1"))
}

#[tokio::test]
#[ignore = "requires network; downloads the full client file set (~700 MB)"]
async fn install_1_21_11_complete_and_verified() -> anyhow::Result<()> {
    let dir = data_dir();
    std::fs::create_dir_all(&dir)?;
    let mojang = MojangClient::new(&dir);
    let installer = ClientInstaller::new(mojang);

    let mut options = InstallOptions::default();
    let last_hundred = std::cell::Cell::new(0u64);
    options.progress = Some(Box::new(move |p: InstallProgress| {
        if p.current_name.is_none() || p.files_done / 100 != last_hundred.get() / 100 {
            last_hundred.set(p.files_done);
            eprintln!("[{}/{}] {:?}", p.files_done, p.files_total, p.current_name);
        }
    }));

    let t0 = std::time::Instant::now();
    let result = installer.install("1.21.11", &mut options).await?;
    eprintln!("install run 1 took {:?}", t0.elapsed());

    assert!(result.game_dir_ready);
    assert_eq!(result.java_required, 21);
    assert_eq!(result.asset_index, "29");
    assert!(result.client_jar.exists(), "client jar missing");
    assert!(result.natives_dir.is_dir(), "natives dir missing");

    let version = installer.mojang().version("1.21.11", false).await?;
    let index = installer
        .mojang()
        .asset_index(&version.asset_index, false)
        .await?;

    // Spot-check 1: client jar sha1.
    let client = version.downloads.client.as_ref().unwrap();
    assert_eq!(
        sha1_file(&result.client_jar),
        client.sha1.to_lowercase(),
        "client jar sha1 mismatch"
    );

    // Spot-check 2: an asset object (the object hash *is* its sha1).
    let (_name, object) = index
        .objects
        .iter()
        .find(|(n, _)| n.contains("/textures/"))
        .unwrap();
    let asset_path = dir
        .join("assets/objects")
        .join(&object.hash[..2])
        .join(&object.hash);
    assert_eq!(
        sha1_file(&asset_path),
        object.hash,
        "asset object sha1 mismatch: {}",
        asset_path.display()
    );

    // Spot-check 3: a library artifact sha1 (first rule-less library with a
    // declared artifact).
    let lib = version
        .libraries
        .iter()
        .find(|l| {
            l.rules.is_none()
                && l.downloads
                    .as_ref()
                    .and_then(|d| d.artifact.as_ref())
                    .is_some()
        })
        .unwrap();
    let lib_path = installer.mojang().library_artifact_path(lib)?;
    let artifact = lib.downloads.as_ref().unwrap().artifact.as_ref().unwrap();
    assert_eq!(
        sha1_file(&lib_path),
        artifact.sha1.to_lowercase(),
        "library sha1 mismatch: {}",
        lib_path.display()
    );

    // Natives: exactly one populated dir per `:natives-*` library entry
    // whose rules apply to the host OS, all of them non-empty.
    let host_ctx = mc_manager::core::client_install::RuleContext::current();
    let expected_native_dirs = version
        .libraries
        .iter()
        .filter(|l| {
            mc_manager::core::client_install::evaluate_rules(l.rules.as_ref(), &host_ctx)
                && mc_manager::core::client_install::native_classifier_from_name(&l.name).is_some()
        })
        .count();
    assert!(
        expected_native_dirs >= 5,
        "sanity: expected {expected_native_dirs} native dirs"
    );

    let mut native_dirs = 0usize;
    for entry in std::fs::read_dir(&result.natives_dir)? {
        let path = entry?.path();
        if !path.is_dir() {
            continue;
        }
        let files: Vec<_> = std::fs::read_dir(&path)?.collect();
        assert!(!files.is_empty(), "empty natives dir {}", path.display());
        native_dirs += 1;
    }
    assert_eq!(
        native_dirs, expected_native_dirs,
        "natives dir count mismatch"
    );

    // Idempotency: a second run re-verifies everything, changes nothing.
    let t1 = std::time::Instant::now();
    let result2 = installer.install("1.21.11", &mut options).await?;
    eprintln!("install run 2 (idempotent) took {:?}", t1.elapsed());
    assert!(result2.game_dir_ready);
    assert_eq!(result2.client_jar, result.client_jar);
    assert_eq!(result2.natives_dir, result.natives_dir);

    Ok(())
}
