//! Integration test (task #78): a full chat turn against a mock
//! OpenAI-compatible LLM server creates the `ChatTest` installation with
//! the Sodium mod.
//!
//! This exercises the library boundary the Chat tab relies on: the
//! orchestrator builds the system prompt (app description, state
//! snapshot, rules), runs the tool loop, dispatches the
//! `create_installation` action through the real core services (against
//! a temp data dir and a canned mod catalog/fetcher), feeds the action
//! result back to the model, and streams the transcript events.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use mc_manager::core::mod_install::LatestVersionSource;
use mc_manager::core::server_process::ServerManager;
use mc_manager::llm::mock::MockLlm;
use mc_manager::llm::tools::FileFetcher;
use mc_manager::llm::{run_turn, ActionState, ChatEvent, ChatMsg, ChatRole, LlmClient};
use mc_manager::model::installation::{self, ModEntry, ModSource};
use mc_manager::model::settings::Settings;
use mc_manager::mods::catalog::{
    normalized_title, Catalog, CatalogHit, CatalogKind, CatalogSource, CatalogVersionFile,
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_data_dir() -> std::path::PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("mc-manager-chat-itest-{}-{n}", std::process::id()));
    std::fs::create_dir_all(installation::installations_root(&dir)).unwrap();
    dir
}

// ---------------------------------------------------------------------------
// Canned catalog / fetcher / latest-version source (no network)
// ---------------------------------------------------------------------------

/// One hit ("Sodium") with one version file for 1.21.4.
struct SodiumSource;

#[async_trait::async_trait]
impl CatalogSource for SodiumSource {
    fn name(&self) -> &'static str {
        "Modrinth"
    }

    async fn search(
        &self,
        query: &str,
        _game_version: Option<&str>,
        _kind: CatalogKind,
    ) -> Vec<CatalogHit> {
        let q = normalized_title(query);
        if q.is_empty() || normalized_title("Sodium").contains(&q) {
            vec![CatalogHit {
                key: normalized_title("Sodium"),
                title: "Sodium".to_string(),
                description: "Modern alternative to the Java Edition rendering engine.".to_string(),
                downloads: 1_000_000,
                icon_url: None,
                source: "Modrinth".to_string(),
                version_key: "sodium".to_string(),
                ..Default::default()
            }]
        } else {
            Vec::new()
        }
    }

    async fn get_versions(&self, _hit: &CatalogHit) -> Vec<CatalogVersionFile> {
        vec![CatalogVersionFile {
            file_name: "sodium-0.5.9.jar".to_string(),
            download_url: "http://fake.test/sodium-0.5.9.jar".to_string(),
            version_number: "0.5.9".to_string(),
            display_name: None,
            game_versions: vec!["1.21.4".to_string()],
            loaders: Vec::new(),
            size_bytes: Some(100),
            sha512: None,
            source: ModSource::Modrinth {
                slug: "sodium".to_string(),
            },
            project_name: "Sodium".to_string(),
            dependencies: Vec::new(),
        }]
    }
}

/// Writes canned bytes instead of downloading.
struct CannedFetcher {
    files: HashMap<String, Vec<u8>>,
}

impl FileFetcher for CannedFetcher {
    fn fetch(&self, url: &str, dest: &Path) -> Result<(), String> {
        let bytes = self
            .files
            .get(url)
            .cloned()
            .ok_or_else(|| format!("no canned file for {url}"))?;
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(dest, bytes).map_err(|e| e.to_string())
    }
}

/// No update data (irrelevant for a fresh creation).
struct NoLatest;

#[async_trait::async_trait]
impl LatestVersionSource for NoLatest {
    fn source_available(&self, _entry: &ModEntry) -> bool {
        false
    }
    async fn latest_versions(
        &self,
        _entry: &ModEntry,
        _game_version: &str,
    ) -> Vec<CatalogVersionFile> {
        Vec::new()
    }
}

// ---------------------------------------------------------------------------
// The scripted LLM
// ---------------------------------------------------------------------------

/// Round 1: a `create_installation` tool call (ChatTest, 1.21.4, Sodium).
const ROUND1_TOOL_CALL: &str = r#"{
  "id": "chatcmpl-itest-1",
  "object": "chat.completion",
  "created": 1700000000,
  "model": "integration-test-model",
  "choices": [{
    "index": 0,
    "message": {
      "role": "assistant",
      "content": null,
      "tool_calls": [{
        "id": "call_itest_create",
        "type": "function",
        "function": {
          "name": "create_installation",
          "arguments": "{\"name\": \"ChatTest\", \"mc_version\": \"1.21.4\", \"mods\": [{\"query\": \"sodium\"}]}"
        }
      }]
    },
    "finish_reason": "tool_calls"
  }],
  "usage": { "prompt_tokens": 10, "completion_tokens": 20, "total_tokens": 30 }
}"#;

/// Round 2: the plain-text wrap-up.
const ROUND2_REPLY: &str = r#"{
  "id": "chatcmpl-itest-2",
  "object": "chat.completion",
  "created": 1700000001,
  "model": "integration-test-model",
  "choices": [{
    "index": 0,
    "message": {
      "role": "assistant",
      "content": "Created the ChatTest installation with Sodium for Minecraft 1.21.4."
    },
    "finish_reason": "stop"
  }],
  "usage": { "prompt_tokens": 20, "completion_tokens": 10, "total_tokens": 30 }
}"#;

/// A full chat turn (mock LLM → tool loop → action execution) creates the
/// `ChatTest` installation with the Sodium mod.
#[tokio::test]
async fn chat_turn_creates_chattest_installation_with_sodium() {
    let dir = temp_data_dir();
    let state = ActionState::new(
        dir.clone(),
        Settings::default(),
        tokio::runtime::Handle::current(),
        Arc::new(tokio::sync::Mutex::new(ServerManager::new(dir.clone()))),
    )
    .with_catalog(Catalog::new(vec![Arc::new(SodiumSource)]))
    .with_fetcher(Arc::new(CannedFetcher {
        files: HashMap::from([(
            "http://fake.test/sodium-0.5.9.jar".to_string(),
            b"sodium-0.5.9-bytes".to_vec(),
        )]),
    }))
    .with_latest_version_source(Arc::new(NoLatest));

    let mut mock =
        MockLlm::start_scripted(vec![ROUND1_TOOL_CALL.to_string(), ROUND2_REPLY.to_string()]).await;
    let client = LlmClient::new(mock.base_url(), None, "integration-test-model");

    let (tx, rx) = std::sync::mpsc::channel();
    let (_confirm_tx, confirm_rx) = tokio::sync::mpsc::unbounded_channel();
    let handle = tokio::spawn(async move {
        run_turn(
            client,
            state,
            Vec::new(),
            "Set up a new installation called ChatTest with the Sodium mod".to_string(),
            tx,
            confirm_rx,
        )
        .await;
    });
    handle.await.expect("the turn must not panic");

    // Drain the transcript events.
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }

    // 1. The ChatTest installation exists with the Sodium mod.
    let install =
        installation::load_installation(&dir, "ChatTest").expect("ChatTest must have been created");
    assert_eq!(install.mc_version, "1.21.4");
    assert_eq!(
        install.mods.len(),
        1,
        "exactly the Sodium mod: {:?}",
        install.mods
    );
    assert_eq!(install.mods[0].project_name, "Sodium");
    assert_eq!(install.mods[0].version_number, "0.5.9");
    assert_eq!(
        install.mods[0].source,
        ModSource::Modrinth {
            slug: "sodium".into()
        }
    );
    // The mod jar actually landed on disk (through the canned fetcher).
    let jar = installation::installation_dir(&dir, "ChatTest")
        .join("mods")
        .join("sodium-0.5.9.jar");
    assert!(jar.is_file(), "the mod jar was downloaded to {jar:?}");

    // 2. The transcript: a successful action card and a final assistant
    //    reply, plus the end-of-turn state handover.
    let msgs: Vec<&ChatMsg> = events
        .iter()
        .filter_map(|e| match e {
            ChatEvent::Message(m) => Some(m),
            _ => None,
        })
        .collect();
    let action = msgs
        .iter()
        .find(|m| m.role == ChatRole::Action)
        .expect("an action-result card");
    let summary = action
        .action
        .as_ref()
        .expect("the card carries its summary");
    assert_eq!(summary.name, "create_installation");
    assert!(summary.ok, "the action succeeded: {}", action.content);
    assert!(action.content.contains("ChatTest"), "{}", action.content);
    assert!(action.content.contains("Sodium"), "{}", action.content);
    let last = msgs.last().expect("a final assistant reply");
    assert_eq!(last.role, ChatRole::Assistant);
    assert!(last.content.contains("ChatTest"), "{}", last.content);
    assert!(
        events.iter().any(|e| matches!(e, ChatEvent::Finished(_))),
        "the turn ends with a state handover"
    );

    // 3. The wire traffic: the system prompt (app description, state
    //    snapshot, JSON-fallback instructions) and the tool definitions on
    //    round 1; the executed tool's result round-trips on round 2.
    let requests = mock.drain_requests();
    assert_eq!(requests.len(), 2, "one request per round");
    let first = requests[0].body_json();
    assert_eq!(first["model"], "integration-test-model");
    let messages = first["messages"].as_array().expect("messages");
    assert_eq!(messages[0]["role"], "system");
    let system = messages[0]["content"].as_str().expect("system prompt");
    assert!(
        system.contains("Minecraft server & mod manager"),
        "the app description: {system}"
    );
    assert!(
        system.contains("```json"),
        "the JSON fallback block: {system}"
    );
    assert!(system.contains("\"action\""), "{system}");
    let tools = first["tools"].as_array().expect("tool definitions");
    let tool_names: Vec<&str> = tools
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap())
        .collect();
    assert!(
        tool_names.contains(&"create_installation"),
        "{tool_names:?}"
    );
    assert!(
        tool_names.contains(&"delete_installation"),
        "{tool_names:?}"
    );
    assert_eq!(
        messages.last().unwrap()["content"],
        "Set up a new installation called ChatTest with the Sodium mod",
        "the user message closes round 1"
    );

    let second = requests[1].body_json();
    let messages2 = second["messages"].as_array().expect("messages");
    let tool_result = messages2
        .iter()
        .find(|m| m["role"] == "tool")
        .expect("the tool result round-trips to the model");
    assert_eq!(tool_result["tool_call_id"], "call_itest_create");
    assert!(
        tool_result["content"]
            .as_str()
            .unwrap()
            .contains("ChatTest"),
        "the result is fed back"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
