//! Live end-to-end tests for the client launcher (network + real data dir).
//!
//! These are `#[ignore]`d because they touch the network (Java auto-download,
//! client file verification) and the real MCManager data dir. Run them with:
//!
//! ```sh
//! cargo test --test launcher_live -- --ignored
//! ```
//!
//! - [`live_build_launch_command_for_preinstalled_version`] verifies the
//!   full [`LaunchPlan`](mc_manager::core::launcher::LaunchPlan) for 1.21.11
//!   (command line, asset index, main class, memory, Java, classpath files).
//! - [`live_spawn_client_and_collect_output`] actually starts the Minecraft
//!   client process, verifies output lines are pumped to the log file and
//!   the event stream, and kills the process if it stays running (e.g. on a
//!   machine with a display). On a headless machine the client exits by
//!   itself after failing to create a window.

use std::path::{Path, PathBuf};
use std::time::Duration;

use mc_manager::core::launcher::{self, ClientEvent};
use mc_manager::model::installation;

const VERSION: &str = "1.21.11";
/// One dedicated installation per test — the tests run in parallel and
/// would otherwise delete each other's installation.
const PLAN_INSTALL: &str = "Live Play Plan";
const RUN_INSTALL: &str = "Live Play Run";

fn data_dir() -> PathBuf {
    std::env::var("MCM_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            dirs::data_local_dir()
                .expect("could not determine the local data directory")
                .join("MCManager")
        })
}

/// Create a dedicated installation (cleaning up any leftover from a
/// previous run) and build its launch plan.
async fn setup_plan(
    dir: &Path,
    name: &str,
) -> (mc_manager::model::Installation, launcher::LaunchPlan) {
    let _ = installation::delete_installation(dir, name);
    installation::create_installation(dir, name, VERSION, false).unwrap();
    let inst = installation::load_installation(dir, name).unwrap();
    let plan = launcher::build_launch_command(dir, &inst)
        .await
        .unwrap_or_else(|err| panic!("launch plan for {VERSION} must build: {err}"));
    (inst, plan)
}

fn cleanup(dir: &Path, name: &str) {
    let _ = installation::delete_installation(dir, name);
}

#[ignore]
#[tokio::test]
async fn live_build_launch_command_for_preinstalled_version() {
    let dir = data_dir();
    if !dir.join("libraries").exists() {
        eprintln!(
            "SKIPPED: no data dir with client files at {}",
            dir.display()
        );
        return;
    }
    let (inst, plan) = setup_plan(&dir, PLAN_INSTALL).await;

    // No missing files: everything on the classpath is present.
    assert!(
        plan.warnings.is_empty(),
        "warnings: {:?}\ncommand: {}",
        plan.warnings,
        plan.args.join(" ")
    );
    // The version JSON of 1.21.11 requires Java 21 and was resolved.
    assert_eq!(plan.java_required, 21);
    assert!(
        plan.java_path.exists(),
        "java binary exists: {}",
        plan.java_path.display()
    );
    // The installation directory is the working/game directory.
    let game_dir = inst.dir(&dir);
    assert_eq!(plan.cwd, game_dir);
    assert!(game_dir.exists());

    let joined = plan.args.join(" ");
    eprintln!(
        "launch command:\n  java: {}\n  {}",
        plan.java_path.display(),
        joined
    );

    // The exact command line carries everything the task requires.
    assert!(
        plan.args.contains(&game_dir.display().to_string()),
        "game dir in command"
    );
    assert!(
        plan.args.windows(2).any(|w| w == ["--assetIndex", "29"]),
        "asset index 29 in command"
    );
    assert!(
        plan.args
            .contains(&"net.minecraft.client.main.Main".to_string()),
        "main class"
    );
    assert!(
        plan.args.contains(&"-Xmx2G".to_string()),
        "default 2G memory"
    );
    assert!(
        plan.args
            .windows(2)
            .any(|w| w == ["--username", "Live_Play_Plan"]),
        "offline player name from the installation name"
    );
    for arg in &plan.args {
        assert!(!arg.contains('{'), "unsubstituted variable in: {arg}");
    }

    cleanup(&dir, PLAN_INSTALL);
}

#[ignore]
#[tokio::test]
async fn live_spawn_client_and_collect_output() {
    let dir = data_dir();
    if !dir.join("libraries").exists() {
        eprintln!(
            "SKIPPED: no data dir with client files at {}",
            dir.display()
        );
        return;
    }
    let (inst, plan) = setup_plan(&dir, RUN_INSTALL).await;
    launcher::ensure_options_txt(inst.dir(&dir).as_path()).unwrap();

    let log = launcher::client_log_path(&dir, RUN_INSTALL);
    let child = launcher::spawn_client(&plan, &log)
        .unwrap_or_else(|err| panic!("spawning the client must work: {err}"));
    let pid = child.id().expect("the process has a pid");
    eprintln!(
        "spawned Minecraft pid {pid} (java: {})",
        plan.java_path.display()
    );

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let log_for_pump = log.clone();
    let pump = tokio::spawn(async move { launcher::pump_client(child, &log_for_pump, tx).await });

    // Collect output until at least a few lines arrived or the process
    // exits on its own (headless: it dies after failing to create a window).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    let mut lines: Vec<String> = Vec::new();
    let mut started = false;
    let mut exited: Option<Option<i32>> = None;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let event = match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(event) => event,
            Err(_) => break,
        };
        match event {
            Some(ClientEvent::Started { .. }) => started = true,
            Some(ClientEvent::Line { text, .. }) => {
                eprintln!("MC: {text}");
                lines.push(text);
                if lines.len() >= 5 {
                    break;
                }
            }
            Some(ClientEvent::Exited { code }) => {
                exited = Some(code);
                break;
            }
            Some(_) => {}
            None => break,
        }
    }

    assert!(started, "the Started event must arrive");
    assert!(!lines.is_empty(), "the client produced no output lines");

    // If the game is still running (a display is available), stop it —
    // this test must never leave a game window open. Then wait for the
    // pump task to finish so the log is complete.
    let final_code = if exited.is_none() {
        eprintln!("client still running after collecting output — killing pid {pid}");
        kill_pid(pid);
        None
    } else {
        exited
    };
    let _ = tokio::time::timeout(Duration::from_secs(20), pump).await;

    // The log file captured the session header and every pumped line.
    let text = tokio::fs::read_to_string(&log)
        .await
        .unwrap_or_else(|err| panic!("log file readable: {err}"));
    assert!(
        text.contains("=== mc-manager launch"),
        "log has the session header"
    );
    for line in &lines {
        assert!(text.contains(line.as_str()), "log contains: {line}");
    }

    eprintln!(
        "OK: {} output lines, self-exit code: {final_code:?}, log: {} bytes",
        lines.len(),
        text.len()
    );

    cleanup(&dir, RUN_INSTALL);
}

fn kill_pid(pid: u32) {
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("kill")
            .arg(pid.to_string())
            .status();
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .status();
    }
}
