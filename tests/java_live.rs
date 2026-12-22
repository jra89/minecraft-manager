//! Live (network) tests for the Java runtime manager.
//!
//! Run with: `cargo test --test java_live -- --ignored --nocapture`
//!
//! Downloads real Temurin runtimes from Adoptium into a temporary data
//! directory (~45 MB per JRE) and checks they run.

use std::path::{Path, PathBuf};

use mc_manager::core::java::{parse_java_version, JavaManager};

fn temp_data_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "mc-manager-java-live-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn major_of(java: &Path) -> anyhow::Result<u32> {
    let output = std::process::Command::new(java).arg("-version").output()?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    Ok(parse_java_version(&text)?)
}

#[tokio::test]
#[ignore = "requires network; downloads Temurin JREs (~90 MB)"]
async fn downloads_and_shares_managed_runtimes() -> anyhow::Result<()> {
    let data_dir = temp_data_dir("shared");
    let manager = JavaManager::new(&data_dir);
    assert!(manager.settings().auto_java_download, "default is on");

    // Minecraft 1.16 (Java 8) and 1.17 (Java 16 -> shared 17) / 1.18 (17).
    let seen = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let sink = seen.clone();
    let progress = move |p: mc_manager::core::java::JavaDownloadProgress| {
        sink.store(p.downloaded, std::sync::atomic::Ordering::Relaxed);
    };
    let j8 = manager.find_java_with_progress(8, Some(&progress)).await?;
    assert!(seen.load(std::sync::atomic::Ordering::Relaxed) > 10_000_000);
    let (j16, j17) = tokio::join!(manager.find_java(16), manager.find_java(17));
    let (j16, j17) = (j16?, j17?);
    assert_eq!(j16, j17, "1.17 and 1.18 share one Java 17");
    assert!(j8.starts_with(data_dir.join("java").join("8")), "{j8:?}");
    assert!(j17.starts_with(data_dir.join("java").join("17")), "{j17:?}");
    assert_eq!(major_of(&j8)?, 8);
    assert_eq!(major_of(&j17)?, 17);

    let runtimes = manager.list_runtimes();
    for r in &runtimes {
        eprintln!(
            "{} at {} ({} MB)",
            r.label(),
            r.java.display(),
            r.size_bytes() / 1_000_000
        );
    }
    let majors: Vec<u32> = runtimes.iter().map(|r| r.major).collect();
    assert_eq!(majors, vec![8, 17]);
    assert!(runtimes
        .iter()
        .all(|r| r.image_type.as_deref() == Some("jre")));
    // Only runtimes are left in java/ (no archives / staging dirs).
    let names: Vec<String> = std::fs::read_dir(data_dir.join("java"))?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");

    manager.remove_runtime(8)?;
    assert!(!manager.has_java(8));
    let _ = std::fs::remove_dir_all(&data_dir);
    Ok(())
}
