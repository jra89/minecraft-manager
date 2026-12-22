//! Prints the 5 newest release versions from Mojang's version manifest.
//!
//! Usage: `cargo run --example version_list` (requires network on first run;
//! afterwards the manifest is served from the local cache).

use std::path::PathBuf;

use mc_manager::core::mojang::{MojangClient, VersionList, VERSION_MANIFEST_URL};

fn main() -> anyhow::Result<()> {
    // Use the normal MCManager data dir; override with MCM_DATA_DIR if needed.
    let data_dir = std::env::var_os("MCM_DATA_DIR")
        .map(PathBuf::from)
        .or_else(|| dirs::data_dir().map(|dir| dir.join("MCManager")))
        .unwrap_or_else(std::env::temp_dir);

    let client = MojangClient::new(data_dir);
    let runtime = tokio::runtime::Runtime::new()?;
    let manifest = runtime.block_on(client.version_manifest(false))?;

    println!(
        "Latest: release={}  snapshot={}  ({} versions total, manifest: {VERSION_MANIFEST_URL})",
        manifest.latest.release,
        manifest.latest.snapshot,
        manifest.versions.len()
    );

    // The manifest is ordered newest-first.
    let newest: Vec<&VersionList> = manifest
        .versions
        .iter()
        .filter(|v| v.kind == "release")
        .take(5)
        .collect();

    println!("\n5 newest release versions:");
    for v in newest {
        println!("  {:<24} released {}  {}", v.id, v.release_time, v.url);
    }
    Ok(())
}
