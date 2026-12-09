//! The MCP bridge's error taxonomy.
//!
//! Two audiences, like every other crates' errors here: the *model* reads a tool failure and
//! has to be able to act on it (retry, use another tool, tell the user), and the *operator*
//! reads the MCP tab's status and has to know which server and which phase failed.

use std::time::Duration;

use crate::config::McpConfigError;
use crate::protocol::RpcError;

/// What can go wrong while declaring, connecting to, or calling an MCP server.
#[derive(Debug, Clone, PartialEq)]
pub enum McpError {
    /// The declaration is unusable (the tab shows the field to fix).
    Config {
        /// The entry's id, when it had one.
        id: String,
        /// What is wrong.
        error: McpConfigError,
    },
    /// The child process could not be launched.
    Spawn {
        /// The server namespace.
        server: String,
        /// The OS's reason.
        reason: String,
    },
    /// The transport failed (a closed pipe, a refused socket, a bad response).
    Transport {
        /// The server namespace.
        server: String,
        /// What the transport reported.
        reason: String,
    },
    /// The server answered a request with a JSON-RPC error.
    Rpc {
        /// The server namespace.
        server: String,
        /// The server's error object.
        error: RpcError,
    },
    /// The server sent something the bridge cannot use (a malformed listing, a duplicate
    /// tool name, a schema that is not an object).
    Protocol {
        /// The server namespace.
        server: String,
        /// What is wrong.
        reason: String,
    },
    /// A request outlived its deadline.
    Timeout {
        /// The server namespace.
        server: String,
        /// The method that hung.
        method: String,
        /// The deadline it missed.
        after: Duration,
    },
    /// The connection is gone: a crashed child process, a dropped socket.
    Closed {
        /// The server namespace.
        server: String,
        /// Why it closed.
        reason: String,
    },
    /// The child process died mid-connection (the spec's pinned sentence).
    Terminated {
        /// The server namespace.
        server: String,
    },
    /// The server asked the client for a capability this bridge deliberately does not have.
    Unsupported {
        /// The server namespace.
        server: String,
        /// The method it asked for.
        method: String,
    },
}

impl McpError {
    /// A stable code, for the API and the logs.
    pub fn kind(&self) -> &'static str {
        match self {
            McpError::Config { .. } => "MCP_CONFIG",
            McpError::Spawn { .. } => "MCP_SPAWN",
            McpError::Transport { .. } => "MCP_TRANSPORT",
            McpError::Rpc { .. } => "MCP_RPC",
            McpError::Protocol { .. } => "MCP_PROTOCOL",
            McpError::Timeout { .. } => "MCP_TIMEOUT",
            McpError::Closed { .. } => "MCP_CLOSED",
            McpError::Terminated { .. } => "MCP_TERMINATED",
            McpError::Unsupported { .. } => "MCP_UNSUPPORTED",
        }
    }

    /// The server this failure belongs to, when it is about one.
    pub fn server(&self) -> Option<&str> {
        match self {
            McpError::Config { id, .. } => Some(id),
            McpError::Spawn { server, .. }
            | McpError::Transport { server, .. }
            | McpError::Rpc { server, .. }
            | McpError::Protocol { server, .. }
            | McpError::Timeout { server, .. }
            | McpError::Closed { server, .. }
            | McpError::Terminated { server }
            | McpError::Unsupported { server, .. } => Some(server),
        }
    }

    /// Whether reconnecting could plausibly help (a config error never will).
    pub fn is_recoverable(&self) -> bool {
        matches!(
            self,
            McpError::Spawn { .. }
                | McpError::Transport { .. }
                | McpError::Closed { .. }
                | McpError::Terminated { .. }
                | McpError::Timeout { .. }
        )
    }
}

impl std::fmt::Display for McpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            McpError::Config { id, error } => {
                if id.trim().is_empty() {
                    write!(f, "MCP server declaration: {error}")
                } else {
                    write!(f, "MCP server '{id}': {error}")
                }
            }
            McpError::Spawn { server, reason } => {
                write!(f, "MCP server \"{server}\" could not be started: {reason}")
            }
            McpError::Transport { server, reason } => {
                write!(f, "MCP server \"{server}\" transport failed: {reason}")
            }
            McpError::Rpc { server, error } => {
                write!(f, "MCP server \"{server}\" returned an error: {error}")
            }
            McpError::Protocol { server, reason } => {
                write!(f, "MCP server \"{server}\" sent an unusable response: {reason}")
            }
            McpError::Timeout { server, method, after } => write!(
                f,
                "MCP server \"{server}\" did not answer '{method}' within {}ms",
                after.as_millis()
            ),
            McpError::Closed { server, reason } => {
                write!(f, "MCP server \"{server}\" is not connected: {reason}")
            }
            // The spec pins this sentence for a subprocess that dies mid-call (§8).
            McpError::Terminated { server } => {
                write!(f, "MCP server \"{server}\" process terminated unexpectedly")
            }
            McpError::Unsupported { server, method } => write!(
                f,
                "MCP server \"{server}\" asked for '{method}', which a tools-only client does not provide"
            ),
        }
    }
}

impl std::error::Error for McpError {}
