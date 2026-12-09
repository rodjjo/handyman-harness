//! The abstract tool contract.
//!
//! A [`Tool`] bundles everything needed to make one callable available to an
//! agent: a name, a description, a JSON schema of its arguments, a handler that
//! runs the real work, and [`ToolOptions`] describing how the dispatch engine
//! may run it. It intentionally knows **nothing** about the OpenAI wire format
//! — turning a [`Tool`] into a tool *definition* sent to the model is the
//! client's job (it has the wire types), so this crate stays transport-agnostic
//! and reusable by any agent protocol.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::watch;

/// The textual result of running a tool.
pub type ToolResult = Result<String, ToolError>;

/// Errors produced while registering or executing a tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolError {
    /// The tool that failed.
    pub tool: String,
    /// A human-readable description of what went wrong.
    pub message: String,
}

impl ToolError {
    /// Build an error for `tool` / `message`.
    pub fn new(tool: impl Into<String>, message: impl Into<String>) -> Self {
        ToolError { tool: tool.into(), message: message.into() }
    }

    /// A tool timed out after `limit`.
    pub fn timeout(tool: &str, limit: Duration) -> Self {
        ToolError::new(tool, format!("timed out after {}s", limit.as_secs_f64()))
    }

    /// A cancellation was requested for the tool.
    pub fn cancelled(tool: &str) -> Self {
        ToolError::new(tool, "cancelled".to_string())
    }

    /// How to present the error as tool content (agents surface tool errors
    /// back to the model as tool-content text).
    pub fn as_content(&self) -> String {
        format!("Error running tool '{}': {}", self.tool, self.message)
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Error running tool '{}': {}", self.tool, self.message)
    }
}

impl std::error::Error for ToolError {}

/// How the dispatch engine may execute a tool.
///
/// All fields are opt-in, so new tools pick exactly the behaviour they need
/// without affecting others.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ToolOptions {
    /// Maximum time the call may run before it is abandoned. `None` means wait
    /// indefinitely.
    pub timeout: Option<Duration>,

    /// Whether the call may be aborted once started ([`ManagedTool::abort`]).
    pub cancellable: bool,

    /// Whether the call may be spawned and tracked without the loop awaiting it.
    pub run_in_background: bool,

    /// Whether the call may run concurrently with other tool calls.
    pub parallel: bool,
}

/// Who invoked a tool this turn, and the goal (if any) the turn is scoped to.
///
/// Threads through the dispatch path so a tool handler can enforce authority:
/// only a **human** direct-turn caller may `create_goal`, and an agent may act
/// only on the **single goal it is driving** (goal-scoping authority). It is
/// deliberately transport-agnostic and domain-agnostic — `goal_id`/`session_id`
/// are opaque identifiers, so this crate never imports a goal type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallerContext {
    /// The session this turn belongs to. The handler resolves the session's
    /// goal system (or per-session state) from this id; `None` means unknown.
    pub session_id: Option<String>,
    /// The goal the caller is driving, if the turn is scoped to one.
    pub goal_id: Option<String>,
    /// The revision the caller is scoped to (matches `goal_id`, if set).
    pub revision: Option<u32>,
    /// Where the call originates.
    pub source: CallerSource,
    /// The base directory this session's tools operate in: the root path of the
    /// session's **workspace** (created/configured through the workspace API), not a
    /// process-global flag. `None` falls back to a tool's own configured root.
    pub workspace_root: Option<std::path::PathBuf>,
}

impl CallerContext {
    /// A direct human turn: no goal scoped, `source == Human`. The only caller
    /// type allowed to `create_goal` (spec §4.1). No session is scoped, so this
    /// models a context-free human call (e.g. the bare [`OpenAiClient::run_agent`]);
    /// use [`CallerContext::human_session`] when the turn belongs to a session.
    pub fn human() -> Self {
        Self { session_id: None, goal_id: None, revision: None, source: CallerSource::Human, workspace_root: None }
    }

    /// A direct human turn that belongs to `session_id`: no goal scoped,
    /// `source == Human`. The session id lets the goal tools resolve the session's
    /// goal system, so a human-created goal lands in the right session.
    pub fn human_session(session_id: impl Into<String>) -> Self {
        Self { session_id: Some(session_id.into()), goal_id: None, revision: None, source: CallerSource::Human, workspace_root: None }
    }

    /// An agent turn driving a specific goal.
    pub fn agent(session_id: impl Into<String>, goal_id: impl Into<String>, revision: u32) -> Self {
        Self { session_id: Some(session_id.into()), goal_id: Some(goal_id.into()), revision: Some(revision), source: CallerSource::Agent, workspace_root: None }
    }

    /// A subagent / automated task driving a specific goal (most restricted).
    pub fn background(session_id: impl Into<String>, goal_id: impl Into<String>, revision: u32) -> Self {
        Self { session_id: Some(session_id.into()), goal_id: Some(goal_id.into()), revision: Some(revision), source: CallerSource::Background, workspace_root: None }
    }

    /// Attach the session's workspace root (its `path`, from the workspace API) so the
    /// filesystem/shell tools resolve relative paths inside that workspace.
    pub fn with_workspace_root(mut self, root: Option<std::path::PathBuf>) -> Self {
        self.workspace_root = root;
        self
    }

    /// Whether this call originates from a direct human turn.
    pub fn is_human(&self) -> bool {
        matches!(self.source, CallerSource::Human)
    }
}

/// Where a tool call originates — governs which authority checks apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CallerSource {
    /// A direct human turn (triggered by a user message, not a goal continuation).
    /// Only this source may create goals.
    #[default]
    Human,
    /// An agent turn driving a specific goal (may act only on that goal).
    Agent,
    /// A subagent or automated task (most restricted: may not act on goals).
    Background,
}

/// Context handed to a tool handler for a single invocation.
///
/// It identifies the call, carries a cooperative cancellation flag, and carries
/// the [`CallerContext`] describing who is calling (for authority checks): a
/// handler running for a cancellable tool can poll [`ToolContext::is_cancelled()`]
/// and bail out early. The dispatch engine flips the flag when
/// [`ManagedTool::abort`] is called.
#[derive(Clone)]
pub struct ToolContext {
    /// The tool being executed.
    pub tool_name: String,
    /// The unique id of this tool call (matches the agent's `tool_call.id`).
    pub call_id: String,
    /// Who invoked this tool, and the goal-scoping / origin authority context.
    pub caller: CallerContext,
    cancel_flag: Arc<AtomicBool>,
    meta: ToolMetaStore,
}

impl ToolContext {
    /// Whether cancellation was requested for this call.
    pub fn is_cancelled(&self) -> bool {
        self.cancel_flag.load(Ordering::Relaxed)
    }

    /// Attach structured **result metadata** to this call (see [`ToolMetaStore`]).
    ///
    /// Presentation only: it never becomes part of the tool's model-facing text. A tool that
    /// produced something a reader should see beyond its sentence — the diff an edit applied —
    /// records it here, and the session carries it to the browser.
    pub fn set_meta(&self, meta: Value) {
        self.meta.record(&self.call_id, meta);
    }
}

/// Where a tool leaves **result metadata** for the call it is running.
///
/// Metadata is presentation, never model input: the tool's textual result is what the model reads
/// and what the transcript stores as the tool message, while this carries what a **reader** needs
/// to see the change — the applied diff hunks of an edit, say. The dispatch engine collects it by
/// call id when the result is folded into the session, so a tool never has to know how results
/// travel to the browser.
#[derive(Clone, Default)]
pub struct ToolMetaStore {
    entries: Arc<Mutex<HashMap<String, Value>>>,
}

impl ToolMetaStore {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record `meta` for one call. Last write wins: a call has one result.
    pub fn record(&self, call_id: &str, meta: Value) {
        self.entries.lock().expect("tool meta mutex poisoned").insert(call_id.to_string(), meta);
    }

    /// Take the metadata recorded for one call, removing it (one result, one meta).
    pub fn take(&self, call_id: &str) -> Option<Value> {
        self.entries.lock().expect("tool meta mutex poisoned").remove(call_id)
    }
}

/// A handler turns a tool call into a boxed, `Send` future that resolves to the
/// tool's textual result. It receives the invocation context *by value* (moved
/// into the future so the future can be `'static`).
pub type ToolHandler =
    Arc<dyn Fn(ToolContext, Value) -> Pin<Box<dyn Future<Output = ToolResult> + Send>> + Send + Sync>;

/// The line that introduces the harness's tools in the system prompt.
///
/// The per-tool lines ([`Tool::short_system_prompt`]) hang under it, so the model reads one
/// short section that says *which* tool to use for what — rather than inferring it from the
/// JSON schemas alone and settling for the shell.
pub const TOOL_PROMPT_PREFIX: &str = "Use the provided harness tool calls as described; never reach for a shell equivalent when one of them fits:";

/// A registered, callable tool.
pub struct Tool {
    name: String,
    description: Option<String>,
    /// The tool's own line in the system prompt (see [`Tool::short_system_prompt`]).
    short_system_prompt: Option<String>,
    parameters: Value,
    options: ToolOptions,
    handler: ToolHandler,
}

impl Tool {
    /// Start building a tool. `parameters` is the JSON schema object describing
    /// the tool's arguments. Use [`ToolBuilder::handler`] to finish it.
    pub fn builder(name: impl Into<String>, description: Option<String>, parameters: Value) -> ToolBuilder {
        ToolBuilder { name: name.into(), description, short_system_prompt: None, parameters, options: ToolOptions::default() }
    }

    /// Build a tool with an explicit set of options and a handler.
    pub fn new(
        name: impl Into<String>,
        description: Option<String>,
        parameters: Value,
        options: ToolOptions,
        handler: ToolHandler,
    ) -> Self {
        Tool { name: name.into(), description, short_system_prompt: None, parameters, options, handler }
    }

    /// Attach this tool's line in the system prompt.
    ///
    /// It is a *usage* line, not a description: it tells the model to reach for this tool
    /// instead of the shell equivalent (`cat`, `echo`, `sed`, `find`, …). The orchestrator
    /// concatenates every registered tool's line into the request's system prompt, which is
    /// what makes a model that leans on its prompt pick `read` over `cat`.
    pub fn with_short_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.short_system_prompt = Some(prompt.into());
        self
    }

    /// The tool's line for the system prompt, when it declares one.
    pub fn short_system_prompt(&self) -> Option<&str> {
        self.short_system_prompt.as_deref()
    }

    /// The tool's registered name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The tool's human description, or `None` when it was built without one.
    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    /// The tool's JSON-schema argument description.
    pub fn parameters(&self) -> &Value {
        &self.parameters
    }

    /// The tool's execution options.
    pub fn options(&self) -> ToolOptions {
        self.options
    }

    /// Whether a tool with this name is already known to a registry.
    pub fn is_named(&self, other: &str) -> bool {
        self.name == other
    }

    /// Spawn the tool for a single call.
    ///
    /// This wraps the handler in the execution guard (cooperative cancellation
    /// + optional deadline) and runs it on the Tokio runtime, returning a
    /// [`ManagedTool`] that can be awaited, aborted, or tracked. The dispatch
    /// loop awaits this to collect the result; background callers keep the
    /// handle without awaiting.
    ///
    /// `caller` is the [`CallerContext`] for this invocation (who is calling,
    /// and the goal-scoping origin authority), forwarded to the handler's
    /// [`ToolContext::caller`].
    pub fn spawn(&self, call_id: String, args: Value, caller: CallerContext) -> ManagedTool {
        // A one-off store: the caller is not collecting metadata (see `spawn_tracked`).
        self.spawn_tracked(call_id, args, caller, ToolMetaStore::new())
    }

    /// Spawn a call whose **result metadata** is collected into `meta` (keyed by call id).
    ///
    /// The dispatch engine uses this so a tool can hand the browser something the model does not
    /// need to read — the applied diff of an edit, say.
    pub fn spawn_tracked(&self, call_id: String, args: Value, caller: CallerContext, meta: ToolMetaStore) -> ManagedTool {
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let ctx = ToolContext { tool_name: self.name.clone(), call_id: call_id.clone(), caller, cancel_flag: cancel_flag.clone(), meta };
        let handler = self.handler.clone();
        let timeout = self.options.timeout;
        let name = self.name.clone();
        // `async move` owns every referenced local, so hand the spawned task its
        // own copy and keep `name` for the returned handle.
        let tool_name = name.clone();

        let task = tokio::spawn(async move {
            run_guarded(handler, ctx, args, timeout, cancel_rx, tool_name).await
        });

        ManagedTool { name, call_id, timeout, task, cancel_tx, cancel_flag }
    }
}

/// A builder for a [`Tool`]. Finish with [`ToolBuilder::handler`].
pub struct ToolBuilder {
    name: String,
    description: Option<String>,
    short_system_prompt: Option<String>,
    parameters: Value,
    options: ToolOptions,
}

impl ToolBuilder {
    /// Set the execution options for the tool being built.
    pub fn options(mut self, options: ToolOptions) -> Self {
        self.options = options;
        self
    }

    /// Set the tool's line in the system prompt (see [`Tool::with_short_system_prompt`]).
    pub fn short_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.short_system_prompt = Some(prompt.into());
        self
    }

    /// Install the handler and build the tool.
    pub fn handler(self, f: ToolHandler) -> Tool {
        let mut tool = Tool::new(self.name, self.description, self.parameters, self.options, f);
        tool.short_system_prompt = self.short_system_prompt;
        tool
    }
}

/// Run a handler future with cancellation and an optional deadline applied.
async fn run_guarded(
    handler: ToolHandler,
    ctx: ToolContext,
    args: Value,
    timeout: Option<Duration>,
    mut cancel_rx: watch::Receiver<bool>,
    name: String,
) -> ToolResult {
    let fut = Box::pin(handler(ctx, args));

    // Fires when cancellation is requested (the flag flips to true).
    let cancel = async {
        let _ = cancel_rx.changed().await;
        Err(ToolError::cancelled(&name))
    };

    match timeout {
        Some(limit) => tokio::select! {
            biased;
            res = cancel => res,
            res = tokio::time::timeout(limit, fut) => match res {
                Ok(result) => result,
                Err(_) => Err(ToolError::timeout(&name, limit)),
            },
        },
        None => tokio::select! {
            biased;
            res = cancel => res,
            res = fut => res,
        },
    }
}

/// A handle to a running tool invocation.
///
/// It is a [`Future`] that resolves to the tool result (so it can be awaited,
/// joined with siblings, or polled), plus the ability to [`abort`](ManagedTool::abort)
/// it (flip the cooperative flag, send a cancel signal, and abort the spawned
/// task).
pub struct ManagedTool {
    name: String,
    call_id: String,
    timeout: Option<Duration>,
    task: tokio::task::JoinHandle<ToolResult>,
    cancel_tx: watch::Sender<bool>,
    cancel_flag: Arc<AtomicBool>,
}

impl ManagedTool {
    /// The call id this handle tracks.
    pub fn call_id(&self) -> &str {
        &self.call_id
    }

    /// Whether a timeout is configured for this call.
    pub fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    /// Request cancellation: flip the cooperative flag, send the cancel signal,
    /// and abort the spawned task. Safe to call multiple times.
    pub fn abort(&self) {
        self.cancel_flag.store(true, Ordering::Relaxed);
        let _ = self.cancel_tx.send(true);
        self.task.abort();
    }
}

impl std::fmt::Debug for ManagedTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagedTool").field("name", &self.name).field("call_id", &self.call_id).field("timeout", &self.timeout).finish_non_exhaustive()
    }
}

// ManagedTool only pins the JoinHandle; all its fields are Unpin, so the type
// itself is Unpin and polling can be done safely.
impl std::future::Future for ManagedTool {
    type Output = ToolResult;

    fn poll(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Self::Output> {
        // ManagedTool is Unpin (all fields are), so get_mut is sound.
        let this = self.get_mut();
        match std::pin::Pin::new(&mut this.task).poll(cx) {
            std::task::Poll::Ready(Ok(result)) => std::task::Poll::Ready(result),
            std::task::Poll::Ready(Err(join_err)) => std::task::Poll::Ready(Err(ToolError::new("tool", format!("task failed: {join_err}")))),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

/// A collection of registered tools, keyed by name.
#[derive(Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Tool>,
}

impl ToolRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        ToolRegistry { tools: BTreeMap::new() }
    }

    /// Register a tool. Returns an error if a tool with that name already exists.
    pub fn register(&mut self, tool: Tool) -> Result<(), String> {
        if self.tools.contains_key(tool.name()) {
            return Err(format!("a tool named '{}' is already registered", tool.name()));
        }
        self.tools.insert(tool.name().to_string(), tool);
        Ok(())
    }

    /// Look up a registered tool by name.
    pub fn get(&self, name: &str) -> Option<&Tool> {
        self.tools.get(name)
    }

    /// Remove a registered tool, returning it when it was there.
    ///
    /// Registration was append-only until bridged MCP tools arrived: a server that changes its
    /// tool list — or dies for good — has to be able to withdraw what it published, so its
    /// schemas stop reaching the model on the next request.
    pub fn unregister(&mut self, name: &str) -> Option<Tool> {
        self.tools.remove(name)
    }

    /// Iterate over the registered tools (in registration/sorted order).
    pub fn iter(&self) -> impl Iterator<Item = &Tool> {
        self.tools.values()
    }

    /// Whether a tool with this name is registered.
    pub fn contains(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    /// The names of all registered tools, sorted.
    pub fn names(&self) -> Vec<String> {
        self.tools.keys().cloned().collect()
    }

    /// The number of registered tools.
    pub fn len(&self) -> usize {
        self.tools.len()
    }

    /// The tool section of the system prompt: [`TOOL_PROMPT_PREFIX`] followed by one
    /// bullet per tool that declares a [`Tool::short_system_prompt`].
    ///
    /// `None` when no registered tool declares one (a deployment of tools that have
    /// nothing to add keeps the prompt exactly as it was).
    pub fn system_prompt_section(&self) -> Option<String> {
        self.system_prompt_section_where(|_| true)
    }

    /// The tool section of the system prompt, limited to the tools `keep` accepts.
    ///
    /// The prose half has to follow the same decision as the schemas: a session that is
    /// **not offered** the screen, machine, container or store tools must not be told when to
    /// prefer them either — a line naming a tool the request does not carry is an instruction to
    /// call something that is not there.
    pub fn system_prompt_section_where(&self, keep: impl Fn(&str) -> bool) -> Option<String> {
        let lines: Vec<String> = self
            .tools
            .values()
            .filter(|tool| keep(tool.name()))
            .filter_map(|tool| tool.short_system_prompt().map(|prompt| format!("- `{}`: {prompt}", tool.name())))
            .collect();
        if lines.is_empty() {
            return None;
        }
        Some(format!("{TOOL_PROMPT_PREFIX}\n{}", lines.join("\n")))
    }

    /// Whether the registry is empty.
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }
}

/// Concrete tools (like the filesystem `read_file`) live in their own crate and
/// build a [`Tool`] from this crate. `harness-tools` stays the single,
/// transport-agnostic definition of what a tool *is*.

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_can_be_unregistered() {
        let mut registry = ToolRegistry::new();
        registry.register(make_tool("mcp__github__search", ToolOptions::default(), ok_handler())).unwrap();
        registry.register(make_tool("read", ToolOptions::default(), ok_handler())).unwrap();
        assert_eq!(registry.names(), ["mcp__github__search", "read"]);

        // Withdrawing one leaves the rest alone, and the name can be registered again (which
        // is what a re-sync does when a schema changes).
        assert!(registry.unregister("mcp__github__search").is_some());
        assert_eq!(registry.names(), ["read"]);
        assert!(registry.unregister("mcp__github__search").is_none());
        registry.register(make_tool("mcp__github__search", ToolOptions::default(), ok_handler())).unwrap();
        assert!(registry.contains("mcp__github__search"));
    }

    fn make_tool(name: &str, options: ToolOptions, handler: ToolHandler) -> Tool {
        Tool::builder(name, None, Value::Object(Default::default())).options(options).handler(handler)
    }

    fn ok_handler() -> ToolHandler {
        Arc::new(|_ctx, _args| Box::pin(async move { Ok("ok".to_string()) }))
    }

    fn slow_handler() -> ToolHandler {
        Arc::new(|_ctx, _args| Box::pin(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok("late".to_string())
        }))
    }

    #[test]
    fn registry_rejects_duplicate_names() {
        let mut reg = ToolRegistry::new();
        assert!(reg.register(make_tool("x", ToolOptions::default(), ok_handler())).is_ok());
        assert!(reg.register(make_tool("x", ToolOptions::default(), ok_handler())).is_err());
    }

    #[test]
    fn registry_reports_names_and_membership() {
        let mut reg = ToolRegistry::new();
        reg.register(make_tool("read_file", ToolOptions::default(), ok_handler())).unwrap();
        assert_eq!(reg.names(), vec!["read_file".to_string()]);
        assert!(reg.contains("read_file"));
        assert!(!reg.contains("write_file"));
    }

    #[test]
    fn the_tool_section_is_the_prefix_plus_one_line_per_declaring_tool() {
        // The models that are told which tool replaces which shell command use the tools;
        // the section is how they are told.
        let mut reg = ToolRegistry::new();
        reg.register(
            Tool::builder("read", Some("read a file".into()), Value::Object(Default::default()))
                .short_system_prompt("read a file with this tool instead of `cat`.")
                .handler(ok_handler()),
        )
        .unwrap();
        // A tool that declares nothing contributes no line (and no blank bullet).
        reg.register(make_tool("silent", ToolOptions::default(), ok_handler())).unwrap();

        let section = reg.system_prompt_section().expect("a section");
        assert!(section.starts_with(TOOL_PROMPT_PREFIX), "{section}");
        assert!(section.contains("- `read`: read a file with this tool instead of `cat`."), "{section}");
        assert!(!section.contains("silent"), "a tool without guidance adds nothing: {section}");

        // No declarations at all: no section, so the fixed prompt is all there is.
        let mut bare = ToolRegistry::new();
        bare.register(make_tool("silent", ToolOptions::default(), ok_handler())).unwrap();
        assert_eq!(bare.system_prompt_section(), None);
    }

    #[test]
    fn the_tool_section_can_be_limited_to_the_tools_a_session_is_offered() {
        // A workspace that is not offered the screen, machine or container tools must not be told
        // when to use them: the section follows the same decision as the schemas.
        let mut reg = ToolRegistry::new();
        for (name, prompt) in [("read", "read a file instead of `cat`."), ("screen_capture", "capture the session's screen."), ("vm_create", "create a machine.")] {
            reg.register(
                Tool::builder(name, Some(name.into()), Value::Object(Default::default()))
                    .short_system_prompt(prompt)
                    .handler(ok_handler()),
            )
            .unwrap();
        }

        let offered = ["read", "screen_capture"];
        let limited = reg.system_prompt_section_where(|name| offered.contains(&name)).expect("a section");
        assert!(limited.contains("- `read`:"), "{limited}");
        assert!(limited.contains("- `screen_capture`:"), "{limited}");
        assert!(!limited.contains("vm_create"), "a tool the session is not offered is not described: {limited}");

        // Everything filtered out is no section at all, exactly like a registry that declares nothing.
        assert_eq!(reg.system_prompt_section_where(|_| false), None);
        // …and with nothing filtered, it is the whole section.
        assert_eq!(reg.system_prompt_section_where(|_| true), reg.system_prompt_section());
    }

    #[test]
    fn tool_exposes_its_metadata() {
        let params = serde_json::json!({ "type": "object" });
        let tool = Tool::builder("read_file", Some("read a file".into()), params).handler(ok_handler());
        assert_eq!(tool.name(), "read_file");
        assert_eq!(tool.options(), ToolOptions::default());
    }

    #[tokio::test]
    async fn managed_tool_resolves_to_result() {
        let managed = make_tool("noop", ToolOptions::default(), ok_handler()).spawn("call_1".to_string(), Value::Object(Default::default()), CallerContext::human());
        assert_eq!(managed.await.unwrap(), "ok");
    }

    #[tokio::test]
    async fn managed_tool_times_out() {
        let tool = make_tool("slow", ToolOptions { timeout: Some(Duration::from_millis(20)), ..Default::default() }, slow_handler());
        let managed = tool.spawn("call_slow".to_string(), Value::Object(Default::default()), CallerContext::human());
        assert!(managed.await.unwrap_err().as_content().contains("timed out"));
    }

    #[tokio::test]
    async fn managed_tool_can_be_cancelled() {
        let tool = make_tool("wait", ToolOptions { cancellable: true, ..Default::default() }, slow_handler());
        let managed = tool.spawn("call_cancel".to_string(), Value::Object(Default::default()), CallerContext::human());
        managed.abort();
        assert!(managed.await.unwrap_err().as_content().contains("cancelled"));
    }
}
