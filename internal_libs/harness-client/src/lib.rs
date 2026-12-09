//! # harness-client
//!
//! A small library that talks to an [OpenAI](https://openai.com/) compatible
//! agent service **and** hosts the tools the harness exposes to that agent.
//!
//! It is used only by the `handyman-harness` application (and its system-test
//! binary), never by the frontend. It has two halves:
//!
//! - **[`client`] — the transport.** [`OpenAiClient`] connects to the agent
//!   (configured with [`config::ClientConfig`]) and runs the OpenAI
//!   tool-calling loop — non-streaming ([`client::OpenAiClient::chat_completion`])
//!   or Server-Sent-Events streamed ([`client::OpenAiClient::stream_completion`],
//!   yielding [`stream::StreamChunk`]s). It drives the loop: send messages → the
//!   agent returns tool calls → execute the registered tools → send the results
//!   back → repeat until the agent replies with plain text.
//! - **[`tools`] — the registry.** A [`tools::Tool`] bundles a name, description,
//!   a JSON-schema argument definition, and a handler that runs the real work.
//!   Each tool declares [`tools::ToolOptions`] controlling how the client may
//!   run it: **timeouts**, **cancellation**, **background** execution, and
//!   **parallel** execution. The read-file tool is the first concrete example.
//!
//! ```mermaid
//! flowchart LR
//!   H["handyman-harness"] -->|register tools| C["OpenAiClient"]
//!   C -->|POST /v1/chat/completions| A["agent (OpenAI-compatible)"]
//!   C -->|execute tool call| T["read_file (harness-filesystem-tools)"]
//!   C -->|send tool result| A
//! ```
//!
//! ## Crates in the workspace
//!
//! - `harness-client` — this library (transport + tool registry).
//! - `harness-filesystem-tools` — concrete filesystem tools (e.g. `read_file`)
//!   that build [`tools::Tool`]s for `harness-client`.
//! - `handyman-harness` — the application that wires the two together from its
//!   config, and serves the frontend.

pub mod api;
pub mod arguments;
pub mod client;
pub mod config;
pub mod retry;
pub mod stream;
pub mod tools;

pub use arguments::{
    classify_arguments, is_valid_object, normalize_messages, normalize_tool_calls, pair_tool_calls,
    repair_tool_call_arguments, sanitize_tool_call_arguments, unrepairable_arguments_error, ArgumentsOutcome,
    EMPTY_ARGUMENTS, REPAIRED_ARGUMENTS_NOTICE, UNFINISHED_TOOL_RESULT,
};
pub use client::{ClientError, OpenAiClient};
pub use config::ClientConfig;
pub use retry::{
    retry_request, RetrySchedule, RETRY_DELAYS_SECS, RETRY_INTERVAL_SECS,
};
pub use stream::{CompletionStream, StreamChunk};
pub use tools::{Tool, ToolError, ToolOptions, ToolRegistry, ToolResult, ToolWire};

// Re-export the configuration reader so callers initialize config through
// `harness-client` without depending on `harness-config` directly.
pub use harness_config::{Config, ConfigArgs, ConfigError};

/// Initialize the harness configuration reader from the application's parsed
/// command-line arguments (`harness-config` parses them with `clap` and resolves
/// each value as arg → `RDH_*` env var → config.yml).
///
/// The returned [`Config`] reader is then injected into the libraries that need
/// it (e.g. `harness-httpd` for the front-end bind settings). The config file is
/// read-only and is never written back.
pub fn init_config(args: ConfigArgs) -> Result<Config, ConfigError> {
    Config::from_args(args)
}
