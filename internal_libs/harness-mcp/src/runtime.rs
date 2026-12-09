//! The runtime: every declared MCP server, the tool registry they register into, and the view
//! the MCP tab renders.
//!
//! The declarations are the database's (`mcp-servers.yml`); this type is the *live* half. It is
//! deliberately independent of the agent loop: it is handed a [`McpToolSink`] (the harness's
//! tool registry) and a vision resolver once, and from then on it connects, publishes tools and
//! recovers on its own. `harness-httpd` holds the same `Arc` so the tab can read statuses and
//! edit declarations while the bridge is running.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use harness_database::{Database, McpServerConfig};
use serde::Serialize;

use crate::config::{validate, ServerIssue, ServerSpec};
use crate::error::McpError;
use crate::server::{McpServer, McpToolSink, ServerState, ServerStatus, VisionResolver};

/// One server as the API and the tab see it: the declared configuration plus what the runtime
/// found.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerView {
    /// The declaration exactly as stored (so the editor round-trips it).
    #[serde(flatten)]
    pub config: McpServerConfig,
    /// What the server is doing.
    pub state: ServerState,
    /// Why it is not ready, when it is not.
    pub error: Option<String>,
    /// The revision it answered with.
    pub protocol_version: Option<String>,
    /// Who it says it is.
    pub server_info: Option<String>,
    /// How many consecutive reconnect attempts have failed.
    pub attempts: u32,
    /// The tools it currently publishes (already namespaced).
    pub tools: Vec<crate::server::BridgeToolView>,
}

/// The whole bridge, as the API answers with it.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpView {
    /// Every declared server, in declaration order.
    pub servers: Vec<ServerView>,
    /// Declarations the runtime cannot use, with the field to fix.
    pub issues: Vec<IssueView>,
    /// How many servers are declared and enabled.
    pub enabled: usize,
    /// How many are connected right now.
    pub connected: usize,
    /// How many tools are bridged across every server.
    pub tools: usize,
}

/// One unusable declaration.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueView {
    /// The entry's id (empty when it declared none).
    pub id: String,
    /// The field to fix.
    pub field: String,
    /// What is wrong.
    pub message: String,
}

/// The live MCP bridge.
pub struct McpRuntime {
    db: Database,
    servers: RwLock<BTreeMap<String, Arc<McpServer>>>,
    issues: RwLock<Vec<IssueView>>,
    sink: RwLock<Option<Arc<dyn McpToolSink>>>,
    vision: RwLock<VisionResolver>,
}

impl McpRuntime {
    /// Build the runtime from the database's declarations.
    ///
    /// Nothing connects yet: a server needs a [`McpToolSink`] to publish its tools to, which
    /// the harness supplies when it attaches ([`McpRuntime::attach`]). Before that the view
    /// still lists every declaration, so the tab is useful even on a deployment that never
    /// wires the bridge.
    pub fn new(db: Database) -> Arc<McpRuntime> {
        let runtime = Arc::new(McpRuntime {
            db,
            servers: RwLock::new(BTreeMap::new()),
            issues: RwLock::new(Vec::new()),
            sink: RwLock::new(None),
            vision: RwLock::new(Arc::new(|_session: &str| false)),
        });
        // Read the declarations once, so a tab that renders before anything is attached still
        // shows which entries the runtime cannot use and why.
        runtime.valid_specs();
        runtime
    }

    /// Hand the runtime the harness's tool registry and vision policy, then start every enabled
    /// server declared so far.
    pub fn attach(&self, sink: Arc<dyn McpToolSink>, vision: VisionResolver) {
        *self.sink.write().expect("mcp sink lock poisoned") = Some(Arc::clone(&sink));
        *self.vision.write().expect("mcp vision lock poisoned") = Arc::clone(&vision);
        let specs = self.valid_specs();
        let mut servers = self.servers.write().expect("mcp servers lock poisoned");
        for spec in specs {
            if servers.contains_key(&spec.id) {
                continue;
            }
            let server = McpServer::start(spec.clone(), self.db.clone(), Arc::clone(&vision), Arc::clone(&sink));
            servers.insert(spec.id.clone(), server);
        }
    }

    /// The declarations that make the whole configuration unroutable (duplicate ids or
    /// namespaces). `harness-core` refuses to start on these, before any port is opened.
    pub fn fatal_issues(&self) -> Vec<IssueView> {
        let Ok(all) = self.db.load_mcp_servers() else {
            return Vec::new();
        };
        crate::config::duplicate_issues(&all.servers)
            .into_iter()
            .map(|issue| IssueView {
                id: issue.id.clone(),
                field: issue.error.field.to_string(),
                message: issue.error.message.clone(),
            })
            .collect()
    }

    /// Wait (up to `timeout`) for every server declared `failOnStartupError` to have reached
    /// its first outcome, and return the reasons it could not.
    ///
    /// This is the spec's "failure to connect or synchronize tools during boot aborts harness
    /// initialization": the servers that do *not* declare the flag are never waited for, so a
    /// deployment whose optional tools are down still starts.
    pub async fn await_startup(&self, timeout: std::time::Duration) -> Vec<McpError> {
        let required: Vec<Arc<McpServer>> = {
            let servers = self.servers.read().expect("mcp servers lock poisoned");
            servers
                .values()
                .filter(|server| server.spec.fail_on_startup_error && server.spec.enabled)
                .cloned()
                .collect()
        };
        let mut failures = Vec::new();
        for server in required {
            match server.wait_first_outcome(timeout).await {
                Some(crate::server::FirstOutcome::Ready) => {}
                Some(crate::server::FirstOutcome::Failed(reason)) => failures.push(McpError::Closed {
                    server: server.spec.id.clone(),
                    reason: format!("it is declared failOnStartupError and did not start: {reason}"),
                }),
                None => failures.push(McpError::Timeout {
                    server: server.spec.id.clone(),
                    method: "initialize".to_string(),
                    after: timeout,
                }),
            }
        }
        failures
    }

    /// Whether a sink has been attached (the bridge is live).
    pub fn is_attached(&self) -> bool {
        self.sink.read().expect("mcp sink lock poisoned").is_some()
    }

    /// The declarations the runtime can use, with the issues refreshed on the way through.
    fn valid_specs(&self) -> Vec<ServerSpec> {
        let configs = match self.db.load_mcp_servers() {
            Ok(all) => all.servers,
            Err(err) => {
                harness_log::error("harness-mcp", format!("could not read mcp-servers.yml: {err}"));
                *self.issues.write().expect("mcp issues lock poisoned") = vec![IssueView {
                    id: String::new(),
                    field: "file".to_string(),
                    message: err.to_string(),
                }];
                return Vec::new();
            }
        };
        let issues: Vec<ServerIssue> = validate(&configs);
        *self.issues.write().expect("mcp issues lock poisoned") = issues
            .iter()
            .map(|issue| IssueView {
                id: issue.id.clone(),
                field: issue.error.field.to_string(),
                message: issue.error.message.clone(),
            })
            .collect();
        let broken: std::collections::BTreeSet<&str> = issues.iter().map(|issue| issue.id.as_str()).collect();
        configs
            .iter()
            .filter(|config| !broken.contains(config.id.trim()))
            .filter_map(|config| ServerSpec::parse(config).ok())
            .collect()
    }

    /// The whole view: declarations, statuses and bridged tools.
    ///
    /// The declarations are re-read from the database, so a hand-edited file is reflected on
    /// the next render (and its per-entry issues are re-validated with it).
    pub fn view(&self) -> McpView {
        self.valid_specs();
        let stored = self.db.load_mcp_servers().map(|all| all.servers).unwrap_or_default();
        let servers = self.servers.read().expect("mcp servers lock poisoned");
        let mut views = Vec::with_capacity(stored.len());
        for config in stored {
            let live = servers.get(config.id.trim());
            let (status, tools) = match live {
                Some(server) => (server.status(), server.tools()),
                None => (ServerStatus::new(if config.enabled { ServerState::Connecting } else { ServerState::Disabled }), Vec::new()),
            };
            views.push(ServerView {
                config,
                state: status.state,
                error: status.error,
                protocol_version: status.protocol_version,
                server_info: status.server_info,
                attempts: status.attempts,
                tools,
            });
        }
        let issues = self.issues.read().expect("mcp issues lock poisoned").clone();
        McpView {
            enabled: views.iter().filter(|view| view.config.enabled).count(),
            connected: views.iter().filter(|view| view.state == ServerState::Ready).count(),
            tools: views.iter().map(|view| view.tools.len()).sum(),
            servers: views,
            issues,
        }
    }

    /// Insert or replace a declaration, and (re)start it when it is enabled.
    ///
    /// A refusal is the *whole* configuration's refusal, validated before anything is written:
    /// an invalid edit reaches neither the file nor a running server.
    pub fn upsert(&self, config: McpServerConfig) -> Result<McpView, McpError> {
        let mut all = self.db.load_mcp_servers().map_err(|err| McpError::Config {
            id: config.id.clone(),
            error: crate::config::McpConfigError::new("file", format!("mcp-servers.yml could not be read: {err}")),
        })?;
        let replaced = match all.servers.iter_mut().find(|server| server.id.trim() == config.id.trim()) {
            Some(existing) => {
                *existing = config.clone();
                true
            }
            None => {
                all.servers.push(config.clone());
                false
            }
        };
        let _ = replaced;
        // Validate the whole set (the cross-server rules are about the set).
        let issues = validate(&all.servers);
        if let Some(issue) = issues.iter().find(|issue| issue.id == config.id.trim()) {
            return Err(McpError::Config { id: config.id.clone(), error: issue.error.clone() });
        }
        let spec = ServerSpec::parse(&config).map_err(|error| McpError::Config { id: config.id.clone(), error })?;
        self.db
            .save_mcp_servers(&all)
            .map_err(|err| McpError::Config { id: config.id.clone(), error: crate::config::McpConfigError::new("file", err.to_string()) })?;
        self.apply(spec);
        self.valid_specs();
        Ok(self.view())
    }

    /// Forget a declaration and stop its server.
    pub fn remove(&self, id: &str) -> Result<McpView, McpError> {
        let server = self.servers.write().expect("mcp servers lock poisoned").remove(id);
        if let Some(server) = server {
            self.stop_server(server);
        }
        self.db
            .remove_mcp_server(id)
            .map_err(|err| McpError::Config { id: id.to_string(), error: crate::config::McpConfigError::new("file", err.to_string()) })?;
        // Refresh the issues after the removal.
        self.valid_specs();
        Ok(self.view())
    }

    /// Switch one server on or off, persisting the flag first.
    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<McpView, McpError> {
        let mut all = self.db.load_mcp_servers().map_err(|err| McpError::Config {
            id: id.to_string(),
            error: crate::config::McpConfigError::new("file", err.to_string()),
        })?;
        let Some(config) = all.servers.iter_mut().find(|server| server.id.trim() == id) else {
            return Err(McpError::Config {
                id: id.to_string(),
                error: crate::config::McpConfigError::new("id", format!("no MCP server '{id}' is declared")),
            });
        };
        config.enabled = enabled;
        let spec = ServerSpec::parse(config).map_err(|error| McpError::Config { id: id.to_string(), error })?;
        self.db
            .save_mcp_servers(&all)
            .map_err(|err| McpError::Config { id: id.to_string(), error: crate::config::McpConfigError::new("file", err.to_string()) })?;
        if enabled {
            self.apply(spec);
        } else {
            let server = self.servers.write().expect("mcp servers lock poisoned").remove(id);
            if let Some(server) = server {
                self.stop_server(server);
            }
        }
        Ok(self.view())
    }

    /// Restart one server (the operator's Reconnect).
    pub fn reconnect(&self, id: &str) -> Result<McpView, McpError> {
        let all = self.db.load_mcp_servers().map_err(|err| McpError::Config {
            id: id.to_string(),
            error: crate::config::McpConfigError::new("file", err.to_string()),
        })?;
        let Some(config) = all.servers.iter().find(|server| server.id.trim() == id) else {
            return Err(McpError::Config {
                id: id.to_string(),
                error: crate::config::McpConfigError::new("id", format!("no MCP server '{id}' is declared")),
            });
        };
        let spec = ServerSpec::parse(config).map_err(|error| McpError::Config { id: id.to_string(), error })?;
        let previous = self.servers.write().expect("mcp servers lock poisoned").remove(id);
        if let Some(previous) = previous {
            self.stop_server(previous);
        }
        if spec.enabled {
            self.apply(spec);
        }
        Ok(self.view())
    }

    /// Ask one server to re-list its tools.
    pub fn refresh(&self, id: &str) -> Result<McpView, McpError> {
        let servers = self.servers.read().expect("mcp servers lock poisoned");
        let Some(server) = servers.get(id) else {
            return Err(McpError::Config {
                id: id.to_string(),
                error: crate::config::McpConfigError::new("id", format!("MCP server '{id}' is not running")),
            });
        };
        server.request_refresh();
        drop(servers);
        Ok(self.view())
    }

    /// Start (or restart) one server from a validated spec.
    fn apply(&self, spec: ServerSpec) {
        if !self.is_attached() {
            // Declared but not wired: the view reports it as connecting, and `attach` starts it.
            return;
        }
        let sink = self.sink.read().expect("mcp sink lock poisoned").clone();
        let vision = Arc::clone(&self.vision.read().expect("mcp vision lock poisoned"));
        let Some(sink) = sink else {
            return;
        };
        let previous = self.servers.write().expect("mcp servers lock poisoned").remove(&spec.id);
        if let Some(previous) = previous {
            self.stop_server(previous);
        }
        let server = McpServer::start(spec.clone(), self.db.clone(), vision, sink);
        self.servers.write().expect("mcp servers lock poisoned").insert(spec.id, server);
    }

    /// Stop a server from a synchronous API handler.
    fn stop_server(&self, server: Arc<McpServer>) {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(async move { server.shutdown().await });
            }
            Err(_) => harness_log::warn("harness-mcp", "an MCP server could not be stopped outside a tokio runtime"),
        }
    }

    /// Stop every server (used by tests and by an orderly shutdown).
    pub async fn shutdown(&self) {
        let servers: Vec<Arc<McpServer>> = {
            let mut held = self.servers.write().expect("mcp servers lock poisoned");
            std::mem::take(&mut *held).into_values().collect()
        };
        for server in servers {
            server.shutdown().await;
        }
    }
}
