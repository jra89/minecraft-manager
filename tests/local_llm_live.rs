//! Live test of the built-in assistant: downloads the runtime and the model
//! (about 5 GB), starts the server, asks for a tool call with the app's own
//! tool list, and stops it.
//!
//! It needs the network and a few minutes, so it is `#[ignore]`d. Run with:
//!
//! ```sh
//! cargo test --test local_llm_live -- --ignored --nocapture
//! ```
//!
//! Set `MC_LLM_LIVE_DATA` to a folder to keep the download between runs.
//! The second test also downloads MineColonies (about 80 MB).

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use mc_manager::core::server_process::ServerManager;
use mc_manager::llm::local::{self, LocalLlm};
use mc_manager::llm::tools::all_tools;
use mc_manager::llm::tools::ActionState;
use mc_manager::llm::{run_chat_turn, ChatBackend, ChatEvent, LlmClient, Message};
use mc_manager::model::installation;
use mc_manager::model::settings::{LlmProvider, Settings};

/// Where the model and runtime go.
fn llm_data_dir() -> std::path::PathBuf {
    std::env::var_os("MC_LLM_LIVE_DATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::env::temp_dir().join(format!("mc-manager-local-llm-live-{}", std::process::id()))
        })
}

#[tokio::test]
#[ignore = "requires network and downloads about 5 GB"]
async fn the_built_in_assistant_installs_answers_with_a_tool_and_stops() {
    let data_dir = llm_data_dir();
    let http = reqwest::Client::builder()
        .read_timeout(Duration::from_secs(60))
        .build()
        .unwrap();
    let last_report = std::sync::Mutex::new(Instant::now());
    let progress = |p: local::InstallProgress| {
        let mut last = last_report.lock().unwrap();
        if last.elapsed() > Duration::from_secs(5) {
            *last = Instant::now();
            println!("downloaded {} of {} bytes", p.done, p.total);
        }
    };
    local::install(&data_dir, &http, &progress, &AtomicBool::new(false))
        .await
        .unwrap();
    assert!(local::is_installed(&data_dir));
    assert_eq!(local::download_size(&data_dir), 0);

    let llm = LocalLlm::new(data_dir.clone());
    let started = Instant::now();
    let connection = llm.ensure_running().await.unwrap();
    println!(
        "ready after {:?} at {}",
        started.elapsed(),
        connection.base_url
    );

    // Without the key the server refuses.
    let anonymous = LlmClient::new(&connection.base_url, None, local::MODEL_NAME);
    assert!(anonymous
        .chat(vec![Message::user("hi")], None)
        .await
        .is_err());

    let client = LlmClient::new(
        &connection.base_url,
        Some(connection.api_key.clone()),
        local::MODEL_NAME,
    );
    let mut messages = vec![
        Message::system(
            "You are the built-in assistant of a Minecraft mod manager. Use the tools to act.",
        ),
        Message::user("Add the Sodium mod to my installation called Hub."),
    ];
    let result = client
        .chat(messages.clone(), Some(all_tools()))
        .await
        .unwrap();
    println!("usage: {:?}", result.usage);
    let calls = result.message.tool_calls.clone().expect("a tool call");
    assert_eq!(calls[0].function.name, "add_mod");
    let args = calls[0].function.arguments_json().unwrap();
    assert_eq!(args["installation"], "Hub");
    assert!(args["query"]
        .as_str()
        .unwrap()
        .to_lowercase()
        .contains("sodium"));

    // The call and its result go back to the server, which checks them
    // (it once refused tool calls without a type with HTTP 500).
    messages.push(result.message.clone());
    messages.push(Message::tool_result(
        &calls[0].id,
        "Error: 'Hub' needs a mod loader first. Ask the user.",
    ));
    let answer = client.chat(messages, Some(all_tools())).await.unwrap();
    println!("second answer: {}", answer.message.content);

    assert!(llm.stop());
    assert!(!llm.is_running());
    assert!(!anonymous.is_reachable(Duration::from_secs(2)).await);
}

/// A whole chat turn: a request that once failed (the newest Minecraft has
/// no MineColonies, and the server refused the tool call in the history).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires network, the downloaded model and MineColonies"]
async fn the_built_in_assistant_creates_a_minecolonies_installation() {
    let llm_dir = llm_data_dir();
    assert!(
        local::is_installed(&llm_dir),
        "run the first test to download the model"
    );
    let data_dir = std::env::temp_dir().join(format!(
        "mc-manager-local-llm-chat-live-{}",
        std::process::id()
    ));
    let mut settings = Settings::default();
    settings.llm.provider = LlmProvider::BuiltIn;
    let server = Arc::new(tokio::sync::Mutex::new(ServerManager::new(&data_dir)));
    let state = ActionState::new(
        data_dir.clone(),
        settings.clone(),
        tokio::runtime::Handle::current(),
        server,
    );
    let llm = Arc::new(LocalLlm::new(llm_dir));
    let backend = ChatBackend::from_settings(&settings, &llm);
    let (events, received) = std::sync::mpsc::channel();
    let (_confirm, confirm_rx) = tokio::sync::mpsc::unbounded_channel();
    run_chat_turn(
        backend,
        state,
        Vec::new(),
        "Create an installation called MineColonies Pack with the MineColonies mod.".into(),
        events,
        confirm_rx,
    )
    .await;
    llm.stop();

    for event in received.try_iter() {
        match event {
            ChatEvent::Message(msg) => println!("{:?}: {}", msg.role, msg.content),
            ChatEvent::ClientError(err) => panic!("the LLM request failed: {err}"),
            _ => {}
        }
    }
    let installed = installation::load_installation(&data_dir, "MineColonies Pack").unwrap();
    println!("Minecraft {}", installed.mc_version);
    assert!(installed
        .mods
        .iter()
        .any(|m| m.project_name == "MineColonies"));
    let _ = std::fs::remove_dir_all(&data_dir);
}
