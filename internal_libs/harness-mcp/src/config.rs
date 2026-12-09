//! The MCP **declaration** as the runtime needs it: parsed, validated, ready to launch.
//!
//! [`harness_database::McpServerConfig`] is the *persisted* shape — permissive, because a file
//! an operator hand-edited must never take the whole deployment down. This module is the other
//! half: a [`ServerSpec`] exists only once every rule the bridge depends on holds, and a
//! declaration that fails produces a **per-server** error the MCP tab shows while the servers
//! around it keep working.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use harness_database::{McpReconnectConfig, McpServerConfig};

/// The longest `serverName`, so `mcp__<serverName>__` leaves room for a useful tool name.
pub const MAX_SERVER_NAME: usize = 32;

/// One transport the bridge can speak (spec §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// A child process, JSON-RPC over its standard input and output.
    Stdio,
    /// An HTTP endpoint (the "Streamable HTTP" transport).
    StreamableHttp,
}

impl Transport {
    /// Parse the configured spelling. `http` and `streamable_http` are accepted aliases: the
    /// spec's spelling is `streamable-http`, and a hand-written file that says `http` means
    /// the same thing.
    pub fn parse(text: &str) -> Result<Transport, McpConfigError> {
        match text.trim().to_ascii_lowercase().as_str() {
            "stdio" => Ok(Transport::Stdio),
            "streamable-http" | "streamable_http" | "http" => Ok(Transport::StreamableHttp),
            "" => Err(McpConfigError::new("transport", "a transport is required (`stdio` or `streamable-http`)")),
            other => Err(McpConfigError::new(
                "transport",
                format!("unknown transport '{other}' (expected `stdio` or `streamable-http`)"),
            )),
        }
    }

    /// The canonical spelling (what the tab and the docs use).
    pub fn as_str(self) -> &'static str {
        match self {
            Transport::Stdio => "stdio",
            Transport::StreamableHttp => "streamable-http",
        }
    }
}

/// The reconnect policy, resolved from the declaration's defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconnectPolicy {
    /// Whether a dropped connection is retried at all.
    pub enabled: bool,
    /// The backoff before the first retry.
    pub initial_delay: Duration,
    /// The ceiling the doubling backoff grows to.
    pub max_delay: Duration,
    /// How many consecutive failures are tolerated before the server is given up on.
    pub max_attempts: u32,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        let defaults = McpReconnectConfig::default();
        ReconnectPolicy {
            enabled: defaults.enabled,
            initial_delay: Duration::from_millis(defaults.initial_delay_ms),
            max_delay: Duration::from_millis(defaults.max_delay_ms),
            max_attempts: defaults.max_attempts,
        }
    }
}

impl ReconnectPolicy {
    /// The backoff before attempt `attempt` (1-based): `initial × 2^(attempt-1)`, capped.
    pub fn delay_for(&self, attempt: u32) -> Duration {
        let shift = attempt.saturating_sub(1).min(16);
        let scaled = self.initial_delay.saturating_mul(1u32 << shift);
        scaled.min(self.max_delay)
    }
}

/// A validated server declaration: everything the runtime needs, with nothing left to guess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerSpec {
    /// The stable identity of this entry.
    pub id: String,
    /// The namespace tools are published under.
    pub server_name: String,
    /// Whether the runtime should connect.
    pub enabled: bool,
    /// The parsed transport.
    pub transport: Transport,
    /// `stdio`: the executable.
    pub command: Option<String>,
    /// `stdio`: its arguments (never re-parsed by a shell).
    pub args: Vec<String>,
    /// `stdio`: the working directory, when one was configured.
    pub cwd: Option<String>,
    /// `stdio`: the variables merged onto the scrubbed baseline.
    pub env: BTreeMap<String, String>,
    /// `streamable-http`: the endpoint.
    pub url: Option<String>,
    /// `streamable-http`: the headers sent with every request.
    pub headers: BTreeMap<String, String>,
    /// The deadline for one tool call.
    pub tool_call_timeout: Duration,
    /// Whether a boot-time failure aborts harness startup.
    pub fail_on_startup_error: bool,
    /// The reconnect policy.
    pub reconnect: ReconnectPolicy,
}

impl ServerSpec {
    /// Validate one declaration, or explain what is wrong with it.
    pub fn parse(config: &McpServerConfig) -> Result<ServerSpec, McpConfigError> {
        let id = config.id.trim();
        if id.is_empty() {
            return Err(McpConfigError::new("id", "every server needs an id"));
        }
        let server_name = config.server_name.trim();
        if server_name.is_empty() {
            return Err(McpConfigError::new("serverName", "a serverName is required (it namespaces the server's tools)"));
        }
        if server_name.len() > MAX_SERVER_NAME {
            return Err(McpConfigError::new(
                "serverName",
                format!("a serverName may be at most {MAX_SERVER_NAME} characters (got {})", server_name.len()),
            ));
        }
        if let Some(bad) = server_name.chars().find(|ch| !is_name_char(*ch)) {
            return Err(McpConfigError::new(
                "serverName",
                format!("'{bad}' is not allowed in a serverName (use letters, digits, '_' or '-')"),
            ));
        }
        let transport = Transport::parse(&config.transport)?;
        let command = config.command.as_deref().map(str::trim).filter(|text| !text.is_empty()).map(str::to_string);
        let url = config.url.as_deref().map(str::trim).filter(|text| !text.is_empty()).map(str::to_string);
        match transport {
            Transport::Stdio => {
                if command.is_none() {
                    return Err(McpConfigError::new("command", "a `stdio` server needs a command to launch"));
                }
            }
            Transport::StreamableHttp => {
                let Some(url) = url.as_deref() else {
                    return Err(McpConfigError::new("url", "a `streamable-http` server needs a url"));
                };
                if !(url.starts_with("http://") || url.starts_with("https://")) {
                    return Err(McpConfigError::new("url", format!("'{url}' is not an http(s) URL")));
                }
            }
        }
        if config.tool_call_timeout_ms == 0 {
            return Err(McpConfigError::new("toolCallTimeoutMs", "a tool call timeout must be at least 1ms"));
        }
        let reconnect = ReconnectPolicy {
            enabled: config.reconnect.enabled,
            initial_delay: Duration::from_millis(config.reconnect.initial_delay_ms),
            max_delay: Duration::from_millis(config.reconnect.max_delay_ms),
            max_attempts: config.reconnect.max_attempts,
        };
        if reconnect.enabled {
            if config.reconnect.initial_delay_ms == 0 {
                return Err(McpConfigError::new("reconnect.initialDelayMs", "the first retry delay must be at least 1ms"));
            }
            if config.reconnect.max_delay_ms < config.reconnect.initial_delay_ms {
                return Err(McpConfigError::new(
                    "reconnect.maxDelayMs",
                    "the maximum retry delay cannot be smaller than the initial one",
                ));
            }
        }
        Ok(ServerSpec {
            id: id.to_string(),
            server_name: server_name.to_string(),
            enabled: config.enabled,
            transport,
            command,
            args: config.args.clone(),
            cwd: config.cwd.as_deref().map(str::trim).filter(|text| !text.is_empty()).map(str::to_string),
            env: config.env.clone(),
            url,
            headers: config.headers.clone(),
            tool_call_timeout: Duration::from_millis(config.tool_call_timeout_ms),
            fail_on_startup_error: config.fail_on_startup_error,
            reconnect,
        })
    }
}

/// Whether a character may appear in a `serverName` (spec §4.2's permitted set).
pub fn is_name_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'
}

/// Why one declaration was rejected, and which field to blame (the tab shows both).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpConfigError {
    /// The configuration field the operator has to fix.
    pub field: &'static str,
    /// The sentence explaining what is wrong.
    pub message: String,
}

impl McpConfigError {
    /// Build one.
    pub fn new(field: &'static str, message: impl Into<String>) -> Self {
        McpConfigError { field, message: message.into() }
    }
}

impl std::fmt::Display for McpConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.field, self.message)
    }
}

impl std::error::Error for McpConfigError {}

/// The **set-wide** rules: a duplicate `id` would make the API's addressing ambiguous, and a
/// duplicate `serverName` would make two servers' tool names collide (spec §4.3). Both are
/// reported against the entry that repeats, and both are refused at startup: unlike a typo in
/// one entry, they cannot be worked around by ignoring it.
pub fn duplicate_issues(configs: &[McpServerConfig]) -> Vec<ServerIssue> {
    let mut issues = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut seen_names: HashSet<String> = HashSet::new();
    for config in configs {
        let id = config.id.trim();
        if !id.is_empty() && !seen_ids.insert(id.to_string()) {
            issues.push(ServerIssue::new(id, McpConfigError::new("id", format!("duplicate server id '{id}'"))));
        }
        let name = config.server_name.trim();
        if !name.is_empty() && !seen_names.insert(name.to_string()) {
            issues.push(ServerIssue::new(id, McpConfigError::new("serverName", format!("duplicate serverName '{name}'"))));
        }
    }
    issues
}

/// Validate a whole declaration: the set-wide rules plus one entry's own fields.
pub fn validate(configs: &[McpServerConfig]) -> Vec<ServerIssue> {
    let mut issues = duplicate_issues(configs);
    for config in configs {
        if let Err(err) = ServerSpec::parse(config) {
            issues.push(ServerIssue::new(config.id.trim(), err));
        }
    }
    issues
}

/// One rejected declaration, as the API and the tab report it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerIssue {
    /// The entry's id (empty when the declaration had none).
    pub id: String,
    /// What is wrong with it.
    pub error: McpConfigError,
}

impl ServerIssue {
    /// Build one.
    pub fn new(id: &str, error: McpConfigError) -> Self {
        ServerIssue { id: id.to_string(), error }
    }
}

impl std::fmt::Display for ServerIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MCP server '{}': {}", self.id, self.error)
    }
}
