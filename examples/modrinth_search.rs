//! Searches Modrinth for "sodium", prints the hits, then the project
//! information of the top hit and its newest versions for the most recent
//! supported game version.
//!
//! Usage: `cargo run --example modrinth_search` (requires network).

use mc_manager::mods::modrinth::{ModrinthClient, MrProjectType};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let client = ModrinthClient::new();

    println!("Searching Modrinth for 'sodium' (mods):\n");
    let hits = client
        .search("sodium", MrProjectType::Mod, None, None)
        .await?;
    for (i, hit) in hits.iter().take(10).enumerate() {
        let icon = hit.icon_url.as_deref().unwrap_or("(no icon)");
        println!(
            "{:>2}. {:<24} {:>10} downloads   icon: {}",
            i + 1,
            hit.title,
            hit.downloads,
            icon
        );
        println!("    slug {} — {}", hit.slug, truncate(&hit.description));
    }

    let top = hits
        .first()
        .ok_or_else(|| anyhow::anyhow!("search returned no results"))?;
    let project = client.project(&top.slug).await?;
    println!(
        "\nProject: {} (id {}, {} downloads, {:?} followers, loaders: {:?})",
        project.title, project.id, project.downloads, project.followers, project.loaders
    );
    if let Some(source) = &project.source_url {
        println!("Source: {source}");
    }

    match project.latest_game_version() {
        Some(newest) => {
            println!("\nNewest supported game version: {newest}");
            let versions = client.project_versions(&top.slug, Some(newest)).await?;
            println!("{} version(s) for {newest}:", versions.len());
            for version in versions.iter().take(5) {
                let size = version
                    .file_size()
                    .map_or_else(|| "?".to_string(), |s| format!("{s} B"));
                let sha = version
                    .sha512()
                    .map(|s| format!("  sha512: {}…", &s[..12]))
                    .unwrap_or_default();
                println!(
                    "  {:<32} {:<36} {}{sha}",
                    version.version_number,
                    version.display_name(),
                    size
                );
            }
        }
        None => println!("\nProject lists no game versions."),
    }

    Ok(())
}

fn truncate(text: &str) -> String {
    let line = text.lines().next().unwrap_or("");
    if line.chars().count() <= 80 {
        line.to_string()
    } else {
        let mut out: String = line.chars().take(79).collect();
        out.push('…');
        out
    }
}
