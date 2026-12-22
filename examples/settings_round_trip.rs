//! Settings model round-trip smoke test.
//!
//! Usage: `cargo run --example settings_round_trip [data_dir]`
//!
//! Two phases:
//! 1. "Restart load" — loads `settings.json` from the given data directory
//!    (default: the app's real data directory) and prints the parsed values.
//!    This is exactly what the app does at startup, so it verifies that
//!    legacy files keep loading and that values saved by a previous run are
//!    retained.
//! 2. "Edit + restart" — simulates a run that edited a few fields (atomic
//!    save), then a fresh process load from the same directory, and asserts
//!    the values survive.

use std::path::PathBuf;

use mc_manager::model::Settings;

fn main() -> anyhow::Result<()> {
    let data_dir: PathBuf = if let Some(arg) = std::env::args().nth(1) {
        PathBuf::from(arg)
    } else {
        dirs::data_local_dir()
            .map(|p| p.join("MCManager"))
            .expect("could not determine data directory")
    };

    // ---- Phase 1: startup load ------------------------------------------
    let settings = Settings::load(&data_dir);
    println!(
        "Loaded settings from {}:",
        Settings::path(&data_dir).display()
    );
    println!("{}", serde_json::to_string_pretty(&settings)?);

    // ---- Phase 2: edit + restart simulation in a scratch dir ------------
    let scratch = std::env::temp_dir().join(format!(
        "mc-manager-settings-roundtrip-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&scratch)?;

    // Run 1: user edits a few fields; the settings tab saves atomically.
    let edited = Settings {
        llm: mc_manager::model::LlmSettings {
            base_url: "http://127.0.0.1:9999/v1".to_string(),
            api_key: Some("sk-test".to_string()),
            model: "roundtrip-test".to_string(),
            ..Default::default()
        },
        curseforge_api_key: Some("cf-test".to_string()),
        auto_java_download: false,
        backups: mc_manager::model::BackupSettings { enabled: false },
        ..Settings::default()
    };
    edited.save(&scratch)?;
    println!("\nRun 1: saved edited settings to {}", scratch.display());

    // The Java manager reads `auto_java_download` straight from the same
    // file — the new format must stay readable for it.
    let java_view = mc_manager::core::java::JavaSettings::load(&scratch);
    assert!(
        !java_view.auto_java_download,
        "core::java could not read auto_java_download from the new format"
    );
    println!(
        "core::java helper sees auto_java_download = {} — compatible",
        java_view.auto_java_download
    );

    // Run 2 (fresh process state): the app loads settings at startup.
    let reloaded = Settings::load(&scratch);
    let _ = std::fs::remove_dir_all(&scratch);
    assert_eq!(
        reloaded, edited,
        "edited settings did not survive a restart"
    );
    println!("Run 2: reload matches the edited values — persistence OK");

    Ok(())
}
