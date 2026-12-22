//! OpenAI-compatible chat completions client.
//!
//! Talks to any server exposing `POST {base_url}/chat/completions` in the
//! OpenAI shape: Ollama (`http://localhost:11434/v1`), LM Studio
//! (`http://localhost:1234/v1`), the llama.cpp HTTP server, vLLM, and the
//! like. The base URL, the optional API key and the model name come from
//! the Settings tab ([`Settings`] / `LlmSettings`, via
//! [`LlmClient::from_settings`]).
//!
//! # Tool calling
//!
//! A request may carry `tools` (functions described by JSON-Schema
//! parameters). When tools are present the request also sends
//! `tool_choice: "auto"`, and the reply may contain `tool_calls` whose
//! `arguments` is a JSON *string* (per the OpenAI API — parse it with
//! [`FunctionCall::arguments_json`]). When no tools are passed, the
//! `tools` / `tool_choice` fields are omitted from the request entirely,
//! so plain models without tool support work unchanged.
//!
//! # Non-streaming
//!
//! Every [`LlmClient::chat`] call waits for the complete response before
//! returning (with a 120 s default timeout, generous for slow local
//! generations). SSE streaming is intentionally not implemented yet —
//! one full answer per request is sufficient for the chat tab.
//!
//! # Errors
//!
//! Failures map to typed, user-facing messages ([`LlmError`]) that point
//! at what to fix in Settings: an unreachable server, a rejected API
//! key, an unknown model name, a timeout, or a malformed response.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::model::settings::Settings;

/// Default request timeout: local models on modest hardware can take a
/// while to generate a full answer, but a dead server must not hang the
/// chat forever either.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

/// Suffix appended to the configured base URL.
const CHAT_COMPLETIONS_PATH: &str = "chat/completions";

/// How much of an error response body to keep in an error for display.
const MAX_ERROR_BODY: usize = 500;
/// How much of a malformed response body to keep in an error for display.
const MAX_JSON_BODY: usize = 200;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Typed errors from the LLM client. Each variant's message is
/// user-facing: it says what went wrong and what to check in Settings.
#[derive(Debug, Error)]
pub enum LlmError {
    /// The server could not be reached at all (connection refused, DNS
    /// failure, ...). The underlying transport error is kept in the
    /// message so the toast's detail line and `app.log` show the full
    /// technical reason.
    #[error("LLM server not reachable at {url}: {source}")]
    Unreachable {
        url: String,
        #[source]
        source: reqwest::Error,
    },
    /// The server answered HTTP 401/403: the configured API key was
    /// rejected (or the server wants a key and none was configured).
    #[error("API key rejected by the LLM server at {url}")]
    Unauthorized { url: String },
    /// The server answered HTTP 404: usually the model name is wrong (or
    /// the base URL points at the wrong place).
    #[error("model '{model}' not found at {url} - check the model name")]
    ModelNotFound { url: String, model: String },
    /// The server did not answer within the request timeout.
    #[error("LLM server at {url} timed out after {timeout_secs}s")]
    Timeout { url: String, timeout_secs: u64 },
    /// The response was not valid JSON (or not the expected shape).
    #[error("invalid JSON in LLM response from {url}: {source} (body: {body})")]
    InvalidJson {
        url: String,
        #[source]
        source: serde_json::Error,
        /// Truncated excerpt of the raw response body — servers sometimes
        /// emit HTML error pages or plain-text errors instead of JSON.
        body: String,
    },
    /// The response JSON was valid but contained no choices.
    #[error("LLM response from {url} contained no choices")]
    EmptyResponse { url: String },
    /// Any other transport failure (proxy errors, TLS failures, ...).
    #[error("HTTP request to {url} failed: {source}")]
    Http {
        url: String,
        #[source]
        source: reqwest::Error,
    },
    /// Any other non-2xx status from the server.
    #[error("LLM server at {url} returned HTTP {status}: {detail}")]
    HttpStatus {
        url: String,
        status: u16,
        detail: String,
    },
}

// ---------------------------------------------------------------------------
// Wire types
// ---------------------------------------------------------------------------

/// Message roles in the OpenAI chat format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// The system prompt.
    System,
    /// The user.
    User,
    /// The model's own previous replies (and its tool calls).
    Assistant,
    /// The result of a tool call; must carry a `tool_call_id`.
    Tool,
}

/// A tool (function) call requested by the assistant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    /// The server-generated id of this call; echo it back in the
    /// [`Role::Tool`] result message.
    pub id: String,
    /// Position of the call within the assistant message (servers emit
    /// it; defaults to 0 when absent).
    #[serde(default)]
    pub index: u32,
    /// Always `"function"`. Servers that check the history (llama.cpp)
    /// refuse a tool call without it, and some leave it out of their reply.
    #[serde(rename = "type", default = "function_type")]
    pub kind: String,
    /// The function to call.
    pub function: FunctionCall,
}

/// The only tool call type the app offers.
fn function_type() -> String {
    "function".to_string()
}

/// The function part of a tool call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionCall {
    /// The function's name (must match one of the offered tools).
    pub name: String,
    /// JSON-encoded arguments, a *string* per the OpenAI API (e.g.
    /// `{"query": "sodium"}`). Some servers send an empty string for
    /// functions without parameters.
    pub arguments: String,
}

impl FunctionCall {
    /// Parse `arguments` into a JSON value. An empty/blank argument
    /// string yields [`serde_json::Value::Null`] rather than an error.
    pub fn arguments_json(&self) -> Result<serde_json::Value, serde_json::Error> {
        if self.arguments.trim().is_empty() {
            Ok(serde_json::Value::Null)
        } else {
            serde_json::from_str(&self.arguments)
        }
    }
}

/// One message of a chat conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    /// Plain-text content. For assistant messages that only carry
    /// `tool_calls` this is empty (some servers emit `content: null`
    /// there, and an empty string is the safe value to send back).
    pub content: String,
    /// Tool calls the assistant asked for (assistant messages only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    /// The [`ToolCall::id`] this message is the result of (tool messages
    /// only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl Message {
    /// A system-prompt message.
    pub fn system(content: impl Into<String>) -> Self {
        Self::new(Role::System, content)
    }

    /// A user message.
    pub fn user(content: impl Into<String>) -> Self {
        Self::new(Role::User, content)
    }

    /// An assistant reply (previous turn of the conversation).
    pub fn assistant(content: impl Into<String>) -> Self {
        Self::new(Role::Assistant, content)
    }

    /// The result of a tool call, fed back into the conversation.
    /// `content` is usually the tool's result as a JSON string or plain
    /// text.
    pub fn tool_result(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            tool_calls: None,
            tool_call_id: Some(tool_call_id.into()),
        }
    }

    fn new(role: Role, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            tool_calls: None,
            tool_call_id: None,
        }
    }
}

/// A function the model may call, sent in the request's `tools` array.
#[derive(Debug, Clone, PartialEq)]
pub struct Tool {
    pub name: String,
    pub description: String,
    /// JSON Schema describing the function's parameters, e.g.
    /// `{"type": "object", "properties": {"query": {"type": "string"}}}`.
    pub parameters: serde_json::Value,
}

impl Tool {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        parameters: serde_json::Value,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            parameters,
        }
    }
}

/// Token accounting, when the server reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub prompt_tokens: Option<u64>,
    #[serde(default)]
    pub completion_tokens: Option<u64>,
    #[serde(default)]
    pub total_tokens: Option<u64>,
}

/// The outcome of a single chat completion.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatResult {
    /// The assistant's reply: text content and/or requested tool calls
    /// (never both in practice, but the type allows it).
    pub message: Message,
    /// Why the model stopped, when the server reports it (`"stop"`,
    /// `"tool_calls"`, `"length"`, ...).
    pub finish_reason: Option<String>,
    /// Token accounting, when the server reports it.
    pub usage: Option<Usage>,
}

impl ChatResult {
    /// `true` when the model wants to call at least one tool.
    pub fn has_tool_calls(&self) -> bool {
        self.message
            .tool_calls
            .as_ref()
            .is_some_and(|calls| !calls.is_empty())
    }
}

// Request wire shape (private: kept separate from the public API types so
// the public side can evolve without breaking the request format).

#[derive(Serialize)]
struct ChatCompletionsRequest<'a> {
    model: &'a str,
    messages: Vec<Message>,
    /// Omitted entirely when `None`, so plain (tool-less) servers never
    /// see the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<ToolWire<'a>>>,
    /// Sent as `"auto"` whenever tools are offered.
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<&'a str>,
}

#[derive(Serialize)]
struct ToolWire<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    function: FunctionWire<'a>,
}

#[derive(Serialize)]
struct FunctionWire<'a> {
    name: &'a str,
    description: &'a str,
    parameters: &'a serde_json::Value,
}

// Response wire shape.

#[derive(Deserialize)]
struct ChatCompletionsResponse {
    choices: Vec<Choice>,
    #[serde(default)]
    usage: Option<Usage>,
}

#[derive(Deserialize)]
struct Choice {
    message: ResponseMessage,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct ResponseMessage {
    /// Servers may emit `null` content for tool-call-only replies.
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<ResponseToolCall>>,
}

#[derive(Deserialize)]
struct ResponseToolCall {
    id: String,
    #[serde(default)]
    index: Option<u32>,
    function: FunctionCall,
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// An OpenAI-compatible chat completions client.
///
/// Cheap to clone (the HTTP pool is shared); all fields are immutable
/// after construction.
#[derive(Clone)]
pub struct LlmClient {
    http: reqwest::Client,
    /// The configured base URL, trimmed and without a trailing slash.
    base_url: String,
    api_key: Option<String>,
    model: String,
    timeout: Duration,
}

impl std::fmt::Debug for LlmClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlmClient")
            .field("base_url", &self.base_url)
            .field("api_key_set", &self.api_key.is_some())
            .field("model", &self.model)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl LlmClient {
    /// Create a client for `base_url` (e.g. `http://localhost:11434/v1`;
    /// a trailing `/` is tolerated). `api_key` is optional — local Ollama
    /// needs none; a blank key is treated as absent.
    pub fn new(
        base_url: impl Into<String>,
        api_key: Option<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            http: default_http_client(),
            base_url: normalize_base_url(base_url.into()),
            api_key: api_key
                .map(|key| key.trim().to_string())
                .filter(|key| !key.is_empty()),
            model: model.into(),
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// Build a client from the app settings (the Settings tab values:
    /// `llm.base_url`, `llm.api_key`, `llm.model`).
    pub fn from_settings(settings: &Settings) -> Self {
        let llm = &settings.llm;
        Self::new(&llm.base_url, llm.api_key.clone(), &llm.model)
    }

    /// Override the per-request timeout (mainly for tests; the default is
    /// [`DEFAULT_TIMEOUT`]).
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// The configured API key, if any.
    pub fn api_key(&self) -> Option<&str> {
        self.api_key.as_deref()
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Whether a server answers at the base URL at all (any HTTP reply
    /// counts, even an error: something is listening). Asks
    /// `{base_url}/models` and gives up after `timeout`.
    pub async fn is_reachable(&self, timeout: Duration) -> bool {
        let url = format!("{}/models", self.base_url);
        let mut request = self.http.get(&url).timeout(timeout);
        if let Some(key) = &self.api_key {
            request = request.bearer_auth(key);
        }
        request.send().await.is_ok()
    }

    /// The full URL [`chat`](Self::chat) posts to.
    pub fn chat_url(&self) -> String {
        format!("{}/{CHAT_COMPLETIONS_PATH}", self.base_url)
    }

    /// Run one chat completion.
    ///
    /// `messages` is the whole conversation so far (system prompt first,
    /// then user/assistant turns, including any tool results). `tools` is
    /// optional: when `Some` (and non-empty) the request carries the
    /// `tools` array plus `tool_choice: "auto"`, and the reply may contain
    /// `tool_calls`; when `None` the fields are omitted, which is what
    /// plain (tool-less) models expect.
    ///
    /// The call blocks until the full response arrives or the request
    /// timeout ([`DEFAULT_TIMEOUT`] unless overridden) elapses.
    pub async fn chat(
        &self,
        messages: Vec<Message>,
        tools: Option<Vec<Tool>>,
    ) -> Result<ChatResult, LlmError> {
        let url = self.chat_url();

        let tools_wire: Option<Vec<ToolWire>> = match &tools {
            Some(tools) if !tools.is_empty() => Some(
                tools
                    .iter()
                    .map(|tool| ToolWire {
                        kind: "function",
                        function: FunctionWire {
                            name: &tool.name,
                            description: &tool.description,
                            parameters: &tool.parameters,
                        },
                    })
                    .collect(),
            ),
            _ => None,
        };
        let tool_choice = tools_wire.is_some().then_some("auto");
        let request = ChatCompletionsRequest {
            model: &self.model,
            messages,
            tools: tools_wire,
            tool_choice,
        };

        let mut http_request = self.http.post(&url).timeout(self.timeout).json(&request);
        if let Some(key) = &self.api_key {
            http_request =
                http_request.header(reqwest::header::AUTHORIZATION, format!("Bearer {key}"));
        }

        tracing::debug!(
            url,
            model = %self.model,
            messages = request.messages.len(),
            tools = request.tools.as_ref().map(|t| t.len()).unwrap_or(0),
            api_key_set = self.api_key.is_some(),
            "POST {url} (chat completion)"
        );
        let response = match http_request.send().await {
            Ok(response) => {
                tracing::debug!(url, status = %response.status(), "LLM response");
                response
            }
            Err(err) if err.is_timeout() => {
                tracing::error!(
                    url,
                    timeout_secs = self.timeout.as_secs(),
                    "LLM request timed out"
                );
                return Err(LlmError::Timeout {
                    url,
                    timeout_secs: self.timeout.as_secs(),
                });
            }
            Err(err) if err.is_connect() => {
                tracing::error!(url, error = %err, "LLM server unreachable");
                return Err(LlmError::Unreachable { url, source: err });
            }
            Err(err) => {
                tracing::error!(url, error = %err, "LLM request failed");
                return Err(LlmError::Http { url, source: err });
            }
        };

        let status = response.status();
        let body = match response.text().await {
            Ok(body) => body,
            Err(err) => {
                tracing::error!(url, error = %err, "failed to read LLM response body");
                return Err(LlmError::Http { url, source: err });
            }
        };

        if !status.is_success() {
            tracing::error!(url, %status, "LLM request returned an error status");
            return Err(match status.as_u16() {
                401 | 403 => LlmError::Unauthorized { url },
                404 => LlmError::ModelNotFound {
                    url,
                    model: self.model.clone(),
                },
                other => LlmError::HttpStatus {
                    url,
                    status: other,
                    detail: truncate(&body, MAX_ERROR_BODY),
                },
            });
        }

        let parsed: ChatCompletionsResponse = match serde_json::from_str(&body) {
            Ok(parsed) => parsed,
            Err(err) => {
                return Err(LlmError::InvalidJson {
                    url,
                    source: err,
                    body: truncate(&body, MAX_JSON_BODY),
                })
            }
        };

        let choice = parsed
            .choices
            .into_iter()
            .next()
            .ok_or(LlmError::EmptyResponse { url })?;

        Ok(ChatResult {
            message: Message {
                role: Role::Assistant,
                content: choice.message.content.unwrap_or_default(),
                tool_calls: choice.message.tool_calls.and_then(normalize_tool_calls),
                tool_call_id: None,
            },
            finish_reason: choice.finish_reason,
            usage: parsed.usage,
        })
    }
}

/// Normalize a response's raw tool calls to the public type (an empty
/// list is `None`, so `has_tool_calls` is the single check).
fn normalize_tool_calls(raw: Vec<ResponseToolCall>) -> Option<Vec<ToolCall>> {
    if raw.is_empty() {
        return None;
    }
    Some(
        raw.into_iter()
            .map(|tc| ToolCall {
                id: tc.id,
                index: tc.index.unwrap_or(0),
                kind: function_type(),
                function: tc.function,
            })
            .collect(),
    )
}

/// Trim the base URL and strip trailing slashes so
/// `{base_url}/chat/completions` never gets a double slash.
fn normalize_base_url(base_url: String) -> String {
    let trimmed = base_url.trim().to_string();
    trimmed.trim_end_matches('/').to_string()
}

/// Truncate `text` to at most `max` characters (never splitting a UTF-8
/// character), marking the cut with an ellipsis.
fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max).collect();
    format!("{head}…")
}

fn default_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(concat!("mc-manager/", env!("CARGO_PKG_VERSION")))
        // Fail fast on an unreachable server instead of waiting for the
        // full request timeout.
        .connect_timeout(Duration::from_secs(10))
        .build()
        .expect("reqwest client builder should succeed with default configuration")
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::mock::MockLlm;
    use std::time::Duration;

    // -- pure helpers -------------------------------------------------------

    #[test]
    fn base_url_is_normalized_and_url_built() {
        let client = LlmClient::new("http://localhost:11434/v1", None, "llama3.1");
        assert_eq!(client.base_url(), "http://localhost:11434/v1");
        assert_eq!(
            client.chat_url(),
            "http://localhost:11434/v1/chat/completions"
        );

        // Trailing slashes (one or many) and surrounding whitespace are
        // tolerated.
        let client = LlmClient::new("  http://10.0.0.5:1234/v1/  ", None, "m");
        assert_eq!(client.base_url(), "http://10.0.0.5:1234/v1");
        let client = LlmClient::new("http://10.0.0.5:1234///", None, "m");
        assert_eq!(client.chat_url(), "http://10.0.0.5:1234/chat/completions");

        assert_eq!(client.model(), "m");
        assert_eq!(client.timeout(), DEFAULT_TIMEOUT);
        assert_eq!(DEFAULT_TIMEOUT, Duration::from_secs(120));
    }

    #[test]
    fn api_key_is_trimmed_and_blank_becomes_none() {
        let client = LlmClient::new("http://x/v1", Some("  secret  ".to_string()), "m");
        assert_eq!(client.api_key(), Some("secret"));
        let client = LlmClient::new("http://x/v1", Some("   ".to_string()), "m");
        assert_eq!(client.api_key(), None);
        let client = LlmClient::new("http://x/v1", None, "m");
        assert_eq!(client.api_key(), None);
    }

    #[test]
    fn from_settings_reads_the_llm_section() {
        use crate::model::settings::{Settings, DEFAULT_LLM_BASE_URL, DEFAULT_LLM_MODEL};

        let mut settings = Settings::default();
        settings.llm.base_url = "http://192.168.1.20:1234/v1".to_string();
        settings.llm.api_key = Some("sk-test".to_string());
        settings.llm.model = "qwen2.5:14b".to_string();
        let client = LlmClient::from_settings(&settings);
        assert_eq!(client.base_url(), "http://192.168.1.20:1234/v1");
        assert_eq!(client.api_key(), Some("sk-test"));
        assert_eq!(client.model(), "qwen2.5:14b");

        // Defaults flow through as well.
        let client = LlmClient::from_settings(&Settings::default());
        assert_eq!(client.base_url(), DEFAULT_LLM_BASE_URL);
        assert_eq!(client.model(), DEFAULT_LLM_MODEL);
        assert_eq!(client.api_key(), None);
    }

    #[test]
    fn with_timeout_overrides_the_default() {
        let client = LlmClient::new("http://x/v1", None, "m").with_timeout(Duration::from_secs(5));
        assert_eq!(client.timeout(), Duration::from_secs(5));
    }

    #[test]
    fn message_constructors_and_wire_shape() {
        let messages = vec![
            Message::system("You are helpful."),
            Message::user("hi"),
            Message::assistant("Sure, let me look that up."),
            Message::tool_result("call_1", "{\"result\": 42}"),
        ];
        let json = serde_json::to_value(&messages).unwrap();

        // Plain messages carry only role + content (no optional fields).
        assert_eq!(
            json[0],
            serde_json::json!({"role": "system", "content": "You are helpful."})
        );
        assert_eq!(
            json[1],
            serde_json::json!({"role": "user", "content": "hi"})
        );
        assert_eq!(
            json[2],
            serde_json::json!({"role": "assistant", "content": "Sure, let me look that up."})
        );
        assert_eq!(
            json[3],
            serde_json::json!({
                "role": "tool",
                "content": "{\"result\": 42}",
                "tool_call_id": "call_1"
            })
        );

        // An assistant message with tool calls serializes them.
        let with_calls = Message {
            role: Role::Assistant,
            content: String::new(),
            tool_calls: Some(vec![ToolCall {
                id: "call_9".to_string(),
                index: 0,
                kind: function_type(),
                function: FunctionCall {
                    name: "search_mods".to_string(),
                    arguments: r#"{"query": "sodium"}"#.to_string(),
                },
            }]),
            tool_call_id: None,
        };
        let value = serde_json::to_value(&with_calls).unwrap();
        assert_eq!(value["role"], "assistant");
        assert_eq!(value["content"], "");
        assert_eq!(value["tool_calls"][0]["id"], "call_9");
        assert_eq!(value["tool_calls"][0]["type"], "function");
        assert_eq!(value["tool_calls"][0]["function"]["name"], "search_mods");
        assert!(value.get("tool_call_id").is_none());
    }

    #[test]
    fn function_call_arguments_json_parses() {
        let call = FunctionCall {
            name: "f".to_string(),
            arguments: r#"{"limit": 3}"#.to_string(),
        };
        assert_eq!(call.arguments_json().unwrap()["limit"], 3);

        // Empty (or blank) arguments are a legal "no arguments" call.
        assert_eq!(
            FunctionCall {
                name: "f".to_string(),
                arguments: String::new(),
            }
            .arguments_json()
            .unwrap(),
            serde_json::Value::Null
        );

        // Garbage is a real error.
        assert!(FunctionCall {
            name: "f".to_string(),
            arguments: "not json".to_string(),
        }
        .arguments_json()
        .is_err());
    }

    #[test]
    fn chat_result_has_tool_calls() {
        let plain = ChatResult {
            message: Message::assistant("no tools here"),
            finish_reason: Some("stop".to_string()),
            usage: None,
        };
        assert!(!plain.has_tool_calls());

        let calls = ChatResult {
            message: Message {
                role: Role::Assistant,
                content: String::new(),
                tool_calls: Some(vec![ToolCall {
                    id: "c".to_string(),
                    index: 0,
                    kind: function_type(),
                    function: FunctionCall {
                        name: "f".to_string(),
                        arguments: String::new(),
                    },
                }]),
                tool_call_id: None,
            },
            finish_reason: Some("tool_calls".to_string()),
            usage: None,
        };
        assert!(calls.has_tool_calls());
    }

    // -- mock LLM server ------------------------------------------------------
    //
    // The mock LLM server itself lives in [`crate::llm::mock`] (shared with
    // the unit tests and the `tests/` integration tests); it answers every
    // request with one fixed status + body and captures each request
    // (method, path, headers, body) for assertions.

    fn success_body() -> &'static str {
        r#"{
            "id": "chatcmpl-123",
            "object": "chat.completion",
            "created": 1700000000,
            "model": "test-model",
            "choices": [
                {
                    "index": 0,
                    "message": { "role": "assistant", "content": "Hello from the mock LLM." },
                    "finish_reason": "stop"
                }
            ],
            "usage": { "prompt_tokens": 11, "completion_tokens": 7, "total_tokens": 18 }
        }"#
    }

    fn tool_call_body() -> &'static str {
        r#"{
            "id": "chatcmpl-456",
            "model": "test-model",
            "choices": [
                {
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [
                            {
                                "id": "call_abc123",
                                "type": "function",
                                "index": 0,
                                "function": {
                                    "name": "search_mods",
                                    "arguments": "{\"query\": \"sodium\", \"limit\": 3}"
                                }
                            }
                        ]
                    },
                    "finish_reason": "tool_calls"
                }
            ],
            "usage": { "prompt_tokens": 42, "completion_tokens": 12, "total_tokens": 54 }
        }"#
    }

    // -- end-to-end against the mock server ----------------------------------

    #[tokio::test]
    async fn success_with_content() {
        let mut mock = MockLlm::start(200, success_body()).await;
        let client = LlmClient::new(mock.base_url(), None, "test-model");

        let result = client
            .chat(
                vec![
                    Message::system("You are a Minecraft helper."),
                    Message::user("Say hello."),
                ],
                None,
            )
            .await
            .unwrap();

        // The response is parsed, with usage and finish reason.
        assert_eq!(result.message.role, Role::Assistant);
        assert_eq!(result.message.content, "Hello from the mock LLM.");
        assert!(!result.has_tool_calls());
        assert_eq!(result.finish_reason.as_deref(), Some("stop"));
        assert_eq!(
            result.usage,
            Some(Usage {
                prompt_tokens: Some(11),
                completion_tokens: Some(7),
                total_tokens: Some(18),
            })
        );

        // The request was a POST to the chat/completions endpoint with the
        // model and messages, and NO tools / tool_choice / auth header.
        let captured = mock.next_request().await;
        assert_eq!(captured.method, "POST");
        assert_eq!(captured.path, "/v1/chat/completions");
        assert!(captured.header("authorization").is_none());
        let request: serde_json::Value = serde_json::from_str(&captured.body).unwrap();
        assert_eq!(request["model"], "test-model");
        let messages = request["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[1]["content"], "Say hello.");
        assert!(request.get("tools").is_none(), "tools must be omitted");
        assert!(
            request.get("tool_choice").is_none(),
            "tool_choice must be omitted"
        );
    }

    #[tokio::test]
    async fn api_key_is_sent_as_bearer_header() {
        let mut mock = MockLlm::start(200, success_body()).await;
        let client = LlmClient::new(
            mock.base_url(),
            Some("secret-key".to_string()),
            "test-model",
        );

        client.chat(vec![Message::user("hi")], None).await.unwrap();

        let captured = mock.next_request().await;
        assert_eq!(
            captured.header("authorization"),
            Some("Bearer secret-key".to_string())
        );
    }

    #[tokio::test]
    async fn success_with_tool_call() {
        let mut mock = MockLlm::start(200, tool_call_body()).await;
        let client = LlmClient::new(mock.base_url(), None, "test-model");

        let result = client
            .chat(
                vec![Message::user("Find the sodium mod")],
                Some(vec![Tool::new(
                    "search_mods",
                    "Search the mod catalog",
                    serde_json::json!({
                        "type": "object",
                        "properties": {
                            "query": { "type": "string" },
                            "limit": { "type": "integer" }
                        },
                        "required": ["query"]
                    }),
                )]),
            )
            .await
            .unwrap();

        // The tool call is parsed (arguments stay a JSON string, plus a
        // convenience parser).
        assert!(result.has_tool_calls());
        assert_eq!(result.message.content, "", "null content becomes empty");
        assert_eq!(result.finish_reason.as_deref(), Some("tool_calls"));
        let calls = result.message.tool_calls.as_ref().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_abc123");
        assert_eq!(calls[0].function.name, "search_mods");
        assert_eq!(
            calls[0].function.arguments_json().unwrap()["query"],
            "sodium"
        );
        assert_eq!(calls[0].function.arguments_json().unwrap()["limit"], 3);

        // The request carried the tools array (function shape) and
        // tool_choice "auto".
        let captured = mock.next_request().await;
        let request: serde_json::Value = serde_json::from_str(&captured.body).unwrap();
        assert_eq!(request["tool_choice"], "auto");
        let tools = request["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["type"], "function");
        assert_eq!(tools[0]["function"]["name"], "search_mods");
        assert_eq!(
            tools[0]["function"]["description"],
            "Search the mod catalog"
        );
        assert_eq!(tools[0]["function"]["parameters"]["type"], "object");
        assert_eq!(tools[0]["function"]["parameters"]["required"][0], "query");
    }

    #[tokio::test]
    async fn plain_and_empty_tool_lists_omit_tools_from_request() {
        let mut mock = MockLlm::start(200, success_body()).await;
        let client = LlmClient::new(mock.base_url(), None, "test-model");

        // None → omitted.
        client.chat(vec![Message::user("hi")], None).await.unwrap();
        let captured = mock.next_request().await;
        let request: serde_json::Value = serde_json::from_str(&captured.body).unwrap();
        assert!(request.get("tools").is_none());
        assert!(request.get("tool_choice").is_none());

        // Some(empty) → also omitted (nothing to offer).
        client
            .chat(vec![Message::user("hi")], Some(Vec::new()))
            .await
            .unwrap();
        let captured = mock.next_request().await;
        let request: serde_json::Value = serde_json::from_str(&captured.body).unwrap();
        assert!(request.get("tools").is_none());
        assert!(request.get("tool_choice").is_none());
    }

    #[tokio::test]
    async fn history_with_tool_results_is_serialized() {
        let mut mock = MockLlm::start(200, success_body()).await;
        let client = LlmClient::new(mock.base_url(), None, "test-model");

        // A conversation where the model already made one tool call and
        // got the result: the full history goes over the wire verbatim.
        let assistant_with_call = Message {
            role: Role::Assistant,
            content: String::new(),
            tool_calls: Some(vec![ToolCall {
                id: "call_prev".to_string(),
                index: 0,
                kind: function_type(),
                function: FunctionCall {
                    name: "search_mods".to_string(),
                    arguments: r#"{"query": "sodium"}"#.to_string(),
                },
            }]),
            tool_call_id: None,
        };
        client
            .chat(
                vec![
                    Message::user("Find sodium"),
                    assistant_with_call.clone(),
                    Message::tool_result("call_prev", "found 3 versions"),
                ],
                None,
            )
            .await
            .unwrap();

        let captured = mock.next_request().await;
        let request: serde_json::Value = serde_json::from_str(&captured.body).unwrap();
        let messages = request["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["tool_calls"][0]["id"], "call_prev");
        // llama.cpp answers HTTP 500 "Missing tool call type" without it.
        assert_eq!(messages[1]["tool_calls"][0]["type"], "function");
        assert_eq!(messages[2]["role"], "tool");
        assert_eq!(messages[2]["tool_call_id"], "call_prev");
        assert_eq!(messages[2]["content"], "found 3 versions");
        let _ = assistant_with_call; // (clone above used for the vec)
    }

    #[tokio::test]
    async fn http_401_maps_to_unauthorized() {
        let mock = MockLlm::start(
            401,
            r#"{"error": {"message": "Invalid API key", "type": "authentication_error"}}"#,
        )
        .await;
        let client = LlmClient::new(mock.base_url(), Some("bad-key".to_string()), "test-model");

        let err = client
            .chat(vec![Message::user("hi")], None)
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("API key rejected"),
            "unexpected message: {message}"
        );
        assert!(message.contains("v1"), "unexpected message: {message}");
        assert!(matches!(err, LlmError::Unauthorized { .. }));
    }

    #[tokio::test]
    async fn http_404_maps_to_model_not_found() {
        let mock = MockLlm::start(
            404,
            r#"{"error": {"message": "model not found", "type": "model_not_found"}}"#,
        )
        .await;
        let client = LlmClient::new(mock.base_url(), None, "definitely-not-a-model");

        let err = client
            .chat(vec![Message::user("hi")], None)
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("not found"),
            "unexpected message: {message}"
        );
        assert!(
            message.contains("definitely-not-a-model"),
            "unexpected message: {message}"
        );
        assert!(
            message.contains("check the model name"),
            "unexpected message: {message}"
        );
        assert!(matches!(
            err,
            LlmError::ModelNotFound {
                ref model,
                ..
            } if model == "definitely-not-a-model"
        ));
    }

    #[tokio::test]
    async fn malformed_json_maps_to_invalid_json() {
        let mock = MockLlm::start(200, "this is { not valid json").await;
        let client = LlmClient::new(mock.base_url(), None, "test-model");

        let err = client
            .chat(vec![Message::user("hi")], None)
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("invalid JSON"),
            "unexpected message: {message}"
        );
        assert!(
            message.contains("not valid json"),
            "body excerpt kept: {message}"
        );
        assert!(matches!(err, LlmError::InvalidJson { .. }));
    }

    #[tokio::test]
    async fn empty_choices_maps_to_empty_response() {
        let mock = MockLlm::start(200, r#"{"choices": []}"#).await;
        let client = LlmClient::new(mock.base_url(), None, "test-model");

        let err = client
            .chat(vec![Message::user("hi")], None)
            .await
            .unwrap_err();
        assert!(matches!(err, LlmError::EmptyResponse { .. }));
        assert!(err.to_string().contains("no choices"));
    }

    #[tokio::test]
    async fn other_http_errors_keep_the_status_and_body() {
        let mock =
            MockLlm::start(500, r#"{"error": {"message": "boom: the model exploded"}}"#).await;
        let client = LlmClient::new(mock.base_url(), None, "test-model");

        let err = client
            .chat(vec![Message::user("hi")], None)
            .await
            .unwrap_err();
        assert!(matches!(err, LlmError::HttpStatus { status: 500, .. }));
        let message = err.to_string();
        assert!(message.contains("500"), "unexpected message: {message}");
        assert!(message.contains("boom"), "body kept: {message}");
    }

    #[tokio::test]
    async fn unreachable_server_maps_to_not_reachable() {
        // Bind a listener just to get a free port, then close it:
        // connecting to it is refused.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let client = LlmClient::new(format!("http://{addr}/v1"), None, "test-model");
        let err = client
            .chat(vec![Message::user("hi")], None)
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("LLM server not reachable at"),
            "unexpected message: {message}"
        );
        assert!(
            message.contains(&addr.to_string()),
            "unexpected message: {message}"
        );
        assert!(matches!(err, LlmError::Unreachable { .. }));
    }

    #[tokio::test]
    async fn reachability_needs_only_an_answer() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            }
        });
        let up = LlmClient::new(format!("http://{addr}/v1"), None, "m");
        assert!(up.is_reachable(Duration::from_secs(5)).await);

        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gone = closed.local_addr().unwrap();
        drop(closed);
        let down = LlmClient::new(format!("http://{gone}/v1"), None, "m");
        assert!(!down.is_reachable(Duration::from_secs(5)).await);
    }

    #[tokio::test]
    async fn no_answer_within_timeout_maps_to_timeout() {
        // The server accepts and reads the request but never answers; the
        // client must give up after its (short, test) timeout.
        let mock = MockLlm::start_silent().await;
        let client = LlmClient::new(mock.base_url(), None, "test-model")
            .with_timeout(Duration::from_millis(300));

        let started = std::time::Instant::now();
        let err = client
            .chat(vec![Message::user("hi")], None)
            .await
            .unwrap_err();
        let elapsed = started.elapsed();

        let message = err.to_string();
        assert!(
            message.contains("timed out"),
            "unexpected message: {message}"
        );
        assert!(matches!(err, LlmError::Timeout { .. }));
        assert!(
            elapsed < Duration::from_secs(20),
            "took too long: {elapsed:?}"
        );
    }

    // -- small pure helpers ---------------------------------------------------

    #[test]
    fn truncate_keeps_character_boundaries() {
        assert_eq!(truncate("short", 10), "short");
        let cut = truncate("héllo wörld", 5);
        assert_eq!(cut, "héllo…");
        assert!(cut.chars().count() <= 6);
    }
}
