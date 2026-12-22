//! Live end-to-end test for the dedicated server process manager (network +
//! real data dir + the real 1.21.11 server jar from the shared store).
//!
//! Run it with:
//!
//! ```sh
//! cargo test --test server_process_live -- --ignored
//! ```
//!
//! [`live_start_boot_console_and_stop`] starts a fresh 1.21.11 installation
//! with the server enabled through the real [`ServerManager`] (auto
//! provisioning, eula, properties merge, `java -Xmx2G -jar server.jar
//! nogui`), waits for the real Mojang boot log to reach the `Done (...)!`
//! line (the `Running` state), then sends `stop` and expects a clean
//! shutdown (exit code 0). On the very first run the auto-installer jar
//! self-extracts, so the boot phase is patient.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use mc_manager::core::server_process::{self, ServerEvent, ServerLine, ServerState};
use mc_manager::model::installation;

const VERSION: &str = "1.21.11";
/// One dedicated installation.
const INSTALL: &str = "Live Server Process";
/// A port that is very unlikely to be in use on the test machine.
const PORT: &str = "27123";

fn data_dir() -> PathBuf {
    std::env::var("MCM_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            dirs::data_local_dir()
                .expect("could not determine the local data directory")
                .join("MCManager")
        })
}

/// Drain the receiver until `predicate` passes (or the timeout).
async fn collect_until(
    rx: &mut tokio::sync::broadcast::Receiver<ServerEvent>,
    timeout: Duration,
    predicate: impl Fn(&[ServerEvent]) -> bool,
) -> Vec<ServerEvent> {
    use tokio::sync::broadcast::error::TryRecvError;
    let deadline = Instant::now() + timeout;
    let mut events = Vec::new();
    loop {
        match rx.try_recv() {
            Ok(event) => {
                events.push(event);
                if predicate(&events) {
                    return events;
                }
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Lagged(n)) => {
                eprintln!("live test: missed {n} console events");
            }
            Err(TryRecvError::Closed) => break,
        }
        if Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    events
}

fn lines_of(events: &[ServerEvent]) -> Vec<ServerLine> {
    events
        .iter()
        .filter_map(|e| match e {
            ServerEvent::Line(line) => Some(line.clone()),
            _ => None,
        })
        .collect()
}

fn states_of(events: &[ServerEvent]) -> Vec<ServerState> {
    events
        .iter()
        .filter_map(|e| match e {
            ServerEvent::StateChange(state) => Some(*state),
            _ => None,
        })
        .collect()
}

#[ignore]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_start_boot_console_and_stop() {
    let data_dir = data_dir();
    let _ = installation::delete_installation(&data_dir, INSTALL);
    let mut inst = installation::create_installation(&data_dir, INSTALL, VERSION, true).unwrap();
    inst.server
        .properties
        .insert("server-port".into(), PORT.into());
    installation::save_installation(&data_dir, &mut inst).unwrap();
    let inst = installation::load_installation(&data_dir, INSTALL).unwrap();

    let mut manager = server_process::ServerManager::new(data_dir.clone());
    let mut rx = manager
        .start(&inst)
        .await
        .unwrap_or_else(|err| panic!("start must succeed: {err}"));

    // Boot: real Mojang log lines until the `Done (...)!` marker. On the
    // very first run the auto-installer self-extracts, so be patient.
    let boot_started = Instant::now();
    let boot = collect_until(&mut rx, Duration::from_secs(300), |events| {
        events
            .iter()
            .any(|e| matches!(e, ServerEvent::StateChange(ServerState::Running)))
    })
    .await;
    eprintln!(
        "live: boot took {:.1}s",
        boot_started.elapsed().as_secs_f32()
    );

    assert_eq!(
        manager.status(),
        ServerState::Running,
        "never reached Running; last states: {boot:?}"
    );
    let lines = lines_of(&boot);
    // Real boot log, tagged with real Mojang levels and timestamps.
    assert!(
        lines
            .iter()
            .any(|l| l.level == server_process::LogLevel::Info
                && l.text.contains("Starting Minecraft server")),
        "no INFO 'Starting Minecraft server' line; lines: {lines:?}"
    );
    assert!(
        lines.iter().any(|l| l.text.contains("Done (")),
        "no 'Done' line; lines: {lines:?}"
    );
    assert!(
        lines.iter().all(|l| l.at > 0),
        "missing timestamps: {lines:?}"
    );

    // The manager did its on-disk work: eula + the merged port.
    let server_dir = data_dir.join("installations").join(INSTALL).join("server");
    assert_eq!(
        std::fs::read_to_string(server_dir.join("eula.txt")).unwrap(),
        "eula=true\n"
    );
    let props = std::fs::read_to_string(server_dir.join("server.properties")).unwrap();
    assert!(props.contains(&format!("server-port={PORT}")), "{props}");

    // A clean stop: the vanilla server processes `stop` and exits 0.
    let stop_started = Instant::now();
    manager.stop().expect("stop must be accepted");
    let shutdown = collect_until(&mut rx, Duration::from_secs(60), |events| {
        events
            .iter()
            .any(|e| matches!(e, ServerEvent::Exited { .. }))
    })
    .await;
    eprintln!(
        "live: shutdown took {:.1}s",
        stop_started.elapsed().as_secs_f32()
    );

    let states = states_of(&shutdown);
    assert!(
        states.contains(&ServerState::Stopping),
        "no Stopping: {states:?}"
    );
    let lines = lines_of(&shutdown);
    assert!(
        lines.iter().any(|l| l.text.contains("Stopping server")),
        "no 'Stopping server' line; lines: {lines:?}"
    );
    let code = shutdown.iter().find_map(|e| match e {
        ServerEvent::Exited { code } => *code,
        _ => None,
    });
    assert_eq!(code, Some(0), "a clean 'stop' must exit 0");
    assert_eq!(manager.status(), ServerState::Stopped);

    // The log file captured the console session.
    let log = server_process::server_log_path(&data_dir, INSTALL);
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.contains("=== mc-manager server session"));
    assert!(text.contains("Starting Minecraft server"));
    assert!(text.contains("Done ("));
    assert!(text.contains("Stopping server"));

    // Clean up the test installation (the shared jar store is kept).
    installation::delete_installation(&data_dir, INSTALL).unwrap();
}
