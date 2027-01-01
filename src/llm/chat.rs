//! The chat transcript model and the LLM turn orchestration.
//!
//! The chat tab keeps its transcript as a `Vec<ChatMsg>` in `AppState`
//! (the in-memory transcript is the source of truth; every change is also
//! appended, as plain text with timestamps, to `data/logs/chat.log`).
//!
//! On top of the transcript model this module holds the turn
//! orchestrator ([`run_turn`]) that connects the Chat tab to the LLM
//! client ([`crate::llm::client::LlmClient`]) and the action dispatcher
//! ([`crate::llm::tools`]):
//!
//! - the **system prompt** ([`system_prompt`]) describes the app, carries
//!   a current-state snapshot (installations with version + mod count,
//!   the selected installation, the LLM settings) refreshed each turn,
//!   and the rules (act through tools, report results in one short
//!   sentence, ask before risky actions);
//! - the **tool loop**: every model call offers the tools; `tool_calls`
//!   are executed through the dispatcher, their results are appended as
//!   tool-result messages and the model is called again — at most
//!   [`MAX_TOOL_ROUNDS`] model calls per user turn;
//! - the **JSON fallback** for models without tool support: the system
//!   prompt tells the model it may reply with a single fenced
//!   `{"action": ..., "args": ...}` block instead; [`extract_json_action`]
//!   parses the last such block, the action is executed, the result is
//!   appended as a new user message (`Result: ...`) and the model is
//!   re-asked to confirm;
//! - the **confirmation gate**: risky actions (such as
//!   `delete_installation`) pause the turn and wait for the user's
//!   [Yes]/[No] decision ([`ChatEvent::ConfirmRequest`]).
//!
//! The orchestrator is egui-free and event-driven: [`run_turn`] sends
//! [`ChatEvent`]s over a plain `std::sync::mpsc` channel and the UI
//! thread drains them every frame, so it is unit-testable with the mock
//! LLM server ([`crate::llm::mock`]).

use std::sync::{mpsc, Arc};

use serde::{Deserialize, Serialize};

use crate::core::disk_space;
use crate::core::import::format_bytes;
use crate::core::loader::Loader;
use crate::core::repair::{self, Problem};
use crate::core::short_lived;
use crate::llm::client::{LlmClient, Message, Tool};
use crate::llm::local::{self, LocalLlm, LocalLlmError};
use crate::llm::tools::{execute, pick_restore_point, ActionState, AppAction};
use crate::model::installation;
use crate::model::settings::{LlmProvider, Settings};
use crate::mods::catalog::loader_label;

// ---------------------------------------------------------------------------
// Transcript message model
// ---------------------------------------------------------------------------

/// Who produced a transcript message.
///
/// `User` and `Assistant` are the conversation itself; `Action` is a card
/// summarising an action the assistant performed; `Confirm` is the inline
/// "Confirm: ...? [Yes] [No]" prompt for risky actions; `System` is
/// a small centred note; `Error` is the inline red bubble shown when the
/// LLM client fails (never sent back to the model).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatRole {
    User,
    Assistant,
    /// A card summarising an action the assistant performed (see
    /// [`ChatMsg::action`]).
    Action,
    /// The inline confirmation prompt for a risky action.
    Confirm,
    /// A small centred system note.
    System,
    /// An inline error bubble (an LLM client failure).
    Error,
}

impl ChatRole {
    /// The short speaker label shown with the bubble.
    pub fn label(self) -> &'static str {
        match self {
            ChatRole::User => "You",
            ChatRole::Assistant => "Assistant",
            ChatRole::Action => "Action",
            ChatRole::Confirm => "Confirm",
            ChatRole::System => "System",
            ChatRole::Error => "Error",
        }
    }
}

/// The structured summary of an executed action (the LLM's tool call and
/// its outcome), rendered as a bordered card in the transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionSummary {
    /// The action (tool) that was executed, e.g. `"create_installation"`.
    pub name: String,
    /// A one-line summary of the outcome.
    pub result: String,
    /// Whether the action succeeded (drives the check/cross icon).
    pub ok: bool,
}

/// One message of the chat transcript.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatMsg {
    pub role: ChatRole,
    /// The message text. For [`ChatRole::Action`] messages this is the
    /// result summary (the same text as [`ActionSummary::result`]); for
    /// [`ChatRole::Confirm`] messages it is the full prompt line.
    pub content: String,
    /// Present only for [`ChatRole::Action`] messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<ActionSummary>,
}

impl ChatMsg {
    /// A user message.
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::User,
            content: content.into(),
            action: None,
        }
    }

    /// An assistant reply.
    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::Assistant,
            content: content.into(),
            action: None,
        }
    }

    /// An action card. `content` is set to `result` so the message has a
    /// plain-text form even before the structured summary is read.
    pub fn action(name: impl Into<String>, result: impl Into<String>, ok: bool) -> Self {
        let name = name.into();
        let result = result.into();
        Self {
            role: ChatRole::Action,
            content: result.clone(),
            action: Some(ActionSummary { name, result, ok }),
        }
    }

    /// The inline confirmation prompt for a risky action:
    /// `Confirm: {summary}?` (the [Yes]/[No] buttons are drawn by the UI
    /// while the confirmation is pending).
    pub fn confirm(summary: impl Into<String>) -> Self {
        Self {
            role: ChatRole::Confirm,
            content: format!("Confirm: {}?", summary.into()),
            action: None,
        }
    }

    /// A system note.
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::System,
            content: content.into(),
            action: None,
        }
    }

    /// An error message (an LLM client failure).
    pub fn error(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::Error,
            content: content.into(),
            action: None,
        }
    }

    /// This message in the LLM client's wire format, or `None` when the
    /// message is not part of the conversation (errors are UI-only, and a
    /// confirmation prompt says nothing on its own — its outcome follows
    /// as a system note and/or an action card).
    pub fn to_client_message(&self) -> Option<Message> {
        match self.role {
            ChatRole::User => Some(Message::user(&self.content)),
            ChatRole::Assistant => Some(Message::assistant(&self.content)),
            ChatRole::System => Some(Message::system(&self.content)),
            ChatRole::Action => {
                let action = self.action.as_ref()?;
                let status = if action.ok { "succeeded" } else { "failed" };
                Some(Message::system(format!(
                    "The action \"{}\" {status}: {}",
                    action.name, action.result
                )))
            }
            ChatRole::Confirm | ChatRole::Error => None,
        }
    }

    /// One line of the append-only chat log (without the timestamp the
    /// writer adds). Newlines are flattened so one message = one line.
    pub fn log_line(&self) -> String {
        let content = flatten_newlines(&self.content);
        match self.role {
            ChatRole::User => format!("you: {content}"),
            ChatRole::Assistant => format!("assistant: {content}"),
            ChatRole::Action => {
                let Some(action) = self.action.as_ref() else {
                    return format!("action: {content}");
                };
                let status = if action.ok { "ok" } else { "failed" };
                format!(
                    "action: {} ({}): {}",
                    action.name,
                    status,
                    flatten_newlines(&action.result)
                )
            }
            ChatRole::Confirm => format!("confirm: {content}"),
            ChatRole::System => format!("system: {content}"),
            ChatRole::Error => format!("error: {content}"),
        }
    }
}

/// The transcript in the LLM client's wire format (errors and
/// confirmation prompts are skipped).
pub fn transcript_to_messages(msgs: &[ChatMsg]) -> Vec<Message> {
    msgs.iter().filter_map(ChatMsg::to_client_message).collect()
}

/// Replace newlines with single spaces (keeps the log one message per
/// line).
pub fn flatten_newlines(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\n' | '\r' => ' ',
            c => c,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// System prompt
// ---------------------------------------------------------------------------

fn low_space_note(free: Option<u64>) -> String {
    let Some(free) = free.filter(|free| disk_space::is_low(*free)) else {
        return String::new();
    };
    format!(
        "Disk space is low: {} free. Warn the user before anything that adds files.\n",
        format_bytes(free)
    )
}

/// Build the system prompt for one turn.
///
/// Describes the app, carries the current-state snapshot (the
/// installations with version + mod/pack counts, the selected
/// installation, the LLM settings) refreshed from `state` at call time,
/// and the rules the model must follow.
pub fn system_prompt(state: &ActionState) -> String {
    let mut out = String::new();
    out.push_str(
        "You are the built-in assistant of mc-manager, a Minecraft server & mod manager. \
         You manage the user's Minecraft installations from this chat: creating, selecting \
         and deleting installations; searching the mod catalog (Modrinth + CurseForge) and \
         adding, removing or updating mods and resource packs; starting and stopping \
         dedicated servers; and backing up installation configurations.\n\n\
         Current state (refreshed every turn):\n",
    );
    match installation::list_installations(&state.data_dir) {
        Ok(list) if !list.is_empty() => {
            out.push_str("Installations:\n");
            for inst in &list {
                let selected = state
                    .selected_installation
                    .as_deref()
                    .is_some_and(|s| s == inst.name);
                out.push_str(&format!(
                    "- \"{}\" (Minecraft {}, mod loader: {}, {} mods, {} resource packs, dedicated server: {}){}\n",
                    inst.name,
                    inst.mc_version,
                    inst.active_loader().map_or("none", loader_label),
                    inst.mods.len(),
                    inst.resourcepacks.len(),
                    if inst.server.enabled { "on" } else { "off" },
                    if selected { " [selected]" } else { "" },
                ));
            }
        }
        Ok(_) => out.push_str("Installations: none yet.\n"),
        Err(_) => out.push_str("Installations: (could not be listed)\n"),
    }
    match state.selected_installation.as_deref() {
        Some(name) => out.push_str(&format!("Selected installation: \"{name}\"\n")),
        None => out.push_str("Selected installation: none\n"),
    }
    out.push_str(&low_space_note(disk_space::free(&state.data_dir)));
    let llm = &state.settings.llm;
    let llm_line = match llm.provider {
        LlmProvider::BuiltIn => format!(
            "LLM: the built-in assistant ({}), running on this computer.",
            local::MODEL_LABEL
        ),
        LlmProvider::Server => format!(
            "LLM settings: base URL {}, model {}, API key {}.",
            llm.base_url,
            llm.model,
            if llm.api_key.is_some() {
                "set"
            } else {
                "not set"
            },
        ),
    };
    out.push_str(&format!(
        "{llm_line}\n\n\
         Rules:\n\
         - Use the provided tools to act in the app. Never claim something changed without calling a tool.\n\
         - After acting, report the result in one short sentence.\n\
         - Before you change or delete an installation, the app saves a short-lived backup of it, kept for a week; the user can restore it with Restore Backup on the Installations tab.\n\
         - Ask the user in plain text before risky actions. The app shows a confirmation prompt for delete_installation, add_loader, update_mod, repair_installation and go_back, so call those tools only when the user has already agreed. Never update mods on your own.\n\
         - If you cannot use the tools, you may instead reply with a single fenced JSON block:\n\
           ```json\n\
           {{\"action\": \"<action name>\", \"args\": {{...}}}}\n\
           ```\n\
           where <action name> is one of the tool names and args uses the same parameter fields. At most one such block per reply.\n\
         - Mods only run with a mod loader (NeoForge, Forge or Fabric), and only with the one they are made for. create_installation picks it. If the user wants mods in an installation without one, offer add_loader.\n\
         - If the game crashes or does not start, or mods are installed twice, call scan_installation, tell the user what it found and offer repair_installation. It saves a restore point first; go_back undoes it.\n\
         - When an action fails because something must be chosen (a Minecraft version, a mod loader, which mods to keep), explain the options in a sentence and ask the user which they want. If the user asked you to choose, pick the option that keeps the most of what they asked for and try again.\n\
         - Keep replies short and in plain text.\n",
    ));
    out
}

/// The one-line summary of a risky action shown in the
/// confirmation prompt (e.g. `delete installation 'Hub' (3 mods, 1
/// resource packs); it is kept as a short-lived backup for 7 days`).
pub fn confirm_summary(action: &AppAction, state: &ActionState) -> String {
    match action {
        AppAction::DeleteInstallation { name } => {
            let kept = format!(
                "it is kept as a short-lived backup for {} days",
                short_lived::LIFETIME.as_secs() / 86_400
            );
            match installation::load_installation(&state.data_dir, name) {
                Ok(inst) => format!(
                    "delete installation '{}' ({} mods, {} resource packs); {kept}",
                    inst.name,
                    inst.mods.len(),
                    inst.resourcepacks.len(),
                ),
                Err(_) => format!("delete installation '{name}'; {kept}"),
            }
        }
        AppAction::AddLoader {
            installation,
            loader,
        } => format!(
            "add {} to '{installation}' (a restore point is saved first)",
            loader.map_or("a mod loader", Loader::label)
        ),
        AppAction::UpdateMod {
            installation,
            mod_name,
            version,
        } => format!(
            "update {mod_name} in '{installation}' to {}, with the mods it needs (a restore point is saved first)",
            version.as_deref().unwrap_or("the newest version")
        ),
        AppAction::RepairInstallation { installation } => {
            match repair::scan(&state.data_dir, installation.trim()) {
                Ok(problems) if problems.is_empty() => {
                    format!("repair '{installation}' (no problems were found)")
                }
                Ok(problems) => {
                    let found: Vec<String> = problems.iter().map(Problem::describe).collect();
                    format!(
                        "repair '{installation}' (a restore point is saved first): {}",
                        found.join("; ")
                    )
                }
                Err(err) => format!("repair '{installation}' ({err})"),
            }
        }
        AppAction::GoBack {
            installation,
            restore_point,
            worlds,
        } => match pick_restore_point(&state.data_dir, installation, restore_point.as_deref()) {
            Ok(point) => format!(
                "bring '{installation}' back to \"{}\"{} (the current state becomes a restore point)",
                point.reason,
                if worlds.unwrap_or(true) && point.worlds > 0 {
                    ", including its worlds"
                } else {
                    ""
                }
            ),
            Err(err) => format!("go back in '{installation}' ({err})"),
        },
        other => format!("execute {}", other.name()),
    }
}

// ---------------------------------------------------------------------------
// JSON fallback (models without tool support)
// ---------------------------------------------------------------------------

/// Parse the model's last action block out of a reply.
///
/// Returns `(action name, arguments JSON string)` for the **last**
/// fenced code block whose content is a JSON object with an `action`
/// field holding one of the registered action names (`args` optional,
/// defaulting to `{}`). When no fenced block qualifies, a whole reply
/// that is itself one bare JSON action object is accepted (lenient
/// mode). Returns `None` when the reply carries no usable action block
/// (a plain conversational answer).
pub fn extract_json_action(text: &str) -> Option<(String, String)> {
    let mut found = None;
    for block in fenced_blocks(text) {
        if let Some(action) = parse_action_block(&block) {
            found = Some(action);
        }
    }
    if found.is_some() {
        return found;
    }
    let trimmed = text.trim();
    if trimmed.starts_with('{') {
        parse_action_object(trimmed)
    } else {
        None
    }
}

/// One fenced code block of `text` (the content between the ``` fence
/// markers; one-line blocks like "```{...}```" count, and an unterminated
/// final block counts too — models sometimes drop the closing fence).
///
/// Splitting on the ``` marker (rather than line-scanning) makes this
/// robust to fences anywhere in a line.
fn fenced_blocks(text: &str) -> Vec<String> {
    text.split("```")
        .enumerate()
        .filter(|(i, _)| i % 2 == 1)
        .map(|(_, part)| part.to_string())
        .collect()
}

/// The content of a fenced-block part (everything after the opening
/// fence's language-tag line, when there is one).
///
/// The first line of a part is the tail of the opening fence (a language
/// tag like `json`, or nothing). It may also be the start of JSON that
/// shares the fence line, so parsing tries the whole part first and then
/// the part without its first line.
fn parse_action_block(part: &str) -> Option<(String, String)> {
    if let Some(action) = parse_action_object(part) {
        return Some(action);
    }
    part.find('\n')
        .and_then(|pos| parse_action_object(&part[pos + 1..]))
}

/// A fenced (or bare) JSON block as an action: `action` must be one of
/// the registered names; `args` passes through untouched (the
/// dispatcher reports malformed arguments).
fn parse_action_object(block: &str) -> Option<(String, String)> {
    let value: serde_json::Value = serde_json::from_str(block.trim()).ok()?;
    let name = value.get("action")?.as_str()?.trim().to_string();
    if name.is_empty() || !crate::llm::tools::action_names().contains(&name.as_str()) {
        return None;
    }
    let args = match value.get("args") {
        None | Some(serde_json::Value::Null) => "{}".to_string(),
        Some(other) => other.to_string(),
    };
    Some((name, args))
}

/// `text` with every action block removed (all other content and all
/// non-action code blocks are kept; blank runs left by the removal
/// collapse).
///
/// Like [`fenced_blocks`], the text is split on the ``` marker: even
/// parts are outside content (kept verbatim), odd parts are block
/// bodies — kept (re-fenced) only when they are not action objects.
pub fn strip_json_action_blocks(text: &str) -> String {
    let mut out = String::new();
    for (i, part) in text.split("```").enumerate() {
        if i % 2 == 0 {
            out.push_str(part);
        } else if parse_action_block(part).is_none() {
            // A non-action block: kept with its fences.
            out.push_str("```");
            out.push_str(part);
            out.push_str("```");
        }
    }
    // Collapse blank runs (left by removed blocks) down to one newline.
    let mut result = String::with_capacity(out.len());
    let mut prev_newline = false;
    for ch in out.chars() {
        if ch == '\n' {
            if prev_newline {
                continue;
            }
            prev_newline = true;
        } else {
            prev_newline = false;
        }
        result.push(ch);
    }
    result.trim().to_string()
}

// ---------------------------------------------------------------------------
// Turn orchestration
// ---------------------------------------------------------------------------

/// Maximum model calls per user turn (tool rounds + fallback re-asks).
pub const MAX_TOOL_ROUNDS: usize = 5;

/// How many recent transcript messages are replayed to the model as
/// history (older ones are dropped — the system prompt's state snapshot
/// carries what still matters).
const HISTORY_MESSAGE_LIMIT: usize = 60;

/// A risky action awaiting the user's [Yes]/[No] decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatConfirm {
    /// The action name (e.g. `"delete_installation"`).
    pub name: String,
    /// What will happen if confirmed (the text of the prompt line).
    pub summary: String,
}

/// One message from the turn orchestrator to the chat UI.
///
/// The UI thread drains these every frame (plain synchronous channel —
/// the orchestrator runs on the tokio runtime, the transcript and the
/// log belong to the UI).
pub enum ChatEvent {
    /// Append a message to the transcript (and the chat log).
    Message(ChatMsg),
    /// A risky action awaits confirmation: show
    /// `Confirm: {summary}? [Yes] [No]` inline and send the decision
    /// through the confirmation channel.
    ConfirmRequest(ChatConfirm),
    /// The user answered a confirmation (clear the [Yes]/[No] buttons).
    ConfirmResolved(bool),
    /// The turn finished (success, client error or user cancel); the UI
    /// adopts the state changes and re-enables Send. Boxed (the
    /// [`ActionState`] is large; the other variants are small).
    Finished(Box<ActionState>),
    /// The LLM request itself failed (transport / auth / HTTP error).
    /// The raw error text is carried for the UI's error toast (friendly
    /// message + expandable detail) and `app.log`; a matching error
    /// bubble is also appended to the transcript.
    ClientError(String),
}

impl std::fmt::Debug for ChatEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ChatEvent::Message(msg) => f.debug_tuple("Message").field(msg).finish(),
            ChatEvent::ConfirmRequest(c) => f.debug_tuple("ConfirmRequest").field(c).finish(),
            ChatEvent::ConfirmResolved(decision) => {
                f.debug_tuple("ConfirmResolved").field(decision).finish()
            }
            ChatEvent::Finished(state) => f
                .debug_struct("Finished")
                .field("data_dir", &state.data_dir)
                .field("selected_installation", &state.selected_installation)
                .finish(),
            ChatEvent::ClientError(err) => f.debug_tuple("ClientError").field(err).finish(),
        }
    }
}

/// End a turn whose LLM could not answer: an error bubble, the error for
/// the UI's toast, and the state handed back.
fn fail_turn(events: &mpsc::Sender<ChatEvent>, action_state: ActionState, error: String) {
    let _ = events.send(ChatEvent::Message(ChatMsg::error(error.clone())));
    let _ = events.send(ChatEvent::ClientError(error));
    let _ = events.send(ChatEvent::Finished(Box::new(action_state)));
}

/// Where a chat turn's answers come from.
pub enum ChatBackend {
    /// The LLM server configured in the settings.
    Server(LlmClient),
    /// The built-in assistant, started when the turn needs it.
    BuiltIn(Arc<LocalLlm>),
}

impl ChatBackend {
    /// The backend the settings pick.
    pub fn from_settings(settings: &Settings, local: &Arc<LocalLlm>) -> Self {
        match settings.llm.provider {
            LlmProvider::Server => Self::Server(LlmClient::from_settings(settings)),
            LlmProvider::BuiltIn => Self::BuiltIn(Arc::clone(local)),
        }
    }

    async fn client(self) -> Result<LlmClient, LocalLlmError> {
        match self {
            Self::Server(client) => Ok(client),
            Self::BuiltIn(local) => {
                let connection = local.ensure_running().await?;
                Ok(LlmClient::new(
                    connection.base_url,
                    Some(connection.api_key),
                    local::MODEL_NAME,
                ))
            }
        }
    }
}

/// [`run_turn`] with the backend's client, starting the built-in assistant
/// first when it answers the chat.
pub async fn run_chat_turn(
    backend: ChatBackend,
    action_state: ActionState,
    history: Vec<ChatMsg>,
    user_text: String,
    events: mpsc::Sender<ChatEvent>,
    confirm_rx: tokio::sync::mpsc::UnboundedReceiver<bool>,
) {
    match backend.client().await {
        Ok(client) => run_turn(client, action_state, history, user_text, events, confirm_rx).await,
        Err(err) => fail_turn(&events, action_state, err.to_string()),
    }
}

/// Run one full chat turn: the tool loop with the JSON fallback and the
/// confirmation gate for risky actions.
///
/// `history` is the transcript **before** the new user message;
/// `user_text` is that message (it is not sent through the transcript
/// mapping — it is pushed to the wire verbatim). `events` receives the
/// transcript messages, the confirmation request and the final
/// [`ChatEvent::Finished`] (which moves the mutated [`ActionState`] back
/// to the UI). The call never panics on a model refusal: a missing
/// decision (the channel closed) counts as "No".
pub async fn run_turn(
    client: LlmClient,
    mut action_state: ActionState,
    history: Vec<ChatMsg>,
    user_text: String,
    events: mpsc::Sender<ChatEvent>,
    mut confirm_rx: tokio::sync::mpsc::UnboundedReceiver<bool>,
) {
    let tools = all_tools_cached();
    // One short-lived backup per installation per turn.
    action_state.backed_up.clear();

    let recent = if history.len() > HISTORY_MESSAGE_LIMIT {
        &history[history.len() - HISTORY_MESSAGE_LIMIT..]
    } else {
        &history[..]
    };
    let mut messages: Vec<Message> = Vec::with_capacity(recent.len() + 2);
    messages.push(Message::system(system_prompt(&action_state)));
    messages.extend(recent.iter().filter_map(ChatMsg::to_client_message));
    messages.push(Message::user(&user_text));

    for _round in 0..MAX_TOOL_ROUNDS {
        let result = match client.chat(messages.clone(), Some(tools.clone())).await {
            Ok(result) => result,
            Err(err) => return fail_turn(&events, action_state, err.to_string()),
        };

        let tool_calls = result
            .message
            .tool_calls
            .clone()
            .filter(|calls| !calls.is_empty());

        let Some(calls) = tool_calls else {
            // ---- No tool calls: JSON fallback or the final answer -------
            let full = result.message.content.clone();
            match extract_json_action(&full) {
                Some((name, args)) => {
                    // Show the reply without the action block, then
                    // execute the action and re-ask the model.
                    let display = strip_json_action_blocks(&full);
                    if !display.trim().is_empty() {
                        let _ = events.send(ChatEvent::Message(ChatMsg::assistant(display)));
                    }
                    messages.push(Message::assistant(full));
                    let note = match AppAction::from_tool_call(&name, &args) {
                        Err(err) => format!("Result: error: {err}"),
                        Ok(action) => {
                            let summary = confirm_summary(&action, &action_state);
                            if action.needs_confirmation()
                                && !confirm_with_user(&events, &mut confirm_rx, &action, summary)
                                    .await
                            {
                                let _ = events.send(ChatEvent::Message(ChatMsg::action(
                                    action.name().to_string(),
                                    "Cancelled — the user declined to confirm; the action was not executed.".to_string(),
                                    false,
                                )));
                                "Result: the user declined to confirm this action — it was not executed."
                                    .to_string()
                            } else {
                                let action_name = action.name().to_string();
                                match execute(&mut action_state, action).await {
                                    Ok(res) => {
                                        let _ = events.send(ChatEvent::Message(ChatMsg::action(
                                            action_name,
                                            res.summary.clone(),
                                            true,
                                        )));
                                        format!("Result: {}", res.summary)
                                    }
                                    Err(err) => {
                                        let _ = events.send(ChatEvent::Message(ChatMsg::action(
                                            action_name,
                                            err.to_string(),
                                            false,
                                        )));
                                        format!("Result: error: {err}")
                                    }
                                }
                            }
                        }
                    };
                    let _ = events.send(ChatEvent::Message(ChatMsg::user(note.clone())));
                    messages.push(Message::user(note));
                    continue;
                }
                None => {
                    // The final answer.
                    if !full.trim().is_empty() {
                        let _ = events.send(ChatEvent::Message(ChatMsg::assistant(full)));
                    }
                    let _ = events.send(ChatEvent::Finished(Box::new(action_state)));
                    return;
                }
            }
        };

        // ---- Tool calls ---------------------------------------------------
        if !result.message.content.trim().is_empty() {
            let _ = events.send(ChatEvent::Message(ChatMsg::assistant(
                result.message.content.clone(),
            )));
        }
        messages.push(result.message.clone());

        for call in calls {
            let (name, args) = (call.function.name.clone(), call.function.arguments.clone());
            let action = match AppAction::from_tool_call(&name, &args) {
                Ok(action) => action,
                Err(err) => {
                    // Unknown action / bad arguments: show the failure and
                    // feed the error back so the model can recover.
                    let text = format!("Error: {err}");
                    let _ = events.send(ChatEvent::Message(ChatMsg::action(
                        name.clone(),
                        err.to_string(),
                        false,
                    )));
                    messages.push(Message::tool_result(&call.id, &text));
                    continue;
                }
            };

            if action.needs_confirmation() {
                let summary = confirm_summary(&action, &action_state);
                if !confirm_with_user(&events, &mut confirm_rx, &action, summary).await {
                    let _ = events.send(ChatEvent::Message(ChatMsg::action(
                        action.name().to_string(),
                        "Cancelled — the user declined to confirm; the action was not executed."
                            .to_string(),
                        false,
                    )));
                    messages.push(Message::tool_result(
                        &call.id,
                        "The user declined to confirm this action. It was NOT executed. \
                         Do not retry it; tell the user what would have happened instead.",
                    ));
                    continue;
                }
            }

            let action_name = action.name().to_string();
            match execute(&mut action_state, action).await {
                Ok(res) => {
                    let _ = events.send(ChatEvent::Message(ChatMsg::action(
                        action_name.clone(),
                        res.summary.clone(),
                        true,
                    )));
                    // The summary goes back to the model verbatim.
                    messages.push(Message::tool_result(&call.id, &res.summary));
                }
                Err(err) => {
                    // The error string is fed back so the model can
                    // explain or retry.
                    let text = format!("Error: {err}");
                    let _ = events.send(ChatEvent::Message(ChatMsg::action(
                        action_name.clone(),
                        err.to_string(),
                        false,
                    )));
                    messages.push(Message::tool_result(&call.id, &text));
                }
            }
        }
        // Next round: the model sees the tool results.
    }

    // MAX_TOOL_ROUNDS model calls without a final content answer.
    let _ = events.send(ChatEvent::Message(ChatMsg::system(
        "Stopped after 5 rounds of actions without a final answer — let me know if anything is missing.",
    )));
    let _ = events.send(ChatEvent::Finished(Box::new(action_state)));
}

/// Ask the user to confirm a risky action; `true` only on an
/// explicit Yes. A closed decision channel counts as "No".
async fn confirm_with_user(
    events: &mpsc::Sender<ChatEvent>,
    confirm_rx: &mut tokio::sync::mpsc::UnboundedReceiver<bool>,
    action: &AppAction,
    summary: String,
) -> bool {
    let _ = events.send(ChatEvent::ConfirmRequest(ChatConfirm {
        name: action.name().to_string(),
        summary: summary.clone(),
    }));
    let _ = events.send(ChatEvent::Message(ChatMsg::confirm(&summary)));
    let decision = confirm_rx.recv().await.unwrap_or(false);
    let _ = events.send(ChatEvent::ConfirmResolved(decision));
    let _ = events.send(ChatEvent::Message(ChatMsg::system(if decision {
        "Confirmed — proceeding."
    } else {
        "Cancelled — the action was not executed."
    })));
    decision
}

/// The tool list is static (the action registry never changes); build it
/// once per process.
fn all_tools_cached() -> Vec<Tool> {
    use std::sync::OnceLock;
    static TOOLS: OnceLock<Vec<Tool>> = OnceLock::new();
    TOOLS.get_or_init(crate::llm::tools::all_tools).clone()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::mod_install::LatestVersionSource;
    use crate::core::server_process::ServerManager;
    use crate::llm::client::Role;
    use crate::llm::mock::MockLlm;
    use crate::llm::tools::FileFetcher;
    use crate::model::installation::ModSource;
    use crate::model::settings::Settings;
    use crate::mods::catalog::{
        normalized_title, Catalog, CatalogHit, CatalogKind, CatalogSource, CatalogVersionFile,
    };
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    // -- fakes (same shape as the tools.rs test doubles) -------------------

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_data_dir() -> std::path::PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("mc-manager-chat-test-{}-{n}", std::process::id()));
        std::fs::create_dir_all(installation::installations_root(&dir)).unwrap();
        dir
    }

    /// A fake catalog source: canned hits (filtered by query substring)
    /// and per-project version files, keyed by the hit's `version_key`.
    struct FakeSource {
        hits: Vec<CatalogHit>,
        versions: HashMap<String, Vec<CatalogVersionFile>>,
    }

    #[async_trait::async_trait]
    impl CatalogSource for FakeSource {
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
            self.hits
                .iter()
                .filter(|h| q.is_empty() || h.key.contains(&q))
                .cloned()
                .collect()
        }
        async fn get_versions(&self, hit: &CatalogHit) -> Vec<CatalogVersionFile> {
            self.versions
                .get(&hit.version_key)
                .cloned()
                .unwrap_or_default()
        }
    }

    fn fake_hit(title: &str, slug: &str) -> CatalogHit {
        CatalogHit {
            key: normalized_title(title),
            title: title.to_string(),
            description: "a test mod".to_string(),
            downloads: 1000,
            icon_url: None,
            source: "Modrinth".to_string(),
            version_key: slug.to_string(),
            ..Default::default()
        }
    }

    fn fake_file(title: &str, slug: &str, version: &str, games: &[&str]) -> CatalogVersionFile {
        CatalogVersionFile {
            file_name: format!("{slug}-{version}.jar"),
            download_url: format!("http://fake.test/{slug}-{version}.jar"),
            version_number: version.to_string(),
            display_name: None,
            game_versions: games.iter().map(|g| g.to_string()).collect(),
            loaders: Vec::new(),
            size_bytes: Some(100),
            sha512: None,
            source: ModSource::Modrinth {
                slug: slug.to_string(),
            },
            project_name: title.to_string(),
            dependencies: Vec::new(),
        }
    }

    fn test_catalog() -> (Catalog, Vec<(&'static str, Vec<u8>)>) {
        let files = vec![
            (
                "http://fake.test/sodium-0.5.9.jar",
                b"sodium-0.5.9-bytes".to_vec(),
            ),
            (
                "http://fake.test/lithium-0.12.2.jar",
                b"lithium-0.12.2-bytes".to_vec(),
            ),
        ];
        let catalog = Catalog::new(vec![Arc::new(FakeSource {
            hits: vec![fake_hit("Sodium", "sodium"), fake_hit("Lithium", "lithium")],
            versions: HashMap::from([
                (
                    "sodium".to_string(),
                    vec![fake_file("Sodium", "sodium", "0.5.9", &["1.21.4"])],
                ),
                (
                    "lithium".to_string(),
                    vec![fake_file("Lithium", "lithium", "0.12.2", &["1.21.4"])],
                ),
            ]),
        }) as Arc<dyn CatalogSource>]);
        (catalog, files)
    }

    struct FakeFetcher {
        files: HashMap<String, Vec<u8>>,
    }

    impl FileFetcher for FakeFetcher {
        fn fetch(&self, url: &str, dest: &Path) -> Result<(), String> {
            let bytes = self
                .files
                .get(url)
                .cloned()
                .ok_or_else(|| format!("no fake file for {url}"))?;
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(dest, bytes).map_err(|e| e.to_string())
        }
    }

    struct FakeLatestSource;

    #[async_trait::async_trait]
    impl LatestVersionSource for FakeLatestSource {
        fn source_available(&self, _entry: &crate::model::installation::ModEntry) -> bool {
            false
        }
        async fn latest_versions(
            &self,
            _entry: &crate::model::installation::ModEntry,
            _game_version: &str,
        ) -> Vec<CatalogVersionFile> {
            Vec::new()
        }
    }

    fn test_state(data_dir: std::path::PathBuf, catalog: Catalog) -> ActionState {
        ActionState::new(
            data_dir.clone(),
            Settings::default(),
            tokio::runtime::Handle::current(),
            Arc::new(tokio::sync::Mutex::new(ServerManager::new(data_dir))),
        )
        .with_catalog(catalog)
        .with_fetcher(Arc::new(FakeFetcher {
            files: test_catalog()
                .1
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
        }))
        .with_latest_version_source(Arc::new(FakeLatestSource))
    }

    // -- mock response builders --------------------------------------------

    fn tool_call_response(name: &str, args: &str, call_id: &str) -> String {
        serde_json::json!({
            "id": "chatcmpl-1",
            "model": "test",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": call_id,
                        "type": "function",
                        "index": 0,
                        "function": { "name": name, "arguments": args }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        })
        .to_string()
    }

    fn content_response(text: &str) -> String {
        serde_json::json!({
            "id": "chatcmpl-2",
            "model": "test",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": text },
                "finish_reason": "stop"
            }]
        })
        .to_string()
    }

    /// Run a full turn against a scripted mock server; returns the
    /// collected events (Finished included) and the captured requests.
    async fn run_against_mock(
        state: ActionState,
        history: Vec<ChatMsg>,
        user_text: &str,
        bodies: Vec<String>,
    ) -> (Vec<ChatEvent>, Vec<crate::llm::mock::CapturedRequest>) {
        let mut mock = MockLlm::start_scripted(bodies).await;
        let client = LlmClient::new(mock.base_url(), None, "test-model");
        let (tx, rx) = mpsc::channel();
        let (_confirm_tx, confirm_rx) = tokio::sync::mpsc::unbounded_channel();
        let user_text = user_text.to_string();
        let task = tokio::spawn(async move {
            run_turn(client, state, history, user_text, tx, confirm_rx).await;
        });
        task.await.unwrap();
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        let requests = mock.drain_requests();
        (events, requests)
    }

    fn event_msgs(events: &[ChatEvent]) -> Vec<ChatMsg> {
        events
            .iter()
            .filter_map(|e| match e {
                ChatEvent::Message(msg) => Some(msg.clone()),
                _ => None,
            })
            .collect()
    }

    fn expect_finished(events: &[ChatEvent]) {
        assert!(
            matches!(events.last(), Some(ChatEvent::Finished(_))),
            "the turn must end with Finished: {events:?}"
        );
    }

    // -- transcript model ----------------------------------------------------

    #[test]
    fn chat_role_serde_is_lowercase() {
        let cases = [
            (ChatRole::User, "\"user\""),
            (ChatRole::Assistant, "\"assistant\""),
            (ChatRole::Action, "\"action\""),
            (ChatRole::Confirm, "\"confirm\""),
            (ChatRole::System, "\"system\""),
            (ChatRole::Error, "\"error\""),
        ];
        for (role, expected) in cases {
            assert_eq!(serde_json::to_string(&role).unwrap(), expected);
            let back: ChatRole = serde_json::from_str(expected).unwrap();
            assert_eq!(back, role);
        }
        assert!(serde_json::from_str::<ChatRole>("\"nope\"").is_err());
    }

    #[test]
    fn role_labels_are_user_facing() {
        assert_eq!(ChatRole::User.label(), "You");
        assert_eq!(ChatRole::Assistant.label(), "Assistant");
        assert_eq!(ChatRole::Action.label(), "Action");
        assert_eq!(ChatRole::Confirm.label(), "Confirm");
        assert_eq!(ChatRole::System.label(), "System");
        assert_eq!(ChatRole::Error.label(), "Error");
    }

    #[test]
    fn constructors_set_fields() {
        let u = ChatMsg::user("hi");
        assert_eq!(u.role, ChatRole::User);
        assert_eq!(u.content, "hi");
        assert!(u.action.is_none());

        let a = ChatMsg::assistant("hello");
        assert_eq!(a.role, ChatRole::Assistant);
        assert_eq!(a.content, "hello");
        assert!(a.action.is_none());

        let s = ChatMsg::system("note");
        assert_eq!(s.role, ChatRole::System);
        assert_eq!(s.content, "note");

        let e = ChatMsg::error("boom");
        assert_eq!(e.role, ChatRole::Error);
        assert_eq!(e.content, "boom");

        let c = ChatMsg::confirm("permanently delete installation 'Hub' (1 mod, 0 resource packs)");
        assert_eq!(c.role, ChatRole::Confirm);
        assert_eq!(
            c.content,
            "Confirm: permanently delete installation 'Hub' (1 mod, 0 resource packs)?"
        );
        assert!(c.action.is_none());

        let act = ChatMsg::action("create_installation", "Created \"Hub\"", true);
        assert_eq!(act.role, ChatRole::Action);
        // content mirrors the result summary.
        assert_eq!(act.content, "Created \"Hub\"");
        assert_eq!(
            act.action.as_ref().unwrap(),
            &ActionSummary {
                name: "create_installation".into(),
                result: "Created \"Hub\"".into(),
                ok: true,
            }
        );
    }

    #[test]
    fn to_client_message_maps_roles() {
        assert_eq!(
            ChatMsg::user("hello").to_client_message().unwrap(),
            Message::user("hello")
        );
        assert_eq!(
            ChatMsg::assistant("hi").to_client_message().unwrap(),
            Message::assistant("hi")
        );
        assert_eq!(
            ChatMsg::system("note").to_client_message().unwrap(),
            Message::system("note")
        );
        // Errors and confirmation prompts are UI-only.
        assert!(ChatMsg::error("boom").to_client_message().is_none());
        assert!(ChatMsg::confirm("delete 'x'").to_client_message().is_none());
        // An action card without a structured summary has nothing to say.
        let mut odd = ChatMsg::action("x", "y", true);
        odd.action = None;
        assert!(odd.to_client_message().is_none());
    }

    #[test]
    fn to_client_message_action_becomes_system_note() {
        let ok = ChatMsg::action("create_installation", "Created \"Hub\"", true);
        let msg = ok.to_client_message().unwrap();
        assert_eq!(msg.role, Role::System);
        assert!(msg.content.contains("create_installation"));
        assert!(msg.content.contains("succeeded"));
        assert!(msg.content.contains("Created \"Hub\""));

        let bad = ChatMsg::action("add_mod", "not found", false);
        let msg = bad.to_client_message().unwrap();
        assert!(msg.content.contains("failed"));
        assert!(msg.content.contains("not found"));
    }

    #[test]
    fn transcript_to_messages_skips_errors_and_keeps_order() {
        let msgs = vec![
            ChatMsg::system("you are the mc-manager assistant"),
            ChatMsg::user("set up an installation"),
            ChatMsg::action("create_installation", "Created \"Hub\"", true),
            ChatMsg::confirm("permanently delete installation 'Hub' (0 mods, 0 resource packs)"),
            ChatMsg::assistant("Done!"),
            ChatMsg::error("LLM server not reachable"),
            ChatMsg::user("thanks"),
        ];
        let out = transcript_to_messages(&msgs);
        assert_eq!(out.len(), 5, "error + confirm are skipped");
        assert_eq!(out[0].role, Role::System);
        assert_eq!(out[1].role, Role::User);
        assert_eq!(out[2].role, Role::System, "action -> system note");
        assert_eq!(out[3].role, Role::Assistant);
        assert_eq!(out[4].role, Role::User);
        assert_eq!(out[4].content, "thanks");
    }

    #[test]
    fn log_line_formats_each_role() {
        assert_eq!(ChatMsg::user("hello").log_line(), "you: hello");
        assert_eq!(
            ChatMsg::assistant("hi there").log_line(),
            "assistant: hi there"
        );
        assert_eq!(ChatMsg::system("note").log_line(), "system: note");
        assert_eq!(ChatMsg::error("boom").log_line(), "error: boom");
        assert_eq!(
            ChatMsg::action("create_installation", "Created \"Hub\"", true).log_line(),
            "action: create_installation (ok): Created \"Hub\""
        );
        assert_eq!(
            ChatMsg::action("add_mod", "not found", false).log_line(),
            "action: add_mod (failed): not found"
        );
        assert_eq!(
            ChatMsg::confirm("permanently delete installation 'Hub' (1 mod, 0 resource packs)")
                .log_line(),
            "confirm: Confirm: permanently delete installation 'Hub' (1 mod, 0 resource packs)?"
        );
        // An action card without a structured summary falls back to text.
        let mut odd = ChatMsg::action("x", "y", true);
        odd.action = None;
        assert_eq!(odd.log_line(), "action: y");
    }

    #[test]
    fn log_line_flattens_newlines() {
        let msg = ChatMsg::user("line one\nline two\rline three");
        assert_eq!(msg.log_line(), "you: line one line two line three");
        assert_eq!(
            ChatMsg::action("act", "multi\nline", true).log_line(),
            "action: act (ok): multi line"
        );
        assert_eq!(flatten_newlines(""), "");
        assert_eq!(flatten_newlines("plain"), "plain");
    }

    #[test]
    fn chat_msg_serde_round_trip() {
        let with_action = ChatMsg::action("add_mod", "Added sodium 0.5", true);
        let json = serde_json::to_string(&with_action).unwrap();
        assert!(json.contains("\"action\":{"));
        let back: ChatMsg = serde_json::from_str(&json).unwrap();
        assert_eq!(back, with_action);

        // Without a summary the "action" key is omitted entirely ...
        let plain = ChatMsg::user("hi");
        let json = serde_json::to_string(&plain).unwrap();
        assert!(!json.contains("action"), "{json}");
        let back: ChatMsg = serde_json::from_str(&json).unwrap();
        assert_eq!(back, plain);

        // ... and old/other transcripts without the key still parse.
        let back: ChatMsg =
            serde_json::from_str(r#"{"role":"assistant","content":"old"}"#).unwrap();
        assert_eq!(back, ChatMsg::assistant("old"));
    }

    // -- system prompt -------------------------------------------------------

    #[tokio::test]
    async fn system_prompt_carries_state_snapshot_and_rules() {
        let dir = temp_data_dir();
        installation::create_installation(&dir, "Alpha", "1.21.4", false).unwrap();
        installation::create_installation(&dir, "Beta", "1.20.4", true).unwrap();
        let (catalog, files) = test_catalog();
        let mut state = test_state(dir.clone(), catalog);
        state.selected_installation = Some("Beta".to_string());
        state.settings.llm.model = "qwen2.5".to_string();
        let _ = files;

        let prompt = system_prompt(&state);
        assert!(
            prompt.contains("Minecraft server & mod manager"),
            "{prompt}"
        );
        assert!(prompt.contains("Installations:"), "{prompt}");
        assert!(
            prompt.contains(
                "\"Alpha\" (Minecraft 1.21.4, mod loader: none, 0 mods, 0 resource packs, dedicated server: off)"
            ),
            "{prompt}"
        );
        assert!(prompt.contains("\"Beta\" (Minecraft 1.20.4, mod loader: none, 0 mods, 0 resource packs, dedicated server: on) [selected]"), "{prompt}");
        assert!(
            prompt.contains("Selected installation: \"Beta\""),
            "{prompt}"
        );
        assert!(
            prompt.contains(
                "LLM settings: base URL http://localhost:11434/v1, model qwen2.5, API key not set."
            ),
            "{prompt}"
        );
        // The rules.
        assert!(prompt.contains("Use the provided tools to act"), "{prompt}");
        assert!(prompt.contains("one short sentence"), "{prompt}");
        assert!(prompt.contains("go_back"), "{prompt}");
        assert!(prompt.contains("scan_installation"), "{prompt}");
        // The JSON fallback instruction.
        assert!(
            prompt.contains("{\"action\": \"<action name>\", \"args\": {...}}"),
            "{prompt}"
        );
        assert!(prompt.contains("fenced JSON block"), "{prompt}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_model_is_told_about_low_disk_space() {
        assert!(low_space_note(Some(1 << 30)).contains("low: 1.0 GB free"));
        assert_eq!(low_space_note(Some(1 << 40)), "");
        assert_eq!(low_space_note(None), "");
    }

    #[tokio::test]
    async fn system_prompt_empty_installation_list() {
        let dir = temp_data_dir();
        let (catalog, _files) = test_catalog();
        let state = test_state(dir.clone(), catalog);
        let prompt = system_prompt(&state);
        assert!(prompt.contains("Installations: none yet."), "{prompt}");
        assert!(prompt.contains("Selected installation: none"), "{prompt}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- confirm summary ------------------------------------------------------

    #[tokio::test]
    async fn confirm_summary_names_the_installation_and_counts() {
        let dir = temp_data_dir();
        installation::create_installation(&dir, "Hub", "1.21.4", false).unwrap();
        let (catalog, _files) = test_catalog();
        let state = test_state(dir.clone(), catalog);

        let action = AppAction::DeleteInstallation {
            name: "Hub".to_string(),
        };
        assert!(action.needs_confirmation());
        let summary = confirm_summary(&action, &state);
        assert_eq!(
            summary,
            "delete installation 'Hub' (0 mods, 0 resource packs); it is kept as a short-lived backup for 7 days"
        );

        // A missing installation still yields a sensible prompt.
        let action = AppAction::DeleteInstallation {
            name: "Ghost".to_string(),
        };
        let summary = confirm_summary(&action, &state);
        assert_eq!(
            summary,
            "delete installation 'Ghost'; it is kept as a short-lived backup for 7 days"
        );

        // Other actions are never confirmed.
        assert!(!AppAction::ListInstallations.needs_confirmation());
        assert!(!AppAction::RemoveMod {
            installation: "Hub".into(),
            mod_name: "Sodium".into(),
        }
        .needs_confirmation());

        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- JSON fallback parsing -------------------------------------------------

    #[test]
    fn extract_json_action_reads_the_last_fenced_block() {
        let text = "Sure, here you go:\n```json\n{\"action\": \"list_installations\", \"args\": {}}\n```\nDone!";
        let (name, args) = extract_json_action(text).unwrap();
        assert_eq!(name, "list_installations");
        assert_eq!(args, "{}");

        // Bare block (no language tag) works too.
        let text = "```{\"action\": \"backup_all\"}```";
        let (name, args) = extract_json_action(text).unwrap();
        assert_eq!(name, "backup_all");
        assert_eq!(args, "{}");

        // The LAST qualifying block wins.
        let text = concat!(
            "```json\n",
            "{\"action\": \"list_installations\", \"args\": {}}\n",
            "```\nthen actually:\n",
            "```json\n",
            "{\"action\": \"backup_all\", \"args\": {}}\n",
            "```",
        );
        let (name, _) = extract_json_action(text).unwrap();
        assert_eq!(name, "backup_all");

        // Args pass through untouched.
        let text = "```json\n{\"action\": \"create_installation\", \"args\": {\"name\": \"X\", \"mods\": []}}\n```";
        let (name, args) = extract_json_action(text).unwrap();
        assert_eq!(name, "create_installation");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&args).unwrap()["name"],
            "X"
        );

        // Unterminated final block counts.
        let text = "do this:\n```json\n{\"action\": \"get_settings\"}";
        let (name, _) = extract_json_action(text).unwrap();
        assert_eq!(name, "get_settings");
    }

    #[test]
    fn extract_json_action_rejects_unknown_actions_and_plain_text() {
        // Unknown action name -> not an action block.
        let text = "```json\n{\"action\": \"hack_the_planet\", \"args\": {}}\n```";
        assert!(extract_json_action(text).is_none());
        // A valid JSON object without a registered action.
        let text = "```json\n{\"hello\": 1}\n```";
        assert!(extract_json_action(text).is_none());
        // Plain text.
        assert!(extract_json_action("All done, nothing to do.").is_none());
        // An empty "action" field.
        let text = "```json\n{\"action\": \"\"}\n```";
        assert!(extract_json_action(text).is_none());
    }

    #[test]
    fn extract_json_action_accepts_a_bare_whole_reply_object() {
        let text = "{\"action\": \"list_installations\", \"args\": {}}";
        let (name, args) = extract_json_action(text).unwrap();
        assert_eq!(name, "list_installations");
        assert_eq!(args, "{}");
        // ... but only when the whole reply is the object.
        let text = "Sure: {\"action\": \"list_installations\", \"args\": {}}";
        assert!(extract_json_action(text).is_none());
    }

    #[test]
    fn strip_json_action_blocks_keeps_other_content() {
        let text = "I'll create it now.\n```json\n{\"action\": \"create_installation\", \"args\": {\"name\": \"X\"}}\n```\nLet me know if you want more.";
        assert_eq!(
            strip_json_action_blocks(text),
            "I'll create it now.\nLet me know if you want more."
        );

        // Non-action code blocks are kept.
        let text = "```\necho hello\n```\n```json\n{\"action\": \"backup_all\", \"args\": {}}\n```";
        assert_eq!(strip_json_action_blocks(text), "```\necho hello\n```");

        // No blocks: unchanged (modulo trailing newline).
        assert_eq!(strip_json_action_blocks("plain text\n"), "plain text");
    }

    // -- turn orchestration ----------------------------------------------------

    /// The standard scripted "create ChatTest with Sodium" tool loop.
    const CREATE_ARGS: &str =
        r#"{"name": "ChatTest", "mc_version": "1.21.4", "mods": [{"query": "Sodium"}]}"#;

    #[tokio::test]
    async fn turn_tool_loop_creates_installation_and_reports() {
        let dir = temp_data_dir();
        let (catalog, _files) = test_catalog();
        let state = test_state(dir.clone(), catalog);

        let bodies = vec![
            tool_call_response("create_installation", CREATE_ARGS, "call_1"),
            content_response("Done — I created ChatTest with Sodium."),
        ];
        let (events, requests) =
            run_against_mock(state, Vec::new(), "Set up ChatTest", bodies).await;
        expect_finished(&events);

        // Two model calls: the tool call, then the final answer.
        assert_eq!(requests.len(), 2, "one request per round");

        // Round 1 carries the system prompt, the user message and the
        // tools (tool_choice auto).
        let first = requests[0].body_json();
        let msgs = first["messages"].as_array().unwrap();
        assert_eq!(msgs[0]["role"], "system");
        assert!(msgs[0]["content"]
            .as_str()
            .unwrap()
            .contains("Installations"));
        assert_eq!(msgs[1]["role"], "user");
        assert_eq!(msgs[1]["content"], "Set up ChatTest");
        assert_eq!(first["tool_choice"], "auto");
        assert!(
            first["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| { t["function"]["name"] == "create_installation" }),
            "the tool registry is offered"
        );

        // Round 2 carries the assistant tool_calls message and the tool
        // result (the dispatcher's summary).
        let second = requests[1].body_json();
        let msgs = second["messages"].as_array().unwrap();
        assert_eq!(msgs[2]["role"], "assistant");
        assert_eq!(msgs[2]["tool_calls"][0]["id"], "call_1");
        assert_eq!(msgs[3]["role"], "tool");
        assert_eq!(msgs[3]["tool_call_id"], "call_1");
        assert!(
            msgs[3]["content"]
                .as_str()
                .unwrap()
                .contains("Created installation 'ChatTest'"),
            "the summary is fed back: {}",
            msgs[3]["content"]
        );

        // The transcript: action card (ok) + the final assistant answer.
        let transcript = event_msgs(&events);
        let action = transcript
            .iter()
            .find(|m| m.role == ChatRole::Action)
            .expect("an action card in the transcript");
        assert!(action.action.as_ref().unwrap().ok);
        assert_eq!(action.action.as_ref().unwrap().name, "create_installation");
        assert!(action.content.contains("ChatTest"), "{:?}", action.content);
        assert!(action.content.contains("Sodium"), "{:?}", action.content);
        let last = transcript.last().unwrap();
        assert_eq!(last.role, ChatRole::Assistant);
        assert_eq!(last.content, "Done — I created ChatTest with Sodium.");

        // The installation is on disk with the Sodium mod entry + file.
        let inst = installation::load_installation(&dir, "ChatTest").unwrap();
        assert_eq!(inst.mc_version, "1.21.4");
        assert_eq!(inst.mods.len(), 1);
        assert_eq!(inst.mods[0].project_name, "Sodium");
        assert_eq!(inst.mods[0].version_number, "0.5.9");
        let file = dir
            .join("installations")
            .join("ChatTest")
            .join("mods")
            .join(&inst.mods[0].file);
        assert_eq!(std::fs::read(&file).unwrap(), b"sodium-0.5.9-bytes");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn turn_failed_action_feeds_the_error_back_to_the_model() {
        let dir = temp_data_dir();
        let (catalog, _files) = test_catalog();
        let state = test_state(dir.clone(), catalog);

        // Unknown action name -> parse error, fed back, then the model
        // recovers with a plain answer.
        let bodies = vec![
            tool_call_response("hack_the_planet", "{}", "call_1"),
            content_response("Sorry, I cannot do that."),
        ];
        let (events, requests) = run_against_mock(state, Vec::new(), "hack it", bodies).await;
        expect_finished(&events);

        let second = requests[1].body_json();
        let msgs = second["messages"].as_array().unwrap();
        let tool_msg = &msgs[3];
        assert_eq!(tool_msg["role"], "tool");
        assert!(
            tool_msg["content"]
                .as_str()
                .unwrap()
                .starts_with("Error: unknown action"),
            "the error string is fed back: {}",
            tool_msg["content"]
        );

        let transcript = event_msgs(&events);
        let card = transcript
            .iter()
            .find(|m| m.role == ChatRole::Action)
            .unwrap();
        assert!(!card.action.as_ref().unwrap().ok, "failure styling");
        assert_eq!(card.action.as_ref().unwrap().name, "hack_the_planet");
        assert!(
            card.content.contains("unknown action"),
            "{:?}",
            card.content
        );
        assert_eq!(transcript.last().unwrap().role, ChatRole::Assistant);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn turn_max_rounds_stops_at_five_model_calls() {
        let dir = temp_data_dir();
        let (catalog, _files) = test_catalog();
        let state = test_state(dir.clone(), catalog);

        // The model keeps requesting an action and never answers.
        let bodies = vec![
            tool_call_response("list_installations", "{}", "call_a"),
            tool_call_response("list_installations", "{}", "call_b"),
            tool_call_response("list_installations", "{}", "call_c"),
            tool_call_response("list_installations", "{}", "call_d"),
            tool_call_response("list_installations", "{}", "call_e"),
        ];
        let (events, requests) = run_against_mock(state, Vec::new(), "loop forever", bodies).await;
        expect_finished(&events);
        assert_eq!(requests.len(), MAX_TOOL_ROUNDS, "exactly 5 model calls");
        assert_eq!(
            MAX_TOOL_ROUNDS, 5,
            "the spec says at most 5 rounds per user turn"
        );
        // The executed actions are still in the transcript ...
        let transcript = event_msgs(&events);
        let cards: Vec<_> = transcript
            .iter()
            .filter(|m| m.role == ChatRole::Action)
            .collect();
        assert_eq!(cards.len(), 5, "every tool call was executed");
        // ... and the turn ends with the stop note.
        let note = transcript
            .iter()
            .rev()
            .find(|m| m.role == ChatRole::System)
            .unwrap();
        assert!(
            note.content.contains("Stopped after 5 rounds"),
            "{:?}",
            note.content
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn turn_json_fallback_executes_and_confirms_with_the_model() {
        let dir = temp_data_dir();
        let (catalog, _files) = test_catalog();
        let state = test_state(dir.clone(), catalog);

        // A model without tool support answers with a fenced block, then
        // confirms after the "Result:" user message.
        let bodies = vec![
            content_response("I'll set that up.\n```json\n{\"action\": \"create_installation\", \"args\": {\"name\": \"ChatTest\", \"mc_version\": \"1.21.4\", \"mods\": [{\"query\": \"Sodium\"}]}}\n```"),
            content_response("Confirmed — ChatTest is ready."),
        ];
        let (events, requests) =
            run_against_mock(state, Vec::new(), "Set up ChatTest with Sodium", bodies).await;
        expect_finished(&events);
        assert_eq!(requests.len(), 2);

        // Round 2 carries the assistant reply (block included) and the
        // "Result:" user message.
        let second = requests[1].body_json();
        let msgs = second["messages"].as_array().unwrap();
        let assistant_idx = msgs.iter().position(|m| m["role"] == "assistant").unwrap();
        assert!(msgs[assistant_idx]["content"]
            .as_str()
            .unwrap()
            .contains("\"action\": \"create_installation\""));
        let result_idx = msgs.iter().rposition(|m| m["role"] == "user").unwrap();
        assert!(
            msgs[result_idx]["content"]
                .as_str()
                .unwrap()
                .starts_with("Result: Created installation 'ChatTest'"),
            "the result is a new user message: {}",
            msgs[result_idx]["content"]
        );

        // The transcript: assistant text WITHOUT the block, the action
        // card, the "Result:" user message, the final answer.
        let transcript = event_msgs(&events);
        let assistant = transcript
            .iter()
            .find(|m| m.role == ChatRole::Assistant)
            .unwrap();
        assert_eq!(assistant.content, "I'll set that up.");
        let card = transcript
            .iter()
            .find(|m| m.role == ChatRole::Action)
            .unwrap();
        assert!(card.action.as_ref().unwrap().ok);
        assert_eq!(card.action.as_ref().unwrap().name, "create_installation");
        let result = transcript
            .iter()
            .find(|m| m.role == ChatRole::User && m.content.starts_with("Result: "))
            .expect("the Result: user message");
        assert!(result.content.contains("ChatTest"), "{:?}", result.content);

        // The installation exists with Sodium.
        let inst = installation::load_installation(&dir, "ChatTest").unwrap();
        assert_eq!(inst.mods[0].project_name, "Sodium");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn turn_json_fallback_parse_error_is_reported_back() {
        let dir = temp_data_dir();
        let (catalog, _files) = test_catalog();
        let state = test_state(dir.clone(), catalog);

        let bodies = vec![
            content_response(
                "```json\n{\"action\": \"create_installation\", \"args\": {\"mods\": []}}\n```",
            ),
            content_response("My mistake — name is required. Try again."),
        ];
        let (events, requests) = run_against_mock(state, Vec::new(), "create one", bodies).await;
        expect_finished(&events);

        let second = requests[1].body_json();
        let msgs = second["messages"].as_array().unwrap();
        let result = msgs.iter().rfind(|m| m["role"] == "user").unwrap();
        assert!(
            result["content"]
                .as_str()
                .unwrap()
                .starts_with("Result: error:"),
            "the parse error goes back as a user message: {}",
            result["content"]
        );
        // No installation was created.
        assert!(installation::list_installations(&dir).unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Pump events until a confirmation is pending; answer it; return all
    /// events from the turn.
    async fn run_with_confirmation(
        state: ActionState,
        bodies: Vec<String>,
        answer: bool,
    ) -> (Vec<ChatEvent>, tokio::task::JoinHandle<()>) {
        let mock = MockLlm::start_scripted(bodies).await;
        let client = LlmClient::new(mock.base_url(), None, "test-model");
        let (tx, rx) = mpsc::channel();
        let (confirm_tx, confirm_rx) = tokio::sync::mpsc::unbounded_channel();
        let handle = tokio::spawn(async move {
            run_turn(
                client,
                state,
                Vec::new(),
                "delete the installation".to_string(),
                tx,
                confirm_rx,
            )
            .await;
        });
        // Wait for the confirmation request. The poll loop awaits (not a
        // blocking recv_timeout) so the spawned turn + mock tasks keep
        // running on the current-thread test runtime.
        let mut events = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut confirm: Option<ChatConfirm> = None;
        loop {
            if confirm.is_some() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no confirmation request: {events:?}"
            );
            match rx.try_recv() {
                Ok(event) => {
                    if let ChatEvent::ConfirmRequest(c) = &event {
                        confirm = Some(c.clone());
                    }
                    events.push(event);
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    panic!("events closed before a confirmation: {events:?}");
                }
                Err(mpsc::TryRecvError::Empty) => {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            }
        }
        let _ = confirm_tx.send(answer);
        // Let the turn finish, draining as it goes.
        loop {
            match rx.try_recv() {
                Ok(event) => {
                    if matches!(event, ChatEvent::Finished(_)) {
                        events.push(event);
                        break;
                    }
                    events.push(event);
                }
                Err(mpsc::TryRecvError::Disconnected) => break,
                Err(mpsc::TryRecvError::Empty) => {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            }
        }
        (events, handle)
    }

    #[tokio::test]
    async fn turn_risky_action_awaits_confirmation_and_no_keeps_it() {
        let dir = temp_data_dir();
        installation::create_installation(&dir, "Hub", "1.21.4", false).unwrap();
        let (catalog, _files) = test_catalog();
        let state = test_state(dir.clone(), catalog);

        let bodies = vec![
            tool_call_response("delete_installation", r#"{"name": "Hub"}"#, "call_del"),
            content_response("Understood — I left it in place."),
        ];
        let (events, handle) = run_with_confirmation(state, bodies, false).await;
        handle.await.unwrap();
        expect_finished(&events);

        // The confirmation prompt names the installation.
        let confirm = events
            .iter()
            .find_map(|e| match e {
                ChatEvent::ConfirmRequest(c) => Some(c.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(confirm.name, "delete_installation");
        assert!(
            confirm
                .summary
                .contains("delete installation 'Hub' (0 mods, 0 resource packs); it is kept"),
            "{}",
            confirm.summary
        );

        // The transcript: the confirm prompt, the cancel note, a
        // failed action card (it never ran) and the final answer.
        let transcript = event_msgs(&events);
        assert!(transcript.iter().any(|m| m.role == ChatRole::Confirm));
        assert!(transcript
            .iter()
            .any(|m| m.role == ChatRole::System && m.content.contains("Cancelled")));
        let card = transcript
            .iter()
            .find(|m| m.role == ChatRole::Action)
            .expect("the declined action card");
        assert!(!card.action.as_ref().unwrap().ok, "{transcript:?}");
        assert!(card.content.contains("declined"), "{}", card.content);

        // The installation still exists.
        assert!(installation::load_installation(&dir, "Hub").is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn turn_risky_action_yes_executes_it() {
        let dir = temp_data_dir();
        installation::create_installation(&dir, "Hub", "1.21.4", false).unwrap();
        let (catalog, _files) = test_catalog();
        let state = test_state(dir.clone(), catalog);

        let bodies = vec![
            tool_call_response("delete_installation", r#"{"name": "Hub"}"#, "call_del"),
            content_response("Deleted."),
        ];
        let (events, handle) = run_with_confirmation(state, bodies, true).await;
        handle.await.unwrap();
        expect_finished(&events);

        let transcript = event_msgs(&events);
        assert!(transcript
            .iter()
            .any(|m| m.role == ChatRole::System && m.content.contains("Confirmed")));
        let card = transcript
            .iter()
            .find(|m| m.role == ChatRole::Action)
            .unwrap();
        assert!(card.action.as_ref().unwrap().ok);
        assert_eq!(card.action.as_ref().unwrap().name, "delete_installation");
        assert!(
            card.content.contains("Deleted installation 'Hub'"),
            "{:?}",
            card.content
        );

        // The installation is gone.
        assert!(installation::load_installation(&dir, "Hub").is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn turn_client_error_shows_an_error_message() {
        let mock =
            MockLlm::start(500, r#"{"error": {"message": "boom: the model exploded"}}"#).await;
        let client = LlmClient::new(mock.base_url(), None, "test-model");
        let dir = temp_data_dir();
        let (catalog, _files) = test_catalog();
        let state = test_state(dir.clone(), catalog);

        let (tx, rx) = mpsc::channel();
        let (_confirm_tx, confirm_rx) = tokio::sync::mpsc::unbounded_channel();
        run_turn(client, state, Vec::new(), "hi".to_string(), tx, confirm_rx).await;

        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        expect_finished(&events);
        let transcript = event_msgs(&events);
        let err = transcript
            .iter()
            .find(|m| m.role == ChatRole::Error)
            .expect("an error message");
        assert!(err.content.contains("500"), "{:?}", err.content);
        assert!(err.content.contains("boom"), "{:?}", err.content);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn turn_history_is_replayed_into_the_request() {
        let dir = temp_data_dir();
        let (catalog, _files) = test_catalog();
        let state = test_state(dir.clone(), catalog);

        let history = vec![
            ChatMsg::user("hello"),
            ChatMsg::assistant("hi there"),
            ChatMsg::action("backup_all", "Backed up 0 installations.", true),
            ChatMsg::error("an earlier failure"),
        ];
        let bodies = vec![content_response("still here")];
        let (events, requests) = run_against_mock(state, history, "again", bodies).await;
        expect_finished(&events);

        let body = requests[0].body_json();
        let msgs = body["messages"].as_array().unwrap();
        // system + hello + hi there + (action as system note) + again
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(
            msgs[1],
            serde_json::json!({"role": "user", "content": "hello"})
        );
        assert_eq!(
            msgs[2],
            serde_json::json!({"role": "assistant", "content": "hi there"})
        );
        assert_eq!(msgs[3]["role"], "system");
        assert!(msgs[3]["content"].as_str().unwrap().contains("backup_all"));
        assert_eq!(msgs[4]["role"], "user");
        assert_eq!(msgs[4]["content"], "again");
        // The error message is never sent to the model.
        assert!(!msgs
            .iter()
            .any(|m| m["content"].as_str() == Some("an earlier failure")));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A long transcript is truncated to the most recent messages.
    #[tokio::test]
    async fn turn_history_is_truncated_to_recent_messages() {
        let dir = temp_data_dir();
        let (catalog, _files) = test_catalog();
        let state = test_state(dir.clone(), catalog);

        let history: Vec<ChatMsg> = (0..80)
            .map(|i| ChatMsg::user(format!("old message {i}")))
            .collect();
        let bodies = vec![content_response("ok")];
        let (_, requests) = run_against_mock(state, history, "new", bodies).await;
        let body = requests[0].body_json();
        let msgs = body["messages"].as_array().unwrap();
        // system + 60 recent + the new user message.
        assert_eq!(msgs.len(), 62, "system + {HISTORY_MESSAGE_LIMIT} + user");
        assert_eq!(msgs[1]["content"], "old message 20");
        assert_eq!(msgs[61]["content"], "new");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
