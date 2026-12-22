//! Live end-to-end test for dedicated server file provisioning (network +
//! real data dir).
//!
//! These are `#[ignore]`d because they download the real Minecraft server
//! jar (~54 MB) into the shared store and run it. Run them with:
//!
//! ```sh
//! cargo test --test server_files_live -- --ignored
//! ```
//!
//! - [`live_provision_server_for_installation`] provisions a 1.21.11
//!   installation with the server enabled: downloads + sha1-verifies the
//!   jar into the shared store, copies it into the installation, writes the
//!   default `server.properties`, and proves the jar is a runnable
//!   (auto-installer) server by executing `--help` on a scratch copy.

use std::path::{Path, PathBuf};
use std::time::Duration;

use mc_manager::core::java::JavaManager;
use mc_manager::core::mojang::MojangClient;
use mc_manager::core::server_files::{self, ServerStatus};
use mc_manager::model::installation;

const VERSION: &str = "1.21.11";
/// One dedicated installation — the tests in this file run in parallel and
/// would otherwise delete each other's installation.
const INSTALL: &str = "Live Server Files";

fn data_dir() -> PathBuf {
    std::env::var("MCM_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            dirs::data_local_dir()
                .expect("could not determine the local data directory")
                .join("MCManager")
        })
}

#[ignore]
#[tokio::test]
async fn live_provision_server_for_installation() {
    let data_dir = data_dir();
    let _ = installation::delete_installation(&data_dir, INSTALL);
    installation::create_installation(&data_dir, INSTALL, VERSION, true).unwrap();
    let inst = installation::load_installation(&data_dir, INSTALL).unwrap();

    // Nothing provisioned yet.
    assert_eq!(
        server_files::server_status(&data_dir, &inst),
        ServerStatus::NotProvisioned
    );

    // Provision: downloads the shared jar (skipped when a previous run
    // already stored it), copies it, writes the default properties.
    let status = server_files::provision_server(&data_dir, &inst)
        .await
        .unwrap_or_else(|err| panic!("provisioning {VERSION} must succeed: {err}"));
    let ServerStatus::Ready { jar_path: local } = status else {
        panic!("provisioning returned {status:?}, expected Ready");
    };
    let expected = data_dir
        .join("installations")
        .join(INSTALL)
        .join(installation::SERVER_SUBDIR)
        .join(server_files::SERVER_JAR);
    assert_eq!(local, expected);

    // Shared store: present and a sensible size (the installer is ~50 MB).
    let shared = server_files::shared_server_jar(&data_dir, VERSION);
    let shared_meta = std::fs::metadata(&shared).expect("shared jar in store");
    assert!(
        shared_meta.len() > 10_000_000,
        "shared jar too small: {} bytes",
        shared_meta.len()
    );

    // The local copy is a byte-identical plain file (copy, not symlink).
    let local_meta = std::fs::metadata(&local).expect("local jar");
    assert!(
        !local_meta.file_type().is_symlink(),
        "must be a copy, not a symlink"
    );
    assert_eq!(
        sha1_hex(&std::fs::read(&local).unwrap()),
        sha1_hex(&std::fs::read(&shared).unwrap()),
        "local copy differs from the shared store"
    );

    // The default server.properties with all four managed options.
    let props = std::fs::read_to_string(local.parent().unwrap().join("server.properties"))
        .expect("default server.properties written");
    for expected in [
        "server-port=25565",
        "level-name=world",
        "max-players=10",
        "motd=Minecraft Manager Server",
    ] {
        assert!(
            props.contains(expected),
            "missing {expected:?} in:\n{props}"
        );
    }

    // Second provision: idempotent — same status, file untouched.
    let before = std::fs::metadata(&local).unwrap().modified().unwrap();
    let again = server_files::provision_server(&data_dir, &inst)
        .await
        .unwrap();
    assert_eq!(
        again,
        ServerStatus::Ready {
            jar_path: local.clone()
        }
    );
    assert_eq!(
        std::fs::metadata(&local).unwrap().modified().unwrap(),
        before,
        "second provision must not rewrite the jar"
    );

    // The jar is a runnable server: `--help` on a scratch copy of the
    // shared store (the real server.jar self-extracts on first run; keep
    // the shared store pristine as the installer).
    let version_json = MojangClient::new(&data_dir)
        .version(VERSION, false)
        .await
        .unwrap();
    let java = JavaManager::new(&data_dir)
        .find_java(mc_manager::core::java::required_major_for(
            &version_json.java_version,
        ))
        .await
        .expect("a Java runtime for the version must be available");
    let scratch = std::env::temp_dir().join(format!(
        "mc-manager-server-live-{}-{}",
        std::process::id(),
        VERSION
    ));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(&scratch).unwrap();
    for entry in std::fs::read_dir(server_files::shared_server_dir(&data_dir, VERSION)).unwrap() {
        let entry = entry.unwrap();
        let from = entry.path();
        let to = scratch.join(entry.file_name());
        if from.is_dir() {
            copy_dir_recursive(&from, &to).unwrap();
        } else {
            std::fs::copy(&from, &to).unwrap();
        }
    }

    let output = tokio::time::timeout(
        Duration::from_secs(180),
        tokio::process::Command::new(java)
            .arg("-jar")
            .arg(scratch.join(server_files::SERVER_JAR))
            .arg("--help")
            .current_dir(&scratch)
            .output(),
    )
    .await
    .expect("--help timed out")
    .expect("java must run the server jar");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "server --help failed:\n{combined}");
    assert!(
        combined.contains("net.minecraft.server.Main"),
        "usage output missing the server main class:\n{combined}"
    );

    let _ = std::fs::remove_dir_all(&scratch);
    let _ = installation::delete_installation(&data_dir, INSTALL);
}

fn copy_dir_recursive(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

fn sha1_hex(data: &[u8]) -> String {
    mc_manager::core::mojang::sha1_hex(data)
}
