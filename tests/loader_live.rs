//! Live tests: install a mod loader through the app and start the real game and
//! server. They download several hundred MB.
//!
//! ```sh
//! cargo test --test loader_live -- --ignored --nocapture
//! ```
//!
//! The client test needs a display (`xvfb-run` works). `LOADER_LIVE_MODS`
//! names a folder of jars to load, `LOADER_LIVE` the loader (`neoforge`,
//! `forge`, `fabric`), `LOADER_LIVE_MC` the Minecraft version, and
//! `LOADER_LIVE_DIR` keeps the downloads.

use std::path::{Path, PathBuf};
use std::time::Duration;

use mc_manager::core::launcher;
use mc_manager::core::loader::{Loader, Loaders};
use mc_manager::core::server_process::{ServerEvent, ServerManager, ServerState};
use mc_manager::model::installation::{self, Installation, ModEntry, ModSource, ServerConfig};
use tokio::io::{AsyncBufReadExt, BufReader};

const START_TIMEOUT: Duration = Duration::from_secs(15 * 60);

fn data_dir(tag: &str) -> PathBuf {
    let root = std::env::var_os("LOADER_LIVE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::temp_dir().join(format!("mc-manager-loader-live-{}", std::process::id()))
        });
    let dir = root.join(tag);
    let _ = std::fs::remove_dir_all(dir.join("installations"));
    dir
}

fn mc_version() -> String {
    std::env::var("LOADER_LIVE_MC").unwrap_or_else(|_| "1.21.1".into())
}

fn live_loader() -> Loader {
    let id = std::env::var("LOADER_LIVE").unwrap_or_else(|_| "neoforge".into());
    Loader::from_id(&id).expect("LOADER_LIVE is neoforge, forge or fabric")
}

/// An installation with the loader and the jars of `LOADER_LIVE_MODS`.
fn modded_installation(data_dir: &Path, server: ServerConfig) -> Installation {
    let mut inst =
        installation::create_installation(data_dir, "Modded", &mc_version(), server.enabled)
            .unwrap();
    inst.server = server;
    inst.loader = Some(live_loader().into());
    if let Some(mods) = std::env::var_os("LOADER_LIVE_MODS") {
        for jar in std::fs::read_dir(mods).unwrap() {
            let jar = jar.unwrap();
            let file = jar.file_name().into_string().unwrap();
            std::fs::copy(jar.path(), inst.dir(data_dir).join("mods").join(&file)).unwrap();
            inst.mods.push(ModEntry {
                source: ModSource::Local {
                    original_path: jar.path().display().to_string(),
                },
                project_name: file.clone(),
                version_number: "live".to_string(),
                file,
                dependencies: Vec::new(),
                added_at: 0,
            });
        }
    }
    installation::save_installation(data_dir, &mut inst).unwrap();
    inst
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads a mod loader and boots a real server"]
async fn server_boots_with_the_loader() {
    let dir = data_dir("server");
    let properties = [
        ("server-port", "25598"),
        ("server-ip", "127.0.0.1"),
        ("level-type", "minecraft\\:flat"),
    ];
    let inst = modded_installation(
        &dir,
        ServerConfig {
            enabled: true,
            properties: properties
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .into(),
        },
    );
    let mut manager = ServerManager::new(&dir);
    let mut events = manager.start(&inst).await.expect("server starts");
    let mut stopped_by_test = false;
    tokio::time::timeout(START_TIMEOUT, async {
        loop {
            match events.recv().await {
                Ok(ServerEvent::StateChange(ServerState::Running)) => {
                    stopped_by_test = true;
                    manager.stop().unwrap();
                }
                Ok(ServerEvent::Line(line)) => println!("[server] {}", line.text),
                Ok(ServerEvent::Exited { code }) => break assert_eq!(code, Some(0)),
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(err) => panic!("server events ended early: {err}"),
            }
        }
    })
    .await
    .expect("server boots and stops in time");
    assert!(stopped_by_test, "the server exited before it was ready");
    for entry in &inst.mods {
        let copy = inst.dir(&dir).join("server/mods").join(&entry.file);
        assert!(copy.is_file(), "{} reached the server", entry.file);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads the game and a mod loader and needs a display"]
async fn client_reaches_the_title_screen_with_the_loader() {
    let dir = data_dir("client");
    let inst = modded_installation(&dir, ServerConfig::default());
    let plan = launcher::build_launch_command(&dir, &inst)
        .await
        .expect("launch plan");
    assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);

    let log = launcher::client_log_path(&dir, &inst.name);
    let mut child = launcher::spawn_client(&plan, &log).expect("the game starts");
    let mut errors = BufReader::new(child.stderr.take().unwrap()).lines();
    tokio::spawn(async move {
        while let Ok(Some(line)) = errors.next_line().await {
            println!("[client:err] {line}");
        }
    });
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let ready = tokio::time::timeout(START_TIMEOUT, async {
        while let Ok(Some(line)) = lines.next_line().await {
            println!("[client] {line}");
            // Logged when the first resource load, mods included, is done.
            if line.contains("Sound engine started") {
                return true;
            }
        }
        false
    })
    .await
    .expect("the game loads in time");
    let _ = child.kill().await;
    assert!(ready, "the game exited while loading");
}

#[tokio::test]
#[ignore = "asks the real loader's server for the newest build"]
async fn a_loader_can_be_added_to_an_existing_installation() {
    let dir = data_dir("add");
    let inst = installation::create_installation(&dir, "Plain", &mc_version(), false).unwrap();
    let world = inst.dir(&dir).join("saves/Home");
    std::fs::create_dir_all(&world).unwrap();
    std::fs::write(world.join("level.dat"), "home").unwrap();
    let added = Loaders::new(&dir)
        .add_to("Plain", live_loader())
        .await
        .unwrap();
    println!("{}", added.summary());
    let version = added.installation.loader.unwrap().version.unwrap();
    assert!(
        version.starts_with(|c: char| c.is_ascii_digit()),
        "{version}"
    );
    let saved = added.restore_point.dir.join("saves/Home/level.dat");
    assert!(saved.is_file());
}
