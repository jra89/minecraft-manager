//! LLM chat: an OpenAI-compatible client for the chat tab.
//!
//! The chat tab talks to a local LLM server configured on the Settings
//! tab (`llm.base_url`, optional `llm.api_key`, `llm.model`). The client
//! is deliberately server-agnostic: anything exposing an OpenAI-shaped
//! `POST {base_url}/chat/completions` works — Ollama's `/v1`, LM Studio,
//! the llama.cpp HTTP server, vLLM, ...
//!
//! This module holds the typed client ([`LlmClient`]), the chat
//! transcript message model ([`ChatMsg`] / [`ChatRole`]) and the turn
//! orchestration (tool loop, JSON fallback, confirmation gate) in
//! [`chat`], the action registry + dispatcher ([`tools`]) that let the
//! model drive the app (every operation as a typed [`AppAction`] with a
//! JSON schema, executed through the same core services the UI uses),
//! the built-in assistant that downloads and runs a small local model
//! ([`local`]), and the test-only mock LLM server ([`mock`]).

pub mod chat;
pub mod client;
pub mod local;
pub mod mock;
pub mod tools;

pub use chat::{
    confirm_summary, extract_json_action, run_chat_turn, run_turn, strip_json_action_blocks,
    system_prompt, transcript_to_messages, ActionSummary, ChatBackend, ChatConfirm, ChatEvent,
    ChatMsg, ChatRole, MAX_TOOL_ROUNDS,
};
pub use client::{
    ChatResult, FunctionCall, LlmClient, LlmError, Message, Role, Tool, ToolCall, Usage,
    DEFAULT_TIMEOUT,
};
pub use tools::{execute, ActionError, ActionResult, ActionState, AppAction, FileFetcher};
