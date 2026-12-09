//! # harness-mcp
//!
//! The **Model Context Protocol client bridge**: external MCP servers are declared in the
//! harness database (`mcp-servers.yml`, through [`harness_database`]), and the tools they
//! publish become **first-class native tools** in the harness's own registry under
//! `mcp__<serverName>__<toolName>`.
//!
//! ```text
//!   mcp-servers.yml ──declare──► McpRuntime ──spawn/dial──► MCP server (stdio | http)
//!         ▲                          │                            │
//!         │ the MCP tab edits it     │ registers native tools     │ initialize · tools/list
//!   harness-httpd /api/mcp           ▼                            ▼
//!                              ToolRuntime ◄──── mcp__github__search ──── tools/call
//! ```
//!
//! The model never sees a handshake: it calls `mcp__github__search` like any other tool, and
//! the bridge maps that back to the server's raw `search` for the wire. Three scope decisions
//! are deliberate (spec: "Core Architectural Principles & Scope Boundaries"):
//!
//! * **Tools only.** Resources and prompts are not bridged — they would pollute the context
//!   window and invite unvetted instruction injection. A server asking the client for
//!   something (`sampling/createMessage`, `roots/list`) is refused with a JSON-RPC error.
//! * **Deterministic namespacing.** Two servers may both publish `search`; the prefix is what
//!   keeps them apart, and a name that would exceed the 64-character provider ceiling is
//!   shortened with a 12-character identity hash ([`naming`]).
//! * **A scrubbed environment.** A `stdio` server inherits a five-variable baseline, never the
//!   harness's ambient secrets ([`transport::stdio`]).
//!
//! Everything that configures the bridge is an operator setting: the declarations live in the
//! database, and the runtime only ever reads them.

pub mod config;
pub mod error;
pub mod naming;
pub mod protocol;
pub mod runtime;
pub mod server;
pub mod transport;

#[cfg(test)]
mod tests;

pub use config::{duplicate_issues, validate, McpConfigError, ReconnectPolicy, ServerIssue, ServerSpec, Transport};
pub use error::McpError;
pub use naming::{public_tool_name, server_of, TOOL_PREFIX};
pub use protocol::{normalize_content, NormalizeOptions};
pub use runtime::{McpRuntime, McpView, ServerView};
pub use server::{BridgeToolView, FirstOutcome, McpServer, McpToolSink, ServerState, ServerStatus, VisionResolver};
pub use transport::{http::HttpTransport, stdio::StdioTransport, Connection};
