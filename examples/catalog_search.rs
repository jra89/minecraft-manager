//! Run a real catalog search the way the mod browser does (Modrinth, plus
//! CurseForge when `CURSEFORGE_API_KEY` is set) and print the outcome:
//!
//! ```sh
//! cargo run --example catalog_search -- colonies 26.3
//! cargo run --example catalog_search -- jei 1.21.1 neoforge
//! ```

use mc_manager::model::settings::Settings;
use mc_manager::mods::catalog::{Catalog, CatalogKind};

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let query = args.next().unwrap_or_else(|| "colonies".to_string());
    let game_version = args.next();
    let loader = args.next();
    let settings = Settings {
        curseforge_api_key: std::env::var("CURSEFORGE_API_KEY").ok(),
        ..Settings::default()
    };
    let catalog = Catalog::from_settings(&settings).with_loader(loader.as_deref());
    println!("sources: {:?}", catalog.source_names());
    let out = catalog
        .search(&query, game_version.as_deref(), CatalogKind::Mod)
        .await;
    println!("compatible hits: {}", out.hits.len());
    for hit in out.hits.iter().take(10) {
        println!(
            "  {} [{}] {} downloads",
            hit.title, hit.source, hit.downloads
        );
    }
    println!(
        "name matches for other versions: {}",
        out.other_versions.len()
    );
    for hit in &out.other_versions {
        println!("  {} [{}] — {}", hit.title, hit.source, hit.support_line());
    }
    if let Some(notice) = &out.notice {
        println!("notice: {notice}");
    }
    for failure in &out.failures {
        println!("FAILED: {} ({})", failure.summary(), failure.message);
    }
}
