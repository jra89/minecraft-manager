//! Install the client game files for a Minecraft version into the shared
//! MCManager data store (client jar, libraries, natives, assets).
//!
//! Usage:
//!
//! ```sh
//! cargo run --example client_install            # latest release
//! cargo run --example client_install 1.21.11    # specific version
//! ```

use mc_manager::core::client_install::{ClientInstaller, InstallOptions, InstallProgress};
use mc_manager::core::mojang::MojangClient;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let data_dir = dirs::data_local_dir()
        .ok_or_else(|| anyhow::anyhow!("could not determine the local data directory"))?
        .join("MCManager");
    std::fs::create_dir_all(&data_dir)?;

    let mojang = MojangClient::new(&data_dir);
    let installer = ClientInstaller::new(mojang);

    let version_id = match std::env::args().nth(1) {
        Some(version) => version,
        None => installer.mojang().latest_release().await?,
    };
    println!(
        "installing client files for {version_id} into {}",
        data_dir.display()
    );

    let mut options = InstallOptions {
        progress: Some(Box::new(|p: InstallProgress| match p.current_name {
            Some(name) => println!("[{}/{}] {name}", p.files_done, p.files_total),
            None => println!("[{}/{}] done", p.files_done, p.files_total),
        })),
        ..Default::default()
    };

    let t0 = std::time::Instant::now();
    let result = installer.install(&version_id, &mut options).await?;
    println!("finished in {:?}", t0.elapsed());
    println!("java required : {}", result.java_required);
    println!("client jar    : {}", result.client_jar.display());
    println!("natives dir   : {}", result.natives_dir.display());
    println!("asset index   : {}", result.asset_index);
    println!("game dir ready: {}", result.game_dir_ready);
    Ok(())
}
